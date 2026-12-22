//! End-to-end fetch tests using file-backed fixtures.

mod infra;

use infra::{
    assert_output_contains, assert_output_excludes, run, run_locked, run_update_selected,
    run_update_selected_error, FetchResult, TestWorld,
};
use protofetch::{DependencyUpdate, LockMode, LockUpdateMode};

/// A dependency with neither `branch` nor `revision` follows the remote's
/// default branch, so it locks to the latest commit on `main`.
#[test]
fn unpinned_dependency_uses_default_branch() {
    let result = TestWorld::from_fixture("unpinned_dependency_uses_default_branch")
        .fetch_project(LockMode::Update);

    assert_lockfile_dependency_commit(&result, "repo1", "<commit:main:2>");
    assert_output_contains(&result, &["proto/v1.proto", "proto/v2.proto"]);
}

/// When the remote's default branch changes, an unpinned dependency follows it,
/// and refreshing the remote HEAD must not rewrite any cached branch ref.
#[test]
fn unpinned_dependency_follows_default_branch_change() {
    let mut world = TestWorld::from_fixture("unpinned_dependency_follows_default_branch_change");
    let repo = world.repo_mut("repo1").repository();
    let main = repo.revparse_single("main").unwrap().id();
    repo.set_head("refs/heads/main").unwrap();
    let result = world.fetch_project(LockMode::Update);
    assert_lockfile_dependency_commit(&result, "repo1", "<commit:main:1>");

    // Caches written by earlier releases with the git CLI backend ran a plain
    // `git fetch origin`, so git >= 2.48 (remote.<name>.followRemoteHEAD) left
    // origin/HEAD as a symbolic ref to origin/main.
    let cache = world.cache_repository("repo1");
    cache
        .reference("refs/remotes/origin/main", main, true, "test")
        .unwrap();
    cache
        .reference_symbolic(
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
            true,
            "test",
        )
        .unwrap();

    repo.set_head("refs/heads/other").unwrap();
    world
        .update(LockUpdateMode::ReconcileAndUpdate(vec![
            DependencyUpdate::Latest {
                name: "repo1".into(),
            },
        ]))
        .unwrap();

    let result = world.snapshot_project();
    assert_lockfile_dependency_commit(&result, "repo1", "<commit:other:1>");
    assert_eq!(
        cache.refname_to_id("refs/remotes/origin/main").unwrap(),
        main,
        "cached origin/main must still point at main"
    );
}

/// A locked fetch pins its commit under refs/protofetch/commits, so git keeps it
/// and later fetches from the same repository negotiate from it.
#[test]
fn locked_fetch_pins_the_locked_commit() {
    let mut world = TestWorld::from_fixture("locked_mode_uses_pinned_commit");
    let locked = world
        .repo_mut("repo1")
        .repository()
        .revparse_single("main~1")
        .unwrap()
        .id();

    world.fetch_project(LockMode::Locked);

    let pinned = world
        .cache_repository("repo1")
        .refname_to_id(&format!("refs/protofetch/commits/{locked}"))
        .unwrap();
    assert_eq!(pinned, locked);
}

/// Fetch a single dependency with one proto file and assert the output tree.
#[test]
fn single_file_dep() {
    let result = run("single_file_dep");

    assert_output_contains(&result, &["proto/hello.proto"]);
}

#[test]
fn longest_content_root_wins_when_outputs_collide() {
    let mut world = TestWorld::new();
    world.create_repo(
        "repo1",
        &[
            ("a/types.proto", "message A {}"),
            ("longer/types.proto", "message Longer {}"),
        ],
    );
    world.write_project_files(
        r#"name = "test"
[repo1]
url = "repo1"
branch = "main"
content_roots = ["a", "longer"]"#,
        None,
    );
    let result = world.fetch_project(LockMode::Update);
    assert!(result.snapshot_tree().contains("message Longer {}"));
}

