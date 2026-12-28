//! Cross-process exclusion for a single write section. Lock a stable name, not
//! the file itself: the atomic rename replaces its inode, and creates have none.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::edit::parser::Op;
use crate::error::TilthError;
use crate::util::{cache_dir, content_fingerprint, create_private_dir};

/// Use the filesystem's spelling of existing names, not an OS-wide case
/// assumption. The final symlink is an entry that rename replaces, not the
/// target it points to. For new entries resolve the deepest existing parent.
fn lock_keys(path: &Path) -> Vec<u64> {
    if !path.is_symlink() {
        if let Ok(existing) = path.canonicalize() {
            return vec![content_fingerprint(existing.as_os_str().as_encoded_bytes())];
        }
    }
    let resolved = path.ancestors().skip(1).find_map(|parent| {
        let base = parent.canonicalize().ok()?;
        Some(base.join(path.strip_prefix(parent).ok()?))
    });
    let entry = crate::edit::lexical_normalize(resolved.as_deref().unwrap_or(path));
    // Keep the exact key across creation. Without a canonical leaf spelling,
    // also coordinate potential case aliases (e.g. moves to É.rs and é.rs).
    let exact = content_fingerprint(entry.as_os_str().as_encoded_bytes());
    let folded = content_fingerprint(entry.to_string_lossy().to_lowercase().as_bytes());
    vec![exact, folded]
}

/// Drop the handles to release the locks. Never unlink a lock file: another
/// process may already have it open while waiting to acquire the same lock.
pub(super) fn acquire(
    path: &Path,
    ops: &[Op],
    cwd: &Path,
    remaining: Duration,
) -> Result<Vec<File>, TilthError> {
    let mut keys = lock_keys(path);
    for op in ops {
        if let Op::Mv { dest } = op {
            let dest =
                super::resolve_anchored(Path::new(dest), cwd).map_err(TilthError::EditRejected)?;
            keys.extend(lock_keys(&dest));
        }
    }
    // Opposing moves must acquire the same pair in the same order. A move
    // onto an alias of the source must not wait for its own lock.
    keys.sort_unstable();
    keys.dedup();

    let cache = cache_dir(std::env::var_os("XDG_CACHE_HOME"), home::home_dir())
        .ok_or_else(|| TilthError::EditRejected("no cache directory for write locks".into()))?;
    let dir = cache.join("write-locks");
    for parent in [&cache, &dir] {
        create_private_dir(parent).map_err(|source| TilthError::IoError {
            path: parent.clone(),
            source,
        })?;
    }

    // The MCP timeout detaches its worker. Bound contention well inside the
    // remaining request time so a waiter cannot wake up and write much later.
    let deadline = Instant::now() + (remaining / 2).min(Duration::from_secs(5));
    keys.into_iter()
        .map(|key| {
            let file = dir.join(format!("{key:016x}.lock"));
            lock(&file, deadline).map_err(|source| TilthError::IoError { path: file, source })
        })
        .collect()
}

fn lock(path: &Path, deadline: Instant) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5));
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another writer holds the file lock; retry the edit",
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_case_variants_share_a_destination_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let first = acquire(&path.join("É.rs"), &[], path, Duration::ZERO).unwrap();
        let other = acquire(&path.join("é.rs"), &[], path, Duration::ZERO);
        assert!(other.is_err(), "two moves could claim the same new entry");
        drop(first);
        assert!(acquire(&path.join("é.rs"), &[], path, Duration::ZERO).is_ok());
    }

    #[test]
    fn existing_file_keys_follow_the_volumes_case_behavior() {
        let dir = tempfile::tempdir().unwrap();
        for (first, other) in [("A.rs", "a.rs"), ("É.rs", "é.rs")] {
            let first = dir.path().join(first);
            let other = dir.path().join(other);
            std::fs::write(&first, "").unwrap();
            let alias = other.exists();
            if !alias {
                std::fs::write(&other, "").unwrap();
            }
            assert_eq!(lock_keys(&first) == lock_keys(&other), alias);
        }
    }
}
