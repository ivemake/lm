//! Temporary shell state, separate from durable project sessions.
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use lm_core::{BindMounts, Cancellation, Error, Result};
use uuid::Uuid;

use crate::{
    context::Context,
    private_fs::{LockMode, atomic_replace, lock_file},
    session::{self, Session},
};

pub struct SessionSelection<'a> {
    context: &'a Context,
    path: PathBuf,
}

/// Holds the selection lock until a new session is ready to publish.
#[must_use]
pub struct PendingSelection {
    _lock: File,
    path: PathBuf,
    id: String,
}

impl PendingSelection {
    pub fn publish(self) -> Result<()> {
        atomic_replace(&self.path, ".selection-", false, |file, tmp| {
            file.write_all(self.id.as_bytes())
                .map_err(|e| Error::io("write", tmp, e))
        })
    }
}

impl<'a> SessionSelection<'a> {
    pub fn new(context: &'a Context, shell: Uuid) -> Result<Self> {
        let root = context
            .root
            .canonicalize()
            .map_err(|e| Error::io("resolve", &context.root, e))?;
        let runtime = runtime_path()?;
        check_workspace(&root, &runtime)?;
        private_dir(&runtime)?;
        let shells = runtime.join("shells");
        private_dir(&shells)?;
        let dir = shells.join(shell.to_string());
        if private_dir(&dir)? {
            cleanup(&shells, &dir);
        } else if let Ok(file) = File::open(&dir) {
            let _ = file.set_modified(SystemTime::now());
        }
        let project = blake3::hash(root.as_os_str().as_bytes()).to_hex();
        Ok(Self {
            context,
            path: dir.join(project.as_str()),
        })
    }

    pub fn current(&self) -> Result<Option<Session>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("open", &self.path, e)),
        };
        let mut text = String::new();
        file.take(38)
            .read_to_string(&mut text)
            .map_err(|e| Error::io("read", &self.path, e))?;
        let id = session::parse_id(text.strip_suffix('\n').unwrap_or(&text)).map_err(|_| {
            Error::Message("invalid session selection; use `lm switch ID` or `lm --new`".into())
        })?;
        session::open(self.context, id).map(Some).map_err(|e| {
            Error::Message(format!(
                "stale session selection {id}: {e}; use `lm switch ID` or `lm --new`"
            ))
        })
    }

    async fn lock(&self, cancellation: &Cancellation) -> Result<File> {
        let lock = lock_file(
            &self.path.with_extension("lock"),
            LockMode::Exclusive,
            Some(cancellation),
        )
        .await?;
        if cancellation.is_cancelled() {
            return Err(Error::Interrupted);
        }
        Ok(lock)
    }

    pub async fn switch(
        self,
        id: Uuid,
        policy: session::LockPolicy,
        cancellation: &Cancellation,
    ) -> Result<()> {
        let target = session::inspect(self.context, id, policy, cancellation).await?;
        let lock = self.lock(cancellation).await?;
        PendingSelection {
            _lock: lock,
            path: self.path,
            id: target.id,
        }
        .publish()
    }

    /// Wait for any pending publication, then release the selection lock before
    /// the caller waits on the selected conversation's write lock.
    pub async fn resume_for_prompt(&self, cancellation: &Cancellation) -> Result<Option<Session>> {
        let _lock = self.lock(cancellation).await?;
        self.current()
    }

    pub async fn create_fork(
        self,
        fork: session::Fork,
        cancellation: &Cancellation,
    ) -> Result<(Session, PendingSelection)> {
        let lock = self.lock(cancellation).await?;
        let session = session::create_fork(self.context, fork, cancellation).await?;
        let pending = PendingSelection {
            _lock: lock,
            path: self.path,
            id: session.id.clone(),
        };
        Ok((session, pending))
    }
}

fn check_workspace(workspace: &Path, runtime: &Path) -> Result<()> {
    if runtime.starts_with(workspace) || workspace.starts_with(runtime) {
        return Err(Error::Message(
            "workspace overlaps shell selection storage".into(),
        ));
    }
    Ok(())
}