#[test]
fn content_root_matches_the_cache_filesystem_case_rules() {
    let mut world = TestWorld::new();
    let repo = world.create_repo("repo1", &[("proto/types.proto", "message Types {}")]);
    let insensitive = repo.repository().workdir().unwrap().join("Proto").is_dir();
    world.write_project_files(
        r#"name = "test"
[repo1]
url = "repo1"
branch = "main"
content_roots = ["Proto"]"#,
        None,
    );
    let result = world.fetch_project(LockMode::Update);
    assert_eq!(result.snapshot_tree().contains("types.proto"), insensitive);
}

#[test]
fn fetch_with_checkout_symlinks_disabled() {
    let mut world = TestWorld::from_fixture("single_file_dep");
    world.fetch_project(LockMode::Update);
    world
        .cache_repository("repo1")
        .config()
        .unwrap()
        .set_bool("core.symlinks", false)
        .unwrap();

    let repo = world.repo_mut("repo1").repository();
    let parent = repo
        .find_branch("main", git2::BranchType::Local)
        .unwrap()
        .into_reference()
        .peel_to_commit()
        .unwrap();
    let base = parent.tree().unwrap();
    let mut tree = repo.treebuilder(Some(&base)).unwrap();
    let target = repo.blob(b"proto").unwrap();
    tree.insert("alias", target, 0o120000).unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let sig = parent.author();
    let commit = repo
        .commit(
            Some("refs/heads/main"),
            &sig,
            &sig,
            "add directory link",
            &tree,
            &[&parent],
        )
        .unwrap();

    world.clear_output();
    world
        .update(LockUpdateMode::ReconcileAndUpdate(vec![
            DependencyUpdate::Latest {
                name: "repo1".into(),
            },
        ]))
        .unwrap();
    let result = world.fetch_project(LockMode::Locked);
    assert_output_contains(&result, &["proto/hello.proto"]);
    assert_output_excludes(&result, &["alias/hello.proto"]);
    let cache = world.cache_repository("repo1");
    let worktree = cache.find_worktree(&commit.to_string()).unwrap();
    assert!(worktree
        .path()
        .join("alias")
        .symlink_metadata()
        .unwrap()
        .is_file());
}

/// Two direct deps; repo2 has a transitive dep on repo1 at a different commit.
///
/// repo1 main (commit1): proto/v1.proto
/// repo1 v2   (commit2): proto/v1.proto + proto/v2.proto
/// repo2 main (commit1): proto/b.proto  +  protofetch.toml -> repo1@v2
///
/// Main manifest: repo1@main (commit1) + repo2@main.
/// Verifies which commit wins for the shared transitive dep.
#[test]
fn two_repos_transitive_dep() {
    let result = run("two_repos_transitive_dep");

    assert_output_contains(&result, &["proto/b.proto", "proto/v1.proto"]);
    assert_output_excludes(&result, &["proto/v2.proto"]);
}

/// repo1 is never listed in the main manifest. It only appears as a
/// transitive dep via repo2's own protofetch.toml. Its protos must still
/// end up in the output.
#[test]
fn transitive_dep_only() {
    let result = run("transitive_dep_only");

    assert_output_contains(&result, &["proto/a.proto", "proto/b.proto"]);
}

/// Circular module dependencies should not recurse forever during copy planning.
#[test]
fn circular_dependencies() {
    let result = run("circular_dependencies");

    assert_output_contains(&result, &["a.proto", "b.proto"]);
}

/// Circular dependencies with different dependency rules should still apply each rule.
#[test]
fn circular_dependencies_with_content_roots() {
    let result = run("circular_dependencies_with_content_roots");

    assert_output_contains(&result, &["bar.proto", "b.proto", "foo.proto"]);
}

/// Circular dependencies with a pruned back-edge should include imported files
/// from the repeated dependency even when they are outside its allow policies.
#[test]
fn circular_dependencies_with_prune() {
    let result = run("circular_dependencies_with_prune");

    assert_output_contains(&result, &["bar/bar.proto"]);
}

