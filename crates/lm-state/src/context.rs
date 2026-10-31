use std::path::{Path, PathBuf};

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
    match std::fs::symlink_metadata(&context.lm_dir) {
        Ok(_) => {
            return Err(Error::Message(format!(
                "{} already exists",
                context.lm_dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io("inspect", &context.lm_dir, error)),
    }

    std::fs::create_dir(&context.lm_dir)
        .map_err(|error| Error::io("create", &context.lm_dir, error))?;
    if let Err(error) = std::fs::create_dir(context.sessions_dir()) {
        let _ = std::fs::remove_dir(&context.lm_dir);
        return Err(Error::io("create", context.sessions_dir(), error));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&context.lm_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| Error::io("set permissions on", &context.lm_dir, error))?;
        std::fs::set_permissions(
            context.sessions_dir(),
            std::fs::Permissions::from_mode(0o700),
        )
        .map_err(|error| Error::io("set permissions on", context.sessions_dir(), error))?;
    }

    std::fs::write(context.config_path(), b"")
        .map_err(|error| Error::io("write", context.config_path(), error))?;
    std::fs::write(context.local_config_path(), b"")
        .map_err(|error| Error::io("write", context.local_config_path(), error))?;
    let gitignore_path = context.lm_dir.join(".gitignore");
    std::fs::write(&gitignore_path, GITIGNORE)
        .map_err(|error| Error::io("write", &gitignore_path, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            context.config_path(),
            std::fs::Permissions::from_mode(0o600),
        )
        .map_err(|error| Error::io("set permissions on", context.config_path(), error))?;
        std::fs::set_permissions(
            context.local_config_path(),
            std::fs::Permissions::from_mode(0o600),
        )
        .map_err(|error| Error::io("set permissions on", context.local_config_path(), error))?;
        std::fs::set_permissions(&gitignore_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| Error::io("set permissions on", &gitignore_path, error))?;
    }
    Ok(context)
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