/// Check every host workspace and extra mount, even for prompts without a selection.
pub fn validate_mounts(workspace: &Path, mounts: &BindMounts) -> Result<()> {
    let workspace = workspace
        .canonicalize()
        .map_err(|e| Error::io("resolve", workspace, e))?;
    let runtime = runtime_path()?;
    check_workspace(&workspace, &runtime)?;
    if let Some(source) = mounts.overlapping_source(&runtime) {
        return Err(Error::Message(format!(
            "bind mount source {} overlaps shell selection storage",
            source.display()
        )));
    }
    Ok(())
}

fn runtime_path() -> Result<PathBuf> {
    // Shells with different environments must agree on what the guest cannot mount.
    // Resolve the system temporary directory (a symlink on macOS), never TMPDIR.
    let tmp = Path::new("/tmp");
    Ok(tmp
        .canonicalize()
        .map_err(|e| Error::io("resolve", tmp, e))?
        .join(format!("lm-{}", uid())))
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn private_dir(path: &Path) -> Result<bool> {
    let created = match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
        Err(e) => return Err(Error::io("create", path, e)),
    };
    validate_private(path)?;
    Ok(created)
}

fn validate_private(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| Error::io("inspect", path, e))?;
    if !path.is_absolute() || !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o777 != 0o700
    {
        return Err(Error::Message(format!(
            "expected a private, user-owned runtime directory (0700): {}",
            path.display()
        )));
    }
    Ok(())
}

// Only scan on first use of a shell, not on every prompt.
fn cleanup(shells: &Path, active: &Path) {
    const MAX_IDLE: Duration = Duration::from_secs(30 * 24 * 3600);
    let Ok(entries) = shells.read_dir() else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path != active
            && entry
                .file_name()
                .to_str()
                .is_some_and(|s| session::parse_id(s).is_ok())
            && let Ok(meta) = entry.metadata()
            && meta.is_dir()
            && let Ok(modified) = meta.modified()
            && modified.elapsed().is_ok_and(|age| age > MAX_IDLE)
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_components_must_be_real_private_directories() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("private");
        assert!(private_dir(&dir).unwrap());
        assert!(!private_dir(&dir).unwrap());
        let link = temp.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(private_dir(&link).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&dir).is_err());
    }

    #[test]
    fn cleanup_removes_only_idle_shells() {
        let temp = tempfile::tempdir().unwrap();
        let fresh = temp.path().join(Uuid::new_v4().to_string());
        let active = temp.path().join(Uuid::new_v4().to_string());
        let abandoned = temp.path().join(Uuid::new_v4().to_string());
        let other = temp.path().join("other");
        private_dir(&fresh).unwrap();
        for path in [&active, &abandoned, &other] {
            private_dir(path).unwrap();
            File::open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        cleanup(temp.path(), &active);
        assert!(fresh.exists() && active.exists() && other.exists());
        assert!(!abandoned.exists());
    }

    #[tokio::test]
    async fn creation_is_exclusive_until_publication_but_existing_sessions_do_not_hold_the_lock() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::context::initialize(temp.path()).unwrap();
        let path = temp.path().join("selection");
        let selection = || SessionSelection {
            context: &context,
            path: path.clone(),
        };
        let cancel = Cancellation::new();
        assert!(
            selection()
                .resume_for_prompt(&cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(context.sessions_dir().read_dir().unwrap().count(), 0);

        let (created, pending) = selection()
            .create_fork(session::Fork::default(), &cancel)
            .await
            .unwrap();
        assert!(selection().current().unwrap().is_none());
        let shell = selection();
        let resume = shell.resume_for_prompt(&cancel);
        tokio::pin!(resume);
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut resume)
                .await
                .is_err()
        );
        let guard = created.lock_exclusive(&cancel).await.unwrap();
        let (_writer, _) = guard
            .start("first prompt".into(), "openai".into(), "test".into(), &[])
            .unwrap();
        pending.publish().unwrap();
        let existing = resume.await.unwrap().unwrap();
        assert_eq!(existing.id, created.id);
        let (_, replacement) = selection()
            .create_fork(session::Fork::default(), &cancel)
            .await
            .unwrap();
        drop(replacement);
        assert_eq!(selection().current().unwrap().unwrap().id, created.id);
    }
}