/// A pre-existing lock file pins repo1 to commit1. The branch has since
/// advanced to commit2. LockMode::Locked must use commit1 and not pull
/// in the new files.
#[test]
fn locked_mode_uses_pinned_commit() {
    let result = run_locked("locked_mode_uses_pinned_commit");

    assert_output_contains(&result, &["proto/v1.proto"]);
    assert_output_excludes(&result, &["proto/v2.proto"]);
}

/// LockMode::Locked never rewrites the lock: an entry the manifest no longer
/// needs fails the fetch instead of being dropped from the file.
#[test]
fn locked_mode_rejects_stale_lock_entry() {
    let world = TestWorld::from_fixture("locked_mode_rejects_stale_lock_entry");
    let lockfile_before = world.read_lockfile();

    let error = world.protofetch().fetch(LockMode::Locked).unwrap_err();

    assert!(error.to_string().contains("protofetch lock"), "{error}");
    assert_eq!(world.read_lockfile(), lockfile_before);
}

/// allow_policies apply only to the dependency they are defined on.
/// With prune disabled, matching files from that dependency are included and
/// non-matching files are excluded, while transitive dependencies keep their own rules.
#[test]
fn allow_policies_apply_only_to_own_dependency() {
    let result = run("allow_policies_apply_only_to_own_dependency");

    assert_output_contains(
        &result,
        &[
            "public/service.proto",
            "public/child.proto",
            "internal/child.proto",
        ],
    );
    assert_output_excludes(&result, &["internal/admin.proto"]);
}

/// With prune enabled, allow_policies select the root protos from the dependency,
/// then protofetch includes those protos and their import tree, including files
/// outside the allow_policies and files from the dependency subtree.
#[test]
fn allow_policies_with_prune_include_import_tree() {
    let result = run("allow_policies_with_prune_include_import_tree");

    assert_output_contains(
        &result,
        &[
            "public/service.proto",
            "internal/common.proto",
            "shared.proto",
        ],
    );
    assert_output_excludes(&result, &["internal/admin.proto", "unused.proto"]);
}

/// With prune enabled, `import public` and `import weak` statements are part of
/// the import tree, so their targets are included even outside allow_policies.
#[test]
fn prune_follows_import_public() {
    let result = run("prune_follows_import_public");

    assert_output_contains(
        &result,
        &[
            "public/service.proto",
            "internal/common.proto",
            "internal/weak.proto",
        ],
    );
    assert_output_excludes(&result, &["internal/admin.proto"]);
}

/// With content_roots = ["api/proto"] files under api/proto/ appear without
/// that prefix in the output; files outside the root are not imported.
#[test]
fn content_roots() {
    let result = run("content_roots");

    assert_output_contains(&result, &["model.proto", "service.proto"]);
    assert_output_excludes(
        &result,
        &["api/proto/model.proto", "api/proto/service.proto"],
    );
}

/// deny_policies apply to the dependency subtree.
/// With prune disabled, matching protos from the dependency and its transitive
/// dependencies are excluded.
#[test]
fn deny_policies_apply_to_dependency_subtree() {
    let result = run("deny_policies_apply_to_dependency_subtree");

    assert_output_contains(&result, &["public/service.proto", "public/child.proto"]);
    assert_output_excludes(&result, &["internal/admin.proto", "internal/child.proto"]);
}

/// With prune enabled, deny_policies exclude matching protos and their dependencies.
#[test]
fn deny_policies_with_prune_exclude_matching_files_and_deps() {
    let result = run("deny_policies_with_prune_exclude_matching_files_and_deps");

    assert_output_contains(&result, &["public/service.proto", "shared/public.proto"]);
    assert_output_excludes(&result, &["internal/admin.proto", "shared/secret.proto"]);
}

