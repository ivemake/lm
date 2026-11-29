use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{AtFlags, CWD, FileType, Mode, OFlags, mkdirat, openat, statat},
    io::Errno,
};

use lm_core::error::{Error, Result};

const GITIGNORE: &str = "# Personal configuration\n/config.local.toml\n\n# Session state\n/sessions/\n/current\n\n# Attachment content\n/attachments/\n\n# Runtime lock and temporary files\n/.lock\n/.current.*.tmp\n/.config.*.tmp\n";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Context {
    pub root: PathBuf,
    pub lm_dir: PathBuf,
}

impl Context {
    pub fn at(root: PathBuf) -> Self {
        let lm_dir = root.join(".lm");
        Self { root, lm_dir }
    }

    pub fn config_path(&self) -> PathBuf {
        self.lm_dir.join("config.toml")
    }

    pub fn local_config_path(&self) -> PathBuf {
        self.lm_dir.join("config.local.toml")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.lm_dir.join("sessions")
    }

    pub fn attachments_dir(&self) -> PathBuf {
        self.lm_dir.join("attachments")
    }

    pub fn current_path(&self) -> PathBuf {
        self.lm_dir.join("current")
    }
}

pub fn discover(start: &Path) -> Result<Option<Context>> {
    for root in start.ancestors() {
        let candidate = root.join(".lm");
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                return Ok(Some(Context::at(root.to_path_buf())));
            }
            Ok(_) => {
                return Err(Error::Message(format!(
                    "{} exists but is not a real directory",
                    candidate.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::io("inspect", candidate, error)),
        }
    }
    Ok(None)
}

pub fn initialize(root: &Path) -> Result<Context> {
    let context = Context::at(root.to_path_buf());
    let dir = ensure_directory(CWD, &context.lm_dir)
        .map_err(|e| Error::io("initialize directory", &context.lm_dir, e.into()))?;
    ensure_directory(&dir, Path::new("sessions"))
        .map_err(|e| Error::io("initialize directory", context.sessions_dir(), e.into()))?;
    for (name, contents) in [
        ("config.toml", ""),
        ("config.local.toml", ""),
        (".gitignore", GITIGNORE),
    ] {
        create_missing_file(&dir, name, contents)
            .map_err(|e| Error::io("initialize file", context.lm_dir.join(name), e))?;
    }
    Ok(context)
}

// Pin the real directory so child creation never follows a replaced `.lm` path.
fn ensure_directory(parent: impl AsFd, path: &Path) -> rustix::io::Result<OwnedFd> {
    match mkdirat(&parent, path, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => openat(
            parent,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ),
        Err(e) => Err(e),
    }
}

fn create_missing_file(dir: impl AsFd, name: &str, contents: &str) -> io::Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    match openat(&dir, name, flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => File::from(fd).write_all(contents.as_bytes()),
        Err(Errno::EXIST) => {
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(io::Error::other("expected a regular file"));
            }
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_version_control_metadata_and_private_state() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = initialize(temp.path()).unwrap();

        assert!(context.sessions_dir().is_dir());
        assert_eq!(std::fs::read_to_string(context.config_path()).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(context.local_config_path()).unwrap(),
            ""
        );
        assert_eq!(
            std::fs::read_to_string(context.lm_dir.join(".gitignore")).unwrap(),
            "# Personal configuration\n/config.local.toml\n\n# Session state\n/sessions/\n/current\n\n# Attachment content\n/attachments/\n\n# Runtime lock and temporary files\n/.lock\n/.current.*.tmp\n/.config.*.tmp\n"
        );
    }

    #[test]
    fn git_ignores_only_personal_configuration() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = initialize(temp.path()).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(temp.path())
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(context.lm_dir.join("Containerfile"), "FROM alpine\n").unwrap();
        let output = std::process::Command::new("git")
            .args([
                "check-ignore",
                "--no-index",
                ".lm/config.local.toml",
                ".lm/config.toml",
                ".lm/Containerfile",
            ])
            .current_dir(temp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            ".lm/config.local.toml\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_configuration_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = initialize(temp.path()).unwrap();
        assert_eq!(
            std::fs::metadata(context.local_config_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn init_does_not_follow_existing_symlinks() {
        use std::{fs, os::unix::fs::symlink};

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".lm");
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), &dir).unwrap();
        assert!(initialize(temp.path()).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);

        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        symlink(outside.path(), dir.join("sessions")).unwrap();
        assert!(initialize(temp.path()).is_err());
        fs::remove_file(dir.join("sessions")).unwrap();
        let file = outside.path().join("private");
        fs::write(&file, "unchanged").unwrap();
        symlink(&file, dir.join("config.toml")).unwrap();
        assert!(initialize(temp.path()).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "unchanged");
    }

    #[test]
    fn discovers_nearest_nested_context() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let outer = temp.path().join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        initialize(&outer).unwrap();
        initialize(&inner).unwrap();
        let child = inner.join("src");
        std::fs::create_dir(&child).unwrap();

        assert_eq!(discover(&child).unwrap().unwrap().root, inner);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_context_directory() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let target = temp.path().join("target");
        let project = temp.path().join("project");
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(&project).unwrap();
        std::os::unix::fs::symlink(&target, project.join(".lm")).unwrap();
        assert!(
            discover(&project)
                .unwrap_err()
                .to_string()
                .contains("not a real directory")
        );
    }
}
