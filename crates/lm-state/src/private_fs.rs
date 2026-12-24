//! Shared host-file primitives for session, configuration, and credential state.
use std::{
    fs::{File, OpenOptions, Permissions, TryLockError},
    io::ErrorKind,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};

use lm_core::{Cancellation, Error, Result};

#[derive(Clone, Copy)]
pub enum LockMode {
    Shared,
    Exclusive,
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| Error::io("open", path, error))
}

fn try_lock(file: &File, path: &Path, mode: LockMode) -> Result<bool> {
    loop {
        let result = match mode {
            LockMode::Shared => file.try_lock_shared(),
            LockMode::Exclusive => file.try_lock(),
        };
        match result {
            Ok(()) => return Ok(true),
            Err(TryLockError::Error(error)) if error.kind() == ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(error)) => return Err(Error::io("lock", path, error)),
            Err(TryLockError::WouldBlock) => return Ok(false),
        }
    }
}

pub(crate) fn try_lock_file(path: &Path, mode: LockMode) -> Result<Option<File>> {
    let file = open_lock(path)?;
    Ok(try_lock(&file, path, mode)?.then_some(file))
}

/// The returned file owns the lock. Keep it open (and don't duplicate it)
/// for the full lifetime of the protected operation.
pub async fn lock_file(
    path: &Path,
    mode: LockMode,
    cancellation: Option<&Cancellation>,
) -> Result<File> {
    let file = open_lock(path)?;
    while !try_lock(&file, path, mode)? {
        let delay = tokio::time::sleep(Duration::from_millis(25));
        if let Some(cancellation) = cancellation {
            tokio::select! {
                _ = delay => {},
                _ = cancellation.cancelled() => return Err(Error::Interrupted),
            }
        } else {
            delay.await;
        }
    }
    Ok(file)
}

/// Write and sync a private sibling file before replacing `path` by rename.
/// When requested, sync the containing directory on a best-effort basis.
pub fn atomic_replace(
    path: &Path,
    temp_prefix: &str,
    sync_parent: bool,
    write: impl FnOnce(&mut File, &Path) -> Result<()>,
) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Message(format!("invalid destination path {}", path.display())))?;
    let permissions = Permissions::from_mode(0o600);
    let mut temporary = tempfile::Builder::new()
        .prefix(temp_prefix)
        .suffix(".tmp")
        .permissions(permissions.clone())
        .tempfile_in(parent)
        .map_err(|error| Error::io("create temporary file in", parent, error))?;
    // The creation mode is filtered by umask; the published file must be 0600.
    temporary
        .as_file()
        .set_permissions(permissions)
        .map_err(|error| Error::io("set permissions on", temporary.path(), error))?;
    let temporary_path = temporary.path().to_owned();
    write(temporary.as_file_mut(), &temporary_path)?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| Error::io("flush", &temporary_path, error))?;
    temporary
        .persist(path)
        .map_err(|error| Error::io("replace", path, error.error))?;
    if sync_parent && let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, io, io::Write, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn replacement_is_private_and_failed_writes_leave_the_old_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        fs::write(&path, "old").unwrap();
        let error = atomic_replace(&path, ".state.", true, |file, tmp| {
            assert_eq!(tmp.parent(), path.parent());
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            file.write_all(b"partial").unwrap();
            Err(Error::io(
                "write",
                tmp,
                io::Error::other("injected failure"),
            ))
        })
        .unwrap_err();
        assert!(error.to_string().contains("injected failure"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);

        atomic_replace(&path, ".state.", true, |file, tmp| {
            file.write_all(b"new")
                .map_err(|e| Error::io("write", tmp, e))
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn failed_rename_cleans_up_the_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("existing"), "preserve me").unwrap();
        assert!(atomic_replace(&path, ".state.", false, |_, _| Ok(())).is_err());
        assert_eq!(
            fs::read_to_string(path.join("existing")).unwrap(),
            "preserve me"
        );
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[tokio::test]
    async fn shared_locks_coexist_and_exclusive_locks_wait_until_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let first = lock_file(&path, LockMode::Shared, None).await.unwrap();
        let second = lock_file(&path, LockMode::Shared, None).await.unwrap();
        let writer = lock_file(&path, LockMode::Exclusive, None);
        tokio::pin!(writer);
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut writer)
                .await
                .is_err()
        );
        drop(first);
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut writer)
                .await
                .is_err()
        );
        drop(second);
        let held = tokio::time::timeout(Duration::from_secs(2), &mut writer)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::ZERO, lock_file(&path, LockMode::Shared, None))
                .await
                .is_err()
        );
        drop(held);
        lock_file(&path, LockMode::Shared, None).await.unwrap();
    }

    #[tokio::test]
    async fn locking_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let path = dir.path().join("lock");
        symlink(&target, &path).unwrap();
        assert!(lock_file(&path, LockMode::Exclusive, None).await.is_err());
        assert!(!target.exists());
    }
}