/// `revision = "<hash>"` in the manifest pins to that exact commit.
/// After pinning to commit1 the branch advances to commit2;
/// only commit1's files must appear in the output.
#[test]
fn revision_pin() {
    let result = run("revision_pin");

    assert_output_contains(&result, &["proto/v1.proto"]);
    assert_output_excludes(&result, &["proto/v2.proto"]);
}

/// `transitive = true` on a dep makes it visible as a transitive dep for the
/// prune import-graph walk of *all other* deps, even if those deps do not list
/// it in their own `protofetch.toml`.
///
/// repo_a uses `prune = true` and its `a.proto` imports `shared.proto` from
/// repo_shared. repo_a has no `protofetch.toml`, so without `transitive = true`
/// on repo_shared the import could not be resolved. Unimported files from
/// repo_shared are not fetched directly.
#[test]
fn transitive_flag() {
    let result = run("transitive_flag");

    assert_output_contains(&result, &["a.proto", "shared.proto"]);
    assert_output_excludes(&result, &["unused.proto"]);
}

/// Root-declared `transitive = true` deps can satisfy prune import graph walks
/// across each other, even when those transitive deps import files from one
/// another and are not listed in nested `protofetch.toml` manifests.
///
/// Dependency graph:
///   root -> repo_a (prune=true)
///   root -> repo_b (transitive=true)
///   root -> repo_c (transitive=true)
///
/// Import graph:
///   repo_a/a.proto -> repo_b/b_1.proto
///   repo_b/b_1.proto -> repo_c/c_1.proto
///   repo_c/c_1.proto -> repo_b/b_2.proto
///   repo_b/b_2.proto -> repo_c/c_2.proto
#[test]
fn transitive_cross_dependencies() {
    let result = run("transitive_cross_dependencies");

    assert_output_contains(
        &result,
        &["b_1.proto", "b_2.proto", "c_1.proto", "c_2.proto"],
    );
}

/// Regex allow policy: `re://service` matches any path whose string
/// representation contains "service", using the full regex engine.
#[test]
fn regex_policy() {
    let result = run("regex_policy");

    assert_output_contains(&result, &["service.proto"]);
    assert_output_excludes(&result, &["internal.proto"]);
}

/// LockMode::Update with a pre-existing lock is a partial update:
/// deps already in the lock keep their pinned commit even if the branch
/// has advanced, while deps new to the manifest are resolved fresh.
///
/// Initial lock: repo1 @ commit1.
/// Branch advances to commit2.
/// Manifest adds repo2.
/// After update: repo1 still @ commit1, repo2 @ its head.
#[test]
fn partial_lock_update() {
    let result = run("partial_lock_update");

    assert_output_contains(&result, &["proto/b.proto", "proto/v1.proto"]);
    assert_output_excludes(&result, &["proto/v2.proto"]);
}

#[test]
fn selected_lock_update() {
    let result = run_update_selected("selected_lock_update", "repo1", None);

    assert_lockfile_dependency_commit(&result, "repo1", "<commit:main:2>");
    assert_lockfile_dependency_commit(&result, "repo2", "<commit:main:3>");
}

#[test]
fn selected_precise_lock_update() {
    let result = run_update_selected(
        "selected_precise_lock_update",
        "repo1",
        Some("<commit:main:2>"),
    );

    assert_lockfile_dependency_commit(&result, "repo1", "<commit:main:2>");
    assert_lockfile_dependency_commit(&result, "repo2", "<commit:main:4>");
}

#[test]
fn selected_precise_lock_update_rejects_invalid_commit_hash() {
    let error = run_update_selected_error(
        "selected_precise_revision_mismatch",
        "repo1",
        "not-a-commit",
    );

    assert!(
        error.contains("Invalid commit hash not-a-commit"),
        "unexpected error: {error}"
    );
}

#[test]
fn selected_precise_lock_update_rejects_missing_commit() {
    let commit = "1111111111111111111111111111111111111111";
    let error = run_update_selected_error("selected_precise_revision_mismatch", "repo1", commit);

    assert!(
        error.contains(&format!("Commit {commit} was not found")),
        "unexpected error: {error}"
    );
}

