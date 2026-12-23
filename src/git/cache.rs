use std::path::{Path, PathBuf};

use log::{debug, info, trace};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    flock::FileLock,
    git::{
        backend::{
            create_backend, error::GitBackendError, GitBackend, GitBackendType, GitRepository,
        },
        coord_locks::CoordinateLocks,
        repository::ProtoGitRepository,
    },
    model::protofetch::{Coordinate, Protocol},
};

/// Layout of the cache root. Repositories in v3 may be shallow, which releases that use
/// v2 cannot deepen. Bump it only when an existing directory changes meaning: a new kind
/// of repository (a partial clone, for example) belongs in a new directory next to
/// `repositories`, which older v3 releases never open.
///
/// v4: the cache key was shortened from a full 64-character SHA-256 hex digest to its
/// first 32 characters. libgit2 2.0 (via git2 0.22, RUSTSEC-2026-0706) rejects opening a
/// worktree whose gitdir cannot fit `<path> + "objects/pack/pack-.pack.lock" + 64` within
/// Windows' MAX_PATH; the long keys pushed `repositories/<key>/worktrees/<commit>/` past
/// that budget. 128 bits of digest remain far beyond any realistic collision risk.
const CACHE_VERSION: &str = "v4";
const LOCK_FILE: &str = ".lock";

pub struct ProtofetchGitCache {
    unversioned_location: PathBuf,
    default_protocol: Protocol,
    coord_locks: CoordinateLocks,
    backend: Box<dyn GitBackend>,
}

