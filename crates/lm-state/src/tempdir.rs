use std::{fs::Permissions, os::unix::fs::PermissionsExt, path::Path};

use lm_core::{Error, Result};
use tempfile::TempDir;

/// Private staging must not be visible through the sandbox's workspace mount.
/// Create under the same resolved parent that we checked, not its symlink.
pub fn outside_workspace(tmp: &Path, workspace: &Path, prefix: &str) -> Result<TempDir> {
    outside_mounts(tmp, workspace, &lm_core::BindMounts::default(), prefix)
}

pub(crate) fn outside_mounts(
    tmp: &Path,
    workspace: &Path,
    mounts: &lm_core::BindMounts,
    prefix: &str,
) -> Result<TempDir> {
    let canonical = |p: &Path| p.canonicalize().map_err(|e| Error::io("resolve", p, e));
    let tmp = canonical(tmp)?;
    if tmp.starts_with(canonical(workspace)?) {
        return Err(Error::Message("use a TMPDIR outside the workspace".into()));
    }
    if let Some(source) = mounts.covering_source(&tmp) {
        return Err(Error::Message(format!(
            "use a TMPDIR outside bind mount source {} for skill staging",
            source.display()
        )));
    }
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&tmp)
        .map_err(|e| Error::io("create private temporary directory in", tmp, e))
}