#[test]
fn selected_precise_lock_update_rejects_commit_from_another_branch() {
    let error = run_update_selected_error(
        "selected_precise_revision_mismatch",
        "repo1",
        "<commit:side:1>",
    );

    assert!(
        error.contains("does not belong to the branch main"),
        "unexpected error: {error}"
    );
}

#[test]
fn selected_precise_lock_update_rejects_revision_mismatch() {
    let error = run_update_selected_error(
        "selected_precise_revision_mismatch",
        "repo1",
        "<commit:main:2>",
    );

    assert!(
        error.contains("does not match revision"),
        "unexpected error: {error}"
    );
}

/// A cached branch must not hide its deletion from the remote.
#[test]
fn lock_rejects_deleted_remote_branch() {
    let mut world = TestWorld::new();
    let dependency = world.create_repo("dependency", &[]);
    let repo = dependency.repository();
    repo.set_head("refs/heads/main").unwrap();
    dependency.add_commit("side", &[]);
    write_manifest_with_dependency(&world, "dependency", "branch = 'side'");
    world.update(LockUpdateMode::Reconcile).unwrap();

    repo.set_head("refs/heads/main").unwrap();
    delete_branch(&repo, "side");

    assert_lock_fails(&world, LockUpdateMode::Reconcile, "side");
}

/// A cached tag must not hide its deletion, even if its commit still exists.
#[test]
fn lock_rejects_deleted_remote_tag() {
    let mut world = TestWorld::new();
    let dependency = world.create_repo("dependency", &[]);
    let repo = dependency.repository();
    repo.set_head("refs/heads/main").unwrap();
    let commit = repo.revparse_single("main").unwrap();
    repo.tag_lightweight("v1", &commit, false).unwrap();
    write_manifest_with_dependency(&world, "dependency", "revision = 'v1'");
    world.update(LockUpdateMode::Reconcile).unwrap();

    repo.tag_delete("v1").unwrap();

    assert_lock_fails(&world, LockUpdateMode::Reconcile, "v1");
}

/// Tags and stale cached branches must not keep a hash pin valid.
#[test]
fn lock_rejects_hash_reachable_only_from_remote_tag() {
    let mut world = TestWorld::new();
    let dependency = world.create_repo("dependency", &[]);
    let repo = dependency.repository();
    repo.set_head("refs/heads/main").unwrap();
    dependency.add_commit("side", &[]);
    let hash = dependency.latest_commit().to_owned();
    let commit = repo.revparse_single(&hash).unwrap();
    repo.tag_lightweight("keep", &commit, false).unwrap();
    write_manifest_with_dependency(&world, "dependency", &format!("revision = '{hash}'"));
    world.update(LockUpdateMode::Reconcile).unwrap();
    // A symbolic origin/HEAD must not count as another branch.
    world
        .cache_repository("dependency")
        .reference_symbolic(
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/side",
            true,
            "test",
        )
        .unwrap();
    repo.set_head("refs/heads/main").unwrap();
    delete_branch(&repo, "side");

    assert_lock_fails(
        &world,
        LockUpdateMode::Reconcile,
        &format!("Revision {hash} is not reachable from any remote branch for dependency"),
    );
}

/// Hash pins can name an ancestor of any remote branch, not only main.
#[test]
fn lock_accepts_hash_reachable_from_remote_branch() {
    for abbreviated in [false, true] {
        let mut world = TestWorld::new();
        let dependency = world.create_repo("dependency", &[]);
        dependency.repository().set_head("refs/heads/main").unwrap();
        dependency.add_commit("side", &[]);
        let hash = dependency.latest_commit().to_owned();
        dependency.add_commit("side", &[]);
        let revision = if abbreviated { &hash[..12] } else { &hash };
        write_manifest_with_dependency(&world, "dependency", &format!("revision = '{revision}'"));
        world.update(LockUpdateMode::Reconcile).unwrap();
        world.update(LockUpdateMode::Reconcile).unwrap();
    }
}