#[derive(Error, Debug)]
pub enum CacheError {
    #[error("Git backend error: {0}")]
    Backend(#[from] GitBackendError),
    #[error("Cache location {location} does not exist")]
    BadLocation { location: String },
    #[error("Lock cannot be acquired: {0}")]
    Lock(#[from] crate::flock::Error),
    #[error("IO error: {0}")]
    IO(#[from] std::io::Error),
}

impl ProtofetchGitCache {
    pub fn new(
        location: PathBuf,
        default_protocol: Protocol,
        backend_type: GitBackendType,
        git_executable: Option<String>,
    ) -> Result<ProtofetchGitCache, CacheError> {
        if location.exists() {
            if !location.is_dir() {
                return Err(CacheError::BadLocation {
                    location: location.to_str().unwrap_or("").to_string(),
                });
            }
        } else {
            std::fs::create_dir_all(&location)?;
        }

        let backend = create_backend(backend_type, git_executable);
        let coord_locks = CoordinateLocks::new(location.join(CACHE_VERSION).join("locks"));

        Ok(ProtofetchGitCache {
            unversioned_location: location,
            default_protocol,
            coord_locks,
            backend,
        })
    }

    /// Takes the shared cache lock for one fetch or update.
    ///
    /// `clear` waits for every holder, so don't call it while holding this lock
    /// on the same thread.
    pub fn lock(&self) -> Result<FileLock, CacheError> {
        std::fs::create_dir_all(&self.unversioned_location)?;
        let location = self.unversioned_location.join(LOCK_FILE);
        debug!(
            "Acquiring a lock on the cache location: {}",
            location.display()
        );
        let lock = FileLock::shared(&location)?;
        info!("Acquired a lock on the cache location");
        Ok(lock)
    }

    pub fn clear(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.unversioned_location)?;
        let _lock = FileLock::exclusive(&self.unversioned_location.join(LOCK_FILE))?;
        info!(
            "Clearing protofetch repository cache {}",
            &self.unversioned_location.display()
        );
        for entry in std::fs::read_dir(&self.unversioned_location)? {
            let entry = entry?;
            // Kept so that runs already waiting on it and new runs lock the same file.
            if entry.file_name() == LOCK_FILE {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Opens the cached repo for `entry`, creating it if needed.
    ///
    /// The returned handle holds the repo's cross-process lock until dropped, so
    /// don't open the same Git URL twice on one thread: the second call waits forever.
    pub fn repository(&self, entry: &Coordinate) -> Result<ProtoGitRepository, CacheError> {
        let url = entry.to_git_url(self.default_protocol);
        let key = cache_key(&url);
        let lock = self.coord_locks.lock(&key)?;
        let path = self.repositories_path().join(&key);

        let repo = if path.exists() {
            self.open_entry(&path, &url)?
        } else {
            self.create_repo(&path, &url)?
        };

        let worktrees = self.worktrees_path().join(key);
        Ok(ProtoGitRepository::new(repo, url, worktrees, lock))
    }

    fn root_path(&self) -> PathBuf {
        self.unversioned_location.join(CACHE_VERSION)
    }

    fn repositories_path(&self) -> PathBuf {
        let mut path = self.root_path();
        path.push("repositories");
        path
    }

    fn worktrees_path(&self) -> PathBuf {
        let mut path = self.root_path();
        path.push("worktrees");
        path
    }

    fn open_entry(&self, path: &Path, url: &str) -> Result<Box<dyn GitRepository>, CacheError> {
        trace!("Opening existing repository at {}", path.display());

        let repo = self.backend.open(path)?;

        let current_url = repo.remote_get_url("origin")?;
        if current_url.as_deref() != Some(url) {
            trace!(
                "Updating remote existing url {:?} to new url {}",
                current_url,
                url
            );
            repo.remote_set_url("origin", url)?;
        }

        Ok(repo)
    }

    fn create_repo(&self, path: &Path, url: &str) -> Result<Box<dyn GitRepository>, CacheError> {
        trace!("Creating a new repository at {}", path.display());

        std::fs::create_dir_all(path)?;
        let repo = self.backend.init_bare(path)?;
        repo.remote_add("origin", url)?;

        Ok(repo)
    }
}

/// Use the exact Git URL as the cache identity without putting it in filesystem paths.
fn cache_key(url: &str) -> String {
    // Truncated to 128 bits: see CACHE_VERSION for why the key must stay short.
    format!("{:x}", Sha256::digest(url.as_bytes()))[..32].to_string()
}

#[allow(dead_code)]
fn _assert_traits() {
    fn assert<T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    assert::<ProtofetchGitCache>();
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use fs4::fs_std::FileExt;

    use super::*;

    fn cache(dir: &tempfile::TempDir) -> ProtofetchGitCache {
        ProtofetchGitCache::new(
            dir.path().to_path_buf(),
            Protocol::Https,
            GitBackendType::default(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn idle_cache_holds_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        let _cache = cache(&dir);

        let other = File::create(dir.path().join(".lock")).unwrap();
        assert!(FileExt::try_lock_exclusive(&other).unwrap());
    }

    #[test]
    fn operation_lock_admits_other_runs_but_not_clear() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(&dir);

        let _lock = cache.lock().unwrap();
        let other = File::open(dir.path().join(".lock")).unwrap();
        assert!(!FileExt::try_lock_exclusive(&other).unwrap());
        assert!(FileExt::try_lock_shared(&other).unwrap());
    }

    #[test]
    fn clear_keeps_only_the_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(&dir);
        std::fs::create_dir_all(dir.path().join(CACHE_VERSION).join("repositories/x")).unwrap();

        cache.clear().unwrap();

        let entries = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, [".lock"]);
    }

    #[test]
    fn lock_and_clear_recreate_a_removed_cache_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(&dir);
        std::fs::remove_dir_all(dir.path()).unwrap();

        drop(cache.lock().unwrap());
        cache.clear().unwrap();
    }

    #[test]
    fn cache_keys_are_stable() {
        for (url, expected) in [
            (
                "https://github.com/org/repo",
                "bdb72e6e68b80f9ed3bbdb0ad1d2f8b4",
            ),
            (
                "ssh://git@github.com/org/repo.git",
                "bd03e035bf19a3fcb9b88c649a9d3307",
            ),
            (
                "https://gitlab.example.com/a/b/c",
                "aaa21dc73b049e59c213607a8f79312e",
            ),
            (
                "https://gitlab.example.com:8569/a/b/c",
                "003c4add1f43b65bd9f1b69ee6eeac2d",
            ),
        ] {
            assert_eq!(cache_key(url), expected, "{url}");
        }
    }
}
