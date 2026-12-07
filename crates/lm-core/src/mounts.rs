use std::{
    fmt, fs,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MountMode {
    ReadOnly,
    ReadWrite,
}

impl MountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "ro",
            Self::ReadWrite => "rw",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindMountSpec {
    host: PathBuf,
    guest: String,
    mode: MountMode,
}

impl fmt::Display for BindMountSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.host.display(),
            self.guest,
            self.mode.as_str()
        )
    }
}

fn wire_safe(path: &str) -> bool {
    !path.contains(['\0', ':', ',', ';'])
}

impl FromStr for BindMountSpec {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let invalid = || format!("invalid bind mount {value:?}: expected HOST:GUEST[:ro|rw]");
        let (host, rest) = value.split_once(':').ok_or_else(invalid)?;
        let (guest, mode) = match rest.split_once(':') {
            Some((guest, "ro")) => (guest, MountMode::ReadOnly),
            Some((guest, "rw")) => (guest, MountMode::ReadWrite),
            Some(_) => return Err(invalid()),
            None => (rest, MountMode::ReadOnly),
        };
        if host.is_empty() || !wire_safe(host) || !wire_safe(guest) {
            return Err(format!(
                "{}; paths cannot contain NUL, ':', ',' or ';'",
                invalid()
            ));
        }
        if !Path::new(guest).is_absolute() || guest.split('/').any(|p| p == "..") {
            return Err(format!(
                "{}; GUEST must be absolute and cannot contain '..'",
                invalid()
            ));
        }
        let guest = Path::new(guest).components().collect::<PathBuf>();
        if guest == Path::new("/") {
            return Err(format!("{}; cannot mount at guest root /", invalid()));
        }
        debug_assert!(
            guest
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        );
        Ok(Self {
            host: host.into(),
            guest: guest.into_os_string().into_string().expect("UTF-8 input"),
            mode,
        })
    }
}

/// These paths are used by lm or by Microsandbox during guest initialization.
/// Keep the entire subtree of a reserved directory and ancestors of reserved files free.
pub const RESERVED_MOUNT_DIRS: &[&str] =
    &["/workspace", "/skills", "/.msb", "/dev", "/proc", "/sys"];

/// Invocation-scoped bash logs in guest scratch storage.
pub const BASH_LOG_DIR: &str = "/tmp/lm-bash-logs";