/// Tag pins do not require branch reachability, including hexadecimal tag names.
#[test]
fn lock_accepts_tag_without_remote_branch() {
    for tag in [Some("v1"), Some("deadbeef"), None] {
        let mut world = TestWorld::new();
        let dependency = world.create_repo("dependency", &[]);
        let repo = dependency.repository();
        repo.set_head("refs/heads/main").unwrap();
        dependency.add_commit("side", &[]);
        let hash = dependency.latest_commit().to_owned();
        let tag = tag.unwrap_or(&hash);
        let commit = repo.revparse_single("side").unwrap();
        repo.tag_lightweight(tag, &commit, false).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        delete_branch(&repo, "side");
        write_manifest_with_dependency(&world, "dependency", &format!("revision = '{tag}'"));
        world.update(LockUpdateMode::Reconcile).unwrap();
        world.update(LockUpdateMode::Reconcile).unwrap();
    }
}

/// A tag with the same name as a full hash must not bypass hash validation.
#[test]
fn lock_rejects_unreachable_hash_with_same_named_tag() {
    for locked in [false, true] {
        let mut world = TestWorld::new();
        let dependency = world.create_repo("dependency", &[]);
        let repo = dependency.repository();
        repo.set_head("refs/heads/main").unwrap();
        dependency.add_commit("side", &[]);
        let hash = dependency.latest_commit().to_owned();
        dependency.add_commit("side", &[]);
        // Fetching this tag also brings in the hash, but it names a different commit.
        let tagged_commit = repo.revparse_single("side").unwrap();
        repo.tag_lightweight(&hash, &tagged_commit, false).unwrap();
        write_manifest_with_dependency(&world, "dependency", &format!("revision = '{hash}'"));
        if locked {
            world.update(LockUpdateMode::Reconcile).unwrap();
            assert!(world
                .read_lockfile()
                .contains(&format!("commit_hash = \"{hash}\"")));
        }

        repo.set_head("refs/heads/main").unwrap();
        delete_branch(&repo, "side");

        assert_lock_fails(
            &world,
            LockUpdateMode::Reconcile,
            &format!("Revision {hash} is not reachable from any remote branch for dependency"),
        );
    }
}

/// Both tag and hash pins must belong to the specified branch.
#[test]
fn lock_rejects_revision_outside_specified_branch() {
    for tag in [None, Some("v1"), Some("deadbeef")] {
        for mode in [LockUpdateMode::Full, LockUpdateMode::Reconcile] {
            let mut world = TestWorld::new();
            let dependency = world.create_repo("dependency", &[]);
            let repo = dependency.repository();
            repo.set_head("refs/heads/main").unwrap();
            dependency.add_commit("side", &[]);
            let hash = dependency.latest_commit().to_owned();
            let revision = tag.unwrap_or(&hash);
            if let Some(tag) = tag {
                let commit = repo.revparse_single("side").unwrap();
                repo.tag_lightweight(tag, &commit, false).unwrap();
            }
            write_manifest_with_dependency(
                &world,
                "dependency",
                &format!("branch = 'side'\nrevision = '{revision}'"),
            );
            // Cache the commit before the branch moves. An explicit branch fetch
            // does not fetch other branches that could still contain the hash.
            world.update(LockUpdateMode::Reconcile).unwrap();

            let main = repo.revparse_single("main").unwrap();
            repo.reference("refs/heads/side", main.id(), true, "rewind branch")
                .unwrap();

            let rejected_revision = match mode {
                LockUpdateMode::Reconcile => &hash,
                _ => revision,
            };
            assert_lock_fails(
                &world,
                mode,
                &format!("Revision {rejected_revision} does not belong to the branch side. for dependency"),
            );
        }
    }
}

