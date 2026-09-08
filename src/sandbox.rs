use std::{
    collections::VecDeque,
    ffi::OsString,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use microsandbox::{ExecControl, ExecEvent, Sandbox};
use tokio::sync::{Mutex, mpsc::UnboundedSender};
use uuid::Uuid;

use crate::{
    config::EffectiveSandboxConfig,
    error::{Error, Result},
    event::{BashStream, ProgressEvent},
    sandbox_network::network_policy,
};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const GUEST_WORKSPACE_ROOT: &str = "/workspace";

#[derive(Clone)]
pub struct SandboxTurn {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SandboxTurn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SandboxTurn")
            .field("cwd", &self.inner.cwd)
            .field("stopped", &self.inner.stopped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

struct Inner {
    runtime: Runtime,
    cwd: PathBuf,
    active_exec: Mutex<Option<ExecControl>>,
    shutdown_lock: Mutex<()>,
    stopped: AtomicBool,
    readonly: bool,
}

enum Runtime {
    Microsandbox(Box<Sandbox>),
    #[cfg(test)]
    Host,
}

#[derive(Debug)]
pub(crate) struct CommandOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Debug)]
pub(crate) enum CommandError {
    Timeout,
    Message(String),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FileMetadata {
    pub is_file: bool,
    pub is_symlink: bool,
    pub is_dir: bool,
    pub mode: u32,
    pub size: u64,
}

impl SandboxTurn {
    pub async fn start(
        config: &EffectiveSandboxConfig,
        workspace_root: &Path,
        cwd: &Path,
        readonly: bool,
    ) -> Result<Self> {
        if microsandbox::default_backend_info().kind != microsandbox::BackendKind::Local {
            return Err(Error::Sandbox(
                "lm requires microsandbox's local microVM backend for workspace isolation".into(),
            ));
        }
        let workspace_root = std::fs::canonicalize(workspace_root).map_err(|error| {
            Error::Sandbox(format!(
                "resolve workspace {}: {error}",
                workspace_root.display()
            ))
        })?;
        let cwd = std::fs::canonicalize(cwd).map_err(|error| {
            Error::Sandbox(format!(
                "resolve invocation directory {}: {error}",
                cwd.display()
            ))
        })?;
        if workspace_root == Path::new("/") {
            return Err(Error::Sandbox(
                "the host filesystem root cannot be mounted as a sandbox workspace".into(),
            ));
        }
        if !cwd.starts_with(&workspace_root) {
            return Err(Error::Sandbox(format!(
                "invocation directory {} is outside workspace {}",
                cwd.display(),
                workspace_root.display()
            )));
        }
        let lm_dir = workspace_root.join(".lm");
        if lm_dir.is_dir() && cwd.starts_with(&lm_dir) {
            return Err(Error::Sandbox(
                "lm cannot be invoked from inside its .lm control directory".into(),
            ));
        }
        let guest_root = PathBuf::from(GUEST_WORKSPACE_ROOT);
        let guest_cwd = guest_root.join(
            cwd.strip_prefix(&workspace_root)
                .expect("invocation directory was verified to be inside workspace"),
        );
        let guest_root_utf8 = utf8_path(&guest_root, "guest workspace")?;
        let guest_cwd_utf8 = utf8_path(&guest_cwd, "guest invocation directory")?;
        let name = format!("lm-{}", Uuid::new_v4().simple());

        let mut builder = Sandbox::builder(&name)
            .image(config.image.clone())
            .cpus(config.vcpus)
            .memory(config.memory_mib)
            .security(microsandbox::sandbox::SecurityProfile::Restricted)
            .workdir(guest_cwd_utf8)
            .volume(guest_root_utf8, |mount| {
                let mount = mount
                    .bind(&workspace_root)
                    .stat_virtualization(microsandbox::sandbox::StatVirtualization::Off);
                if readonly { mount.readonly() } else { mount }
            })
            .ephemeral(true);
        if lm_dir.is_dir() {
            let guest_lm_dir = utf8_path(&guest_root.join(".lm"), "guest .lm control directory")?;
            builder = builder.volume(guest_lm_dir, |mount| mount.tmpfs());
        }

        if config.network_allowlist.is_empty() {
            builder = builder.disable_network();
        } else {
            let policy = network_policy(&config.network_allowlist).map_err(|message| {
                Error::Sandbox(format!("configure network policy: {message}"))
            })?;
            builder = builder.network(|network| {
                network
                    .policy(policy)
                    .dns(|dns| dns.rebind_protection(false)) // FIXME: remove
            });
        }

        let sandbox = builder
            .create()
            .await
            .map_err(|error| Error::Sandbox(format!("start microVM: {error}")))?;
        Ok(Self {
            inner: Arc::new(Inner {
                runtime: Runtime::Microsandbox(Box::new(sandbox)),
                cwd: guest_cwd,
                active_exec: Mutex::new(None),
                shutdown_lock: Mutex::new(()),
                stopped: AtomicBool::new(false),
                readonly,
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(cwd: &Path) -> Self {
        Self::for_test_with_readonly(cwd, false)
    }

    /// Sets prompt metadata only; the host test runtime does not enforce mounts.
    #[cfg(test)]
    pub(crate) fn for_test_with_readonly(cwd: &Path, readonly: bool) -> Self {
        Self {
            inner: Arc::new(Inner {
                runtime: Runtime::Host,
                cwd: cwd.to_path_buf(),
                active_exec: Mutex::new(None),
                shutdown_lock: Mutex::new(()),
                stopped: AtomicBool::new(false),
                readonly,
            }),
        }
    }

    pub(crate) fn readonly(&self) -> bool {
        self.inner.readonly
    }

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
                            .read_handle(handle, offset, Some(CHUNK_SIZE))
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

    pub(crate) async fn run_shell(
        &self,
        command: &str,
        timeout: Duration,
        max_output_bytes: usize,
        progress: Option<&UnboundedSender<ProgressEvent>>,
    ) -> std::result::Result<CommandOutput, CommandError> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                let cwd = guest_path(&self.inner.cwd).map_err(CommandError::Message)?;
                let mut handle = sandbox
                    .shell_stream_with(command, |exec| exec.cwd(cwd).stdin_null())
                    .await
                    .map_err(|error| CommandError::Message(format!("start shell: {error}")))?;
                let control = handle.control();
                *self.inner.active_exec.lock().await = Some(control.clone());
                let result = tokio::time::timeout(
                    timeout,
                    collect_bounded(&mut handle, max_output_bytes, progress),
                )
                .await;
                *self.inner.active_exec.lock().await = None;
                match result {
                    Ok(result) => result,
                    Err(_) => {
                        let _ = control.kill().await;
                        let _ = tokio::time::timeout(CLEANUP_TIMEOUT, handle.wait()).await;
                        Err(CommandError::Timeout)
                    }
                }
            }
            #[cfg(test)]
            Runtime::Host => {
                crate::sandbox_host::run_shell(
                    &self.inner.cwd,
                    command,
                    timeout,
                    max_output_bytes,
                    progress,
                )
                .await
            }
        }
    }

    pub async fn cancel_active(&self) {
        let control = self.inner.active_exec.lock().await.clone();
        if let Some(control) = control {
            let _ = control.kill().await;
        }
    }

    pub async fn shutdown(&self) -> std::result::Result<(), String> {
        let _guard = self.inner.shutdown_lock.lock().await;
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.cancel_active().await;
        let result = match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => sandbox
                .stop_with_timeout(CLEANUP_TIMEOUT)
                .await
                .map_err(|error| error.to_string()),
            #[cfg(test)]
            Runtime::Host => Ok(()),
        };
        if result.is_ok() {
            self.inner.stopped.store(true, Ordering::SeqCst);
        }
        result
    }
}

async fn collect_bounded(
    handle: &mut microsandbox::ExecHandle,
    max_output_bytes: usize,
    progress: Option<&UnboundedSender<ProgressEvent>>,
) -> std::result::Result<CommandOutput, CommandError> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    while let Some(event) = handle.recv().await {
        match event {
            ExecEvent::Started { .. } => {}
            ExecEvent::Stdout(bytes) => {
                let kept =
                    append_bounded(&mut stdout, &bytes, max_output_bytes, &mut stdout_truncated);
                send_bash_output(progress, BashStream::Stdout, &bytes[..kept]);
            }
            ExecEvent::Stderr(bytes) => {
                let kept =
                    append_bounded(&mut stderr, &bytes, max_output_bytes, &mut stderr_truncated);
                send_bash_output(progress, BashStream::Stderr, &bytes[..kept]);
            }
            ExecEvent::Exited { code } => {
                return Ok(CommandOutput {
                    code,
                    stdout,
                    stderr,
                    stdout_truncated,
                    stderr_truncated,
                });
            }
            ExecEvent::Failed(error) => {
                return Err(CommandError::Message(format!(
                    "start shell in guest: {error:?}"
                )));
            }
            // Stdin errors are explicitly non-terminal in the SDK. This
            // execution uses null stdin, so keep draining until the exit event.
            ExecEvent::StdinError(_) => {}
        }
    }
    Err(CommandError::Message(
        "shell stream ended without an exit status".into(),
    ))
}

fn append_bounded(target: &mut Vec<u8>, bytes: &[u8], limit: usize, truncated: &mut bool) -> usize {
    let remaining = limit.saturating_sub(target.len());
    let keep = remaining.min(bytes.len());
    target.extend_from_slice(&bytes[..keep]);
    *truncated |= keep < bytes.len();
    keep
}

fn send_bash_output(
    progress: Option<&UnboundedSender<ProgressEvent>>,
    stream: BashStream,
    bytes: &[u8],
) {
    if !bytes.is_empty()
        && let Some(progress) = progress
    {
        let _ = progress.send(ProgressEvent::BashOutput {
            stream,
            bytes: bytes.to_vec(),
        });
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

fn utf8_path(path: &Path, label: &str) -> Result<String> {
    path.to_str().map(ToOwned::to_owned).ok_or_else(|| {
        Error::Sandbox(format!(
            "{label} path must be valid UTF-8: {}",
            path.display()
        ))
    })
}

fn guest_path(path: &Path) -> std::result::Result<String, String> {
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("path must be valid UTF-8: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_resolve_from_invocation_directory() {
        let sandbox = SandboxTurn::for_test(Path::new("/tmp/project/src"));
        assert_eq!(
            sandbox.resolve("../Cargo.toml").unwrap(),
            Path::new("/tmp/project/src/../Cargo.toml")
        );
        assert_eq!(
            sandbox.resolve("/etc/hosts").unwrap(),
            Path::new("/etc/hosts")
        );
    }

    #[tokio::test]
    #[ignore = "requires the microsandbox runtime and hardware virtualization"]
    async fn real_microvm_readonly_workspace_rejects_mutation() {
        use crate::tools::files::{self, EditArgs, ReadArgs, WriteArgs};

        // Exercise both context-style mounts and standalone invocation roots.
        for context in [false, true] {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            std::fs::write(temp.path().join("note.txt"), "original").unwrap();
            std::fs::create_dir(temp.path().join("nested")).unwrap();
            std::os::unix::fs::symlink("note.txt", temp.path().join("link")).unwrap();
            if context {
                std::fs::create_dir(temp.path().join(".lm")).unwrap();
                std::fs::write(temp.path().join(".lm/secret"), "host state").unwrap();
            }
            let config = EffectiveSandboxConfig {
                image: "alpine".into(),
                memory_mib: 512,
                vcpus: 1,
                network_allowlist: Vec::new(),
            };
            let cwd = if context {
                temp.path().join("nested")
            } else {
                temp.path().to_path_buf()
            };
            let sandbox = SandboxTurn::start(&config, temp.path(), &cwd, true)
                .await
                .unwrap();
            let expected_cwd = if context {
                "/workspace/nested"
            } else {
                "/workspace"
            };
            let output = sandbox.run_shell(
                &format!("test \"$(pwd)\" = {expected_cwd} && test ! -e /workspace/.lm/secret && test \"$(cat /workspace/note.txt)\" = original"),
                Duration::from_secs(30), 1024, None,
            ).await.unwrap();
            assert_eq!(output.code, 0);

            for command in [
                "printf changed > /workspace/note.txt",
                "touch /workspace/new.txt",
                "mkdir /workspace/new-dir",
                "mv /workspace/note.txt /workspace/renamed.txt",
                "rm /workspace/note.txt",
                "printf changed > /workspace/link",
                "ln -s /workspace/note.txt /tmp/workspace-link && printf changed > /tmp/workspace-link",
            ] {
                let output = sandbox
                    .run_shell(command, Duration::from_secs(30), 1024, None)
                    .await
                    .unwrap();
                assert_ne!(output.code, 0, "unexpected success: {command}");
            }
            let relative = if context { "../note.txt" } else { "note.txt" };
            for path in [
                relative,
                "/workspace/new.txt",
                "/workspace/link",
                "/tmp/workspace-link",
            ] {
                assert!(
                    files::write(
                        &sandbox,
                        WriteArgs {
                            path: path.into(),
                            content: "changed".into()
                        }
                    )
                    .await
                    .is_err()
                );
            }
            for path in [relative, "/workspace/link", "/tmp/workspace-link"] {
                assert!(
                    files::edit(
                        &sandbox,
                        EditArgs {
                            path: path.into(),
                            old_text: "original".into(),
                            new_text: "changed".into()
                        }
                    )
                    .await
                    .is_err()
                );
            }
            assert_eq!(
                files::read(
                    &sandbox,
                    ReadArgs {
                        path: relative.into(),
                        offset: 1,
                        limit: 1
                    }
                )
                .await
                .unwrap(),
                "original"
            );

            files::write(
                &sandbox,
                WriteArgs {
                    path: "/tmp/scratch".into(),
                    content: "original".into(),
                },
            )
            .await
            .unwrap();
            files::edit(
                &sandbox,
                EditArgs {
                    path: "/tmp/scratch".into(),
                    old_text: "original".into(),
                    new_text: "edited".into(),
                },
            )
            .await
            .unwrap();
            let output = sandbox
                .run_shell(
                    "test \"$(cat /tmp/scratch)\" = edited && printf shell > /tmp/shell-scratch",
                    Duration::from_secs(30),
                    1024,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(output.code, 0);
            sandbox.shutdown().await.unwrap();

            assert_eq!(
                std::fs::read_to_string(temp.path().join("note.txt")).unwrap(),
                "original"
            );
            assert!(temp.path().join("link").is_symlink());
            assert!(!temp.path().join("new.txt").exists());
            assert!(!temp.path().join("new-dir").exists());
            assert!(!temp.path().join("renamed.txt").exists());
            if context {
                assert_eq!(
                    std::fs::read_to_string(temp.path().join(".lm/secret")).unwrap(),
                    "host state"
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires the microsandbox runtime and hardware virtualization"]
    async fn real_microvm_persists_workspace_and_hides_lm_state() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir(temp.path().join(".lm")).unwrap();
        std::fs::write(temp.path().join(".lm/secret"), "host state").unwrap();
        let config = EffectiveSandboxConfig {
            image: "alpine".into(),
            memory_mib: 512,
            vcpus: 1,
            network_allowlist: Vec::new(),
        };
        let invocation_dir = temp.path().join("nested");
        std::fs::create_dir(&invocation_dir).unwrap();
        let sandbox = SandboxTurn::start(&config, temp.path(), &invocation_dir, false)
            .await
            .unwrap();
        let output = sandbox
            .run_shell(
                "test \"$(pwd)\" = /workspace/nested && test ! -e ../.lm/secret && printf isolated > ../result.txt",
                Duration::from_secs(30),
                1024,
                None,
            )
            .await
            .unwrap();
        assert_eq!(output.code, 0);

        // File tools share the guest filesystem with the shell, including
        // symlinks from the workspace to ephemeral guest paths.
        use crate::tools::files::{self, EditArgs, ReadArgs, WriteArgs};
        let output = sandbox
            .run_shell(
                "ln -s /tmp/lm-guest-file /workspace/guest-link",
                Duration::from_secs(30),
                1024,
                None,
            )
            .await
            .unwrap();
        assert_eq!(output.code, 0);
        files::write(
            &sandbox,
            WriteArgs {
                path: "../guest-link".into(),
                content: "original".into(),
            },
        )
        .await
        .unwrap();
        files::edit(
            &sandbox,
            EditArgs {
                path: "../guest-link".into(),
                old_text: "original".into(),
                new_text: "edited".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            files::read(
                &sandbox,
                ReadArgs {
                    path: "/tmp/lm-guest-file".into(),
                    offset: 1,
                    limit: 1,
                }
            )
            .await
            .unwrap(),
            "edited"
        );
        let output = sandbox
            .run_shell(
                "test -L /workspace/guest-link && test \"$(cat /workspace/guest-link)\" = edited",
                Duration::from_secs(30),
                1024,
                None,
            )
            .await
            .unwrap();
        assert_eq!(output.code, 0);
        sandbox.shutdown().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("result.txt")).unwrap(),
            "isolated"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join(".lm/secret")).unwrap(),
            "host state"
        );
    }
}