const RESERVED_RUNTIME_PATHS: &[&str] = &[
    BASH_LOG_DIR,
    "/run/microsandbox",
    "/usr/local/share/ca-certificates",
    "/etc/pki/ca-trust/source/anchors",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
    "/etc/hosts",
    "/etc/hostname",
    "/etc/resolv.conf",
    "/etc/profile",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindMount {
    host: PathBuf,
    guest: String,
    mode: MountMode,
    is_file: bool,
}

impl BindMount {
    pub fn host(&self) -> &Path {
        &self.host
    }
    pub fn guest(&self) -> &str {
        &self.guest
    }
    pub fn mode(&self) -> MountMode {
        self.mode
    }
    pub fn is_file(&self) -> bool {
        self.is_file
    }
}

#[derive(Clone, Debug, Default)]
pub struct BindMounts(Vec<BindMount>);

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl BindMounts {
    pub fn prepare(
        specs: &[BindMountSpec],
        cwd: &Path,
        workspace: &Path,
        will_initialize: bool,
    ) -> Result<Self> {
        if specs.is_empty() {
            return Ok(Self::default());
        }
        let workspace = fs::canonicalize(workspace)
            .map_err(|e| Error::io("resolve workspace", workspace, e))?;
        let state = workspace.join(".lm");
        let state = match fs::canonicalize(&state) {
            Ok(path) => Some(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => will_initialize.then_some(state),
            Err(e) => return Err(Error::io("resolve control directory", state, e)),
        };
        let mut mounts: Vec<BindMount> = Vec::with_capacity(specs.len());
        for spec in specs {
            let invalid = |why: &str| Error::Message(format!("bind mount {spec}: {why}"));
            let guest = Path::new(&spec.guest);
            for reserved in RESERVED_MOUNT_DIRS.iter().chain(RESERVED_RUNTIME_PATHS) {
                if overlaps(guest, Path::new(reserved)) {
                    return Err(invalid(&format!(
                        "guest target overlaps reserved path {reserved}"
                    )));
                }
            }
            for scratch in ["/tmp", "/var/tmp"] {
                if Path::new(scratch).starts_with(guest) {
                    return Err(invalid(&format!(
                        "guest target overlaps reserved path {scratch}"
                    )));
                }
            }
            if let Some(other) = mounts
                .iter()
                .find(|m| overlaps(guest, Path::new(m.guest())))
            {
                return Err(invalid(&format!("guest target overlaps {}", other.guest())));
            }
            let source = cwd.join(&spec.host);
            let host = fs::canonicalize(&source)
                .map_err(|e| invalid(&format!("resolve host source {source:?}: {e}")))?;
            if host == Path::new("/") {
                return Err(invalid("cannot mount the host filesystem root"));
            }
            if !host.to_str().is_some_and(wire_safe) {
                return Err(invalid(
                    "resolved host path must be UTF-8 and cannot contain NUL, ':', ',' or ';'",
                ));
            }
            if state.as_ref().is_some_and(|state| overlaps(&host, state)) {
                return Err(invalid(
                    "host source overlaps the workspace's .lm control directory",
                ));
            }
            let metadata = fs::metadata(&host)
                .map_err(|e| invalid(&format!("inspect host source {host:?}: {e}")))?;
            if !metadata.is_file() && !metadata.is_dir() {
                return Err(invalid("host source must be a regular file or directory"));
            }
            if metadata.is_file() && spec.mode == MountMode::ReadWrite {
                return Err(invalid("regular files can only be mounted read-only (ro)"));
            }
            mounts.push(BindMount {
                host,
                guest: spec.guest.clone(),
                mode: spec.mode,
                is_file: metadata.is_file(),
            });
        }
        Ok(Self(mounts))
    }

    pub fn entries(&self) -> &[BindMount] {
        &self.0
    }

    /// `path` must already be absolute and resolved.
    pub fn overlapping_source(&self, path: &Path) -> Option<&Path> {
        self.0
            .iter()
            .find(|m| overlaps(path, m.host()))
            .map(BindMount::host)
    }

    /// `path` must already be absolute and resolved. For a staging parent, only
    /// a source containing the parent would expose the new private directory.
    pub fn covering_source(&self, path: &Path) -> Option<&Path> {
        self.0
            .iter()
            .find(|m| path.starts_with(m.host()))
            .map(BindMount::host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_log_directory_cannot_be_shadowed() {
        let workspace = std::env::current_dir().unwrap();
        for path in [BASH_LOG_DIR.to_owned(), format!("{BASH_LOG_DIR}/file")] {
            let spec = format!(".:{path}:ro").parse().unwrap();
            let error = BindMounts::prepare(&[spec], &workspace, &workspace, false).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("reserved path {BASH_LOG_DIR}"))
            );
        }
    }

    #[test]
    fn syntax_is_strict_and_normalizes_targets() {
        let parse = |value: &str| value.parse::<BindMountSpec>();
        let mount = parse("./space here://project/./out/").unwrap();
        assert_eq!(mount.to_string(), "./space here:/project/out:ro");
        assert_eq!(parse("./a:/target:rw").unwrap().mode, MountMode::ReadWrite);
        for value in [
            "",
            "a",
            ":/b",
            "a:",
            "a:b",
            "a:/",
            "a:/./",
            "a:/b:",
            "a:/b:RW",
            "a:/b:rw:ro",
            "a:/b/../c",
            "a,b:/c",
            "a:/b;c",
            "a:/b\0",
        ] {
            assert!(parse(value).is_err(), "{value:?}");
        }
    }
}