fn write_manifest_with_dependency(world: &TestWorld, name: &str, specification: &str) {
    world.write_project_files(
        &format!("name = 'root'\n[{name}]\nurl = '{name}'\n{specification}\n"),
        None,
    );
}

fn delete_branch(repo: &git2::Repository, branch: &str) {
    repo.find_reference(&format!("refs/heads/{branch}"))
        .unwrap()
        .delete()
        .unwrap();
}

fn assert_lock_fails(world: &TestWorld, mode: LockUpdateMode, expected_error: &str) {
    let lockfile = world.read_lockfile_if_exists();
    let error = world.update(mode).unwrap_err().to_string();
    assert!(error.contains(expected_error), "unexpected error: {error}");
    assert_eq!(world.read_lockfile_if_exists(), lockfile);
}

fn assert_lockfile_dependency_commit(result: &FetchResult, name: &str, commit: &str) {
    let snapshot = result.snapshot_lockfile();
    let dependency = snapshot
        .split("\n\n")
        .find(|dependency| {
            dependency.contains("[[dependencies]]")
                && dependency.contains(&format!("name = \"{name}\""))
        })
        .unwrap_or_else(|| panic!("expected lockfile dependency {name}\n\n{snapshot}"));

    assert!(
        dependency.contains(&format!("commit_hash = \"{commit}\"")),
        "expected {name} to be locked to {commit}\n\n{dependency}"
    );
}

/// When the same dep is declared with `prune = true` in the root manifest but also
/// appears as a dependency of another dep that does not use prune, all files from
/// the shared transitive dep are included, not just those reachable via the import
/// graph.
///
/// Dependency graph:
///   root -> dep_mixed (prune=true) -> dep_inner
///   root -> dep_ref   (no prune)   -> dep_mixed
///
/// dep_inner has `imported.proto` (imported by dep_mixed's service.proto) and
/// `extra.proto` (not imported by anything). Because dep_ref also depends on
/// dep_mixed without prune, the prune restriction on dep_mixed is lifted and all
/// of dep_inner's files must appear in the output.
#[test]
fn prune_mixed_true_and_false_rules() {
    let result = run("prune_mixed_true_and_false_rules");

    assert_output_contains(
        &result,
        &[
            "extra.proto",
            "imported.proto",
            "other.proto",
            "service.proto",
        ],
    );
}

/// When the same dep is declared as `transitive = true` in the root manifest AND
/// also listed as a normal dependency in another dep's protofetch.toml, the dep's
/// files must still appear in the output.
///
/// Dependency graph:
///   root -> dep_consumer (no prune) -> shared
///   root -> shared (transitive=true)
///
/// shared.proto must be in the output even though dep_consumer does not import it.
#[test]
fn transitive_flag_mixed_with_normal_transitive_dep() {
    let result = run("transitive_flag_mixed_with_normal_transitive_dep");

    assert_output_contains(&result, &["consumer.proto", "shared.proto"]);
}

/// When the same dep appears both directly in the root manifest and transitively
/// via another dep, allow/deny policy sets from all occurrences must be unioned.
///
/// - root declares `shared` with `allow_policies = ["from_root/*"]`
/// - foo's protofetch.toml declares `shared` with `allow_policies = ["from_foo/*"]`
/// - root also declares `foo`
///
/// Without the fix (issue #183) only `from_root/` files would appear.
/// With the fix both subtrees must be present (union semantics).
#[test]
fn allow_policies_merged_across_duplicate_deps() {
    let result = run("allow_policies_merged_across_duplicate_deps");

    assert_output_contains(
        &result,
        &[
            "foo.proto",
            "from_foo/model.proto",
            "from_root/service.proto",
        ],
    );
}

#[test]
fn duplicate_dep_keeps_content_roots_and_policies_coupled() {
    let result = run("duplicate_dep_keeps_content_roots_and_policies_coupled");

    assert_output_contains(
        &result,
        &["bar.proto", "consumer.proto", "nested/foo.proto"],
    );
}

