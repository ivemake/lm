use std::{
    collections::VecDeque,
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

use super::{FileMetadata, Runtime, SandboxTurn, guest_path};

impl SandboxTurn {
    pub(crate) fn resolve(&self, raw: &str) -> std::result::Result<PathBuf, String> {
        if raw.contains('\0') {
            return Err("path cannot contain NUL".into());
        }
        let path = Path::new(raw);
        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.inner.cwd.join(path)
        })
    }

    pub(crate) async fn read_link(&self, path: &Path) -> std::result::Result<PathBuf, String> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => sandbox
                .fs()
                .read_link(&guest_path(path)?)
                .await
                .map(PathBuf::from)
                .map_err(|error| error.to_string()),
            #[cfg(test)]
            Runtime::Host => std::fs::read_link(path).map_err(|error| error.to_string()),
        }
    }

    /// Resolve a guest write destination so atomic replacement preserves symlinks.
    /// Filesystem isolation is enforced by the sandbox, not by path restrictions.
    pub(crate) async fn resolve_write_destination(
        &self,
        path: &Path,
    ) -> std::result::Result<PathBuf, String> {
        const MAX_SYMLINKS: usize = 40;
        let mut pending = owned_components(path);
        let mut resolved = PathBuf::new();
        let mut symlink_count = 0;

        while let Some(component) = pending.pop_front() {
            match component {
                OwnedComponent::Root => {
                    resolved.clear();
                    resolved.push(Path::new("/"));
                }
                OwnedComponent::Parent => {
                    resolved.pop();
                }
                OwnedComponent::Normal(part) => {
                    let candidate = resolved.join(part);
                    match self.stat(&candidate, false).await {
                        Ok(metadata) if metadata.is_symlink => {
                            symlink_count += 1;
                            if symlink_count > MAX_SYMLINKS {
                                return Err(format!(
                                    "symbolic link {} has too many levels",
                                    path.display()
                                ));
                            }
                            let target = self.read_link(&candidate).await.map_err(|error| {
                                format!("read symbolic link {}: {error}", candidate.display())
                            })?;
                            prepend_components(&mut pending, &target);
                        }
                        Ok(metadata) => {
                            if !pending.is_empty() && !metadata.is_dir {
                                return Err(format!(
                                    "resolve {}: not a directory",
                                    candidate.display()
                                ));
                            }
                            resolved = candidate;
                        }
                        Err(_) if pending.is_empty() => {
                            resolved = candidate;
                            return Ok(resolved);
                        }
                        Err(error) => {
                            return Err(format!("resolve {}: {error}", candidate.display()));
                        }
                    }
                }
            }
        }

        Ok(resolved)
    }

    pub(crate) async fn stat(
        &self,
        path: &Path,
        follow_symlink: bool,
    ) -> std::result::Result<FileMetadata, String> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                let path = guest_path(path)?;
                let metadata = sandbox
                    .fs()
                    .stat_with_follow(&path, follow_symlink)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(FileMetadata {
                    is_file: metadata.kind == microsandbox::sandbox::FsEntryKind::File,
                    is_symlink: metadata.kind == microsandbox::sandbox::FsEntryKind::Symlink,
                    is_dir: metadata.kind == microsandbox::sandbox::FsEntryKind::Directory,
                    mode: metadata.mode,
                    size: metadata.size,
                })
            }
            #[cfg(test)]
            Runtime::Host => {
                let metadata = if follow_symlink {
                    std::fs::metadata(path)
                } else {
                    std::fs::symlink_metadata(path)
                }
                .map_err(|error| error.to_string())?;
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.permissions().mode()
                };
                #[cfg(not(unix))]
                let mode = 0o644;
                Ok(FileMetadata {
                    is_file: metadata.file_type().is_file(),
                    is_symlink: metadata.file_type().is_symlink(),
                    is_dir: metadata.file_type().is_dir(),
                    mode,
                    size: metadata.len(),
                })
            }
        }
    }

    pub(crate) async fn read_chunks<F>(
        &self,
        path: &Path,
        mut consume: F,
    ) -> std::result::Result<(), String>
    where
        F: FnMut(&[u8]) -> bool,
    {
        const CHUNK_SIZE: u64 = 64 * 1024;
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                let fs = sandbox.fs();
                let handle = fs
                    .open_file(
                        &guest_path(path)?,
                        microsandbox::sandbox::FsOpenOptions {
                            read: true,
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let result = async {
                    let mut offset = 0u64;
                    loop {
                        let bytes = fs
                            .read_handle(&handle, offset, Some(CHUNK_SIZE))
                            .await
                            .map_err(|error| error.to_string())?;
                        if bytes.is_empty() {
                            break;
                        }
                        offset = offset.saturating_add(bytes.len() as u64);
                        if !consume(&bytes) {
                            break;
                        }
                    }
                    Ok(())
                }
                .await;
                let close = fs
                    .close_handle(handle)
                    .await
                    .map_err(|error| error.to_string());
                result.and(close)
            }
            #[cfg(test)]
            Runtime::Host => {
                use std::io::Read as _;
                let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
                let mut buffer = vec![0u8; CHUNK_SIZE as usize];
                loop {
                    let count = file.read(&mut buffer).map_err(|error| error.to_string())?;
                    if count == 0 || !consume(&buffer[..count]) {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    pub(crate) async fn read_bytes_limited(
        &self,
        path: &Path,
        limit: usize,
    ) -> std::result::Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        let mut exceeded = false;
        self.read_chunks(path, |chunk| {
            let remaining = limit.saturating_add(1).saturating_sub(bytes.len());
            let keep = remaining.min(chunk.len());
            bytes.extend_from_slice(&chunk[..keep]);
            if bytes.len() > limit {
                exceeded = true;
                false
            } else {
                true
            }
        })
        .await?;
        if exceeded {
            Err(format!("file exceeds {limit} bytes"))
        } else {
            Ok(bytes)
        }
    }

    pub(crate) async fn write_bytes(
        &self,
        path: &Path,
        contents: &[u8],
    ) -> std::result::Result<(), String> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => sandbox
                .fs()
                .write(&guest_path(path)?, contents)
                .await
                .map_err(|error| error.to_string()),
            #[cfg(test)]
            Runtime::Host => std::fs::write(path, contents).map_err(|error| error.to_string()),
        }
    }

    pub(crate) async fn set_mode(&self, path: &Path, mode: u32) -> std::result::Result<(), String> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => sandbox
                .fs()
                .set_stat(
                    &guest_path(path)?,
                    false,
                    microsandbox::sandbox::FsSetAttrs {
                        mode: Some(mode),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| error.to_string()),
            #[cfg(test)]
            Runtime::Host => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                        .map_err(|error| error.to_string())
                }
                #[cfg(not(unix))]
                {
                    let _ = (path, mode);
                    Ok(())
                }
            }
        }
    }

    pub(crate) async fn rename(&self, from: &Path, to: &Path) -> std::result::Result<(), String> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => sandbox
                .fs()
                .rename(&guest_path(from)?, &guest_path(to)?)
                .await
                .map_err(|error| error.to_string()),
            #[cfg(test)]
            Runtime::Host => std::fs::rename(from, to).map_err(|error| error.to_string()),
        }
    }

    pub(crate) async fn remove_file(&self, path: &Path) {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                if let Ok(path) = guest_path(path) {
                    let _ = sandbox.fs().remove(&path).await;
                }
            }
            #[cfg(test)]
            Runtime::Host => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub(crate) async fn sync_filesystem(&self) -> std::result::Result<(), String> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                let output = sandbox
                    .exec("sync", std::iter::empty::<&str>())
                    .await
                    .map_err(|error| error.to_string())?;
                if output.status().success {
                    Ok(())
                } else {
                    Err(format!(
                        "guest sync exited with status {}: {}",
                        output.status().code,
                        String::from_utf8_lossy(output.stderr_bytes()).trim()
                    ))
                }
            }
            #[cfg(test)]
            Runtime::Host => Ok(()),
        }
    }
}

#[derive(Debug)]
enum OwnedComponent {
    Root,
    Parent,
    Normal(OsString),
}

fn owned_components(path: &Path) -> VecDeque<OwnedComponent> {
    path.components()
        .filter_map(|component| match component {
            Component::Prefix(prefix) => {
                Some(OwnedComponent::Normal(prefix.as_os_str().to_owned()))
            }
            Component::RootDir => Some(OwnedComponent::Root),
            Component::CurDir => None,
            Component::ParentDir => Some(OwnedComponent::Parent),
            Component::Normal(part) => Some(OwnedComponent::Normal(part.to_owned())),
        })
        .collect()
}

fn prepend_components(pending: &mut VecDeque<OwnedComponent>, path: &Path) {
    let mut components = owned_components(path);
    while let Some(component) = components.pop_back() {
        pending.push_front(component);
    }
}