#[test]
fn duplicate_dep_same_file_under_different_content_roots() {
    let result = run("duplicate_dep_same_file_under_different_content_roots");

    assert_output_contains(&result, &["consumer.proto", "nested/shared.proto"]);
}

#[test]
fn cached_fetch_restores_output_without_sources() {
    let world = TestWorld::from_fixture("cached_fetch_restores_output_without_sources");
    world.fetch_project(LockMode::Update);
    let output_before = world.snapshot_project().snapshot_tree();
    let lockfile_before = world.read_lockfile();
    world.go_offline();
    world.clear_output();

    let after = world.fetch_project(LockMode::Update);
    assert_eq!(after.snapshot_tree(), output_before);
    assert_eq!(world.read_lockfile(), lockfile_before);
}

/// A cache that lost its worktree directories, such as a CI cache restored
/// without them, recreates them from the cached repositories.
#[test]
fn missing_worktree_is_recreated_from_cache() {
    let world = TestWorld::from_fixture("locked_mode_uses_pinned_commit");
    world.fetch_project(LockMode::Locked);
    world.remove_cached_worktrees();
    world.clear_output();
    world.go_offline();

    let result = world.fetch_project(LockMode::Locked);

    assert_output_contains(&result, &["proto/v1.proto"]);
}

#[test]
fn precise_update_validates_cached_commit_against_remote_branch() {
    let mut world =
        TestWorld::from_fixture("precise_update_validates_cached_commit_against_remote_branch");
    let dependency = world.repo_mut("dependency");
    let precise = dependency.latest_commit().to_owned();
    let repo = dependency.repository();
    let initial = repo.revparse_single("main~1").unwrap().id();
    world.fetch_project(LockMode::Update);

    // Move the source branch behind the now-cached precise commit.
    repo.reference("refs/heads/main", initial, true, "rewind")
        .unwrap();
    let error = world
        .update(LockUpdateMode::ReconcileAndUpdate(vec![
            DependencyUpdate::Precise {
                name: "dependency".into(),
                commit_hash: precise,
            },
        ]))
        .unwrap_err();
    assert!(
        error.to_string().contains("does not belong to the branch"),
        "{error}"
    );
}

/// A locked fetch takes only the locked commit, without history; an update,
/// which checks commits against branches, deepens the repository first.
#[test]
fn locked_fetch_is_shallow_until_an_update_needs_history() {
    let world = TestWorld::from_fixture("locked_mode_uses_pinned_commit");

    world.fetch_project(LockMode::Locked);
    // libgit2 cannot fetch shallow over the local transport these tests use
    // (https://github.com/rust-lang/git2-rs/pull/979#issuecomment-1716299900).
    if std::env::var("PROTOFETCH_GIT_BACKEND").as_deref() == Ok("cli") {
        assert!(world.cache_repository("repo1").is_shallow());
    }

    world.update(LockUpdateMode::Full).unwrap();
    assert!(!world.cache_repository("repo1").is_shallow());
    assert_lockfile_dependency_commit(&world.snapshot_project(), "repo1", "<commit:main:2>");
}

/// Validating a second commit of a shallow repository fetches it shallow too, so the
/// repository has two shallow boundaries when it is deepened.
#[test]
fn precise_update_deepens_a_repository_shallow_at_two_commits() {
    let mut world = TestWorld::from_fixture("locked_mode_uses_pinned_commit");
    let latest = world.repo_mut("repo1").latest_commit().to_owned();
    world.fetch_project(LockMode::Locked);

    world
        .update(LockUpdateMode::ReconcileAndUpdate(vec![
            DependencyUpdate::Precise {
                name: "repo1".into(),
                commit_hash: latest,
            },
        ]))
        .unwrap();

    assert!(!world.cache_repository("repo1").is_shallow());
    assert_lockfile_dependency_commit(&world.snapshot_project(), "repo1", "<commit:main:2>");
}
