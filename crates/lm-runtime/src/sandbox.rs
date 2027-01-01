mod bash_log_guest;
mod bash_logs;
mod bash_tail;
mod command;
mod exec;
mod secrets;

pub use command::exec_command;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use microsandbox::{ExecControl, Sandbox};
use tokio::sync::Mutex;
use uuid::Uuid;

use lm_core::{
    BindMounts, Cancellation, Error, MountMode, PortMapping, RESERVED_MOUNT_DIRS,
    RemotePortMapping, Result, validate_ports, validate_remote_ports,
};
use lm_state::{
    config::EffectiveSandboxConfig,
    skills::{GUEST_ROOT, PreparedSkills},
};

use crate::sandbox_network::network_policy;

use bash_logs::LogStore;
#[cfg(test)]
pub(crate) use exec::CommandCapture;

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
    // Own the host snapshot for the lifetime of its guest mount.
    _skills: Option<PreparedSkills>,
    bash_logs: std::result::Result<LogStore, String>,
    runtime: Runtime,
    cwd: PathBuf,
    active_exec: Mutex<Option<ExecControl>>,
    shutdown_lock: Mutex<()>,
    stopped: AtomicBool,
    allow_writes: bool,
    mounts: BindMounts,
    forwards: Mutex<Option<crate::sandbox_forward::ReverseForwards>>,
}

// Startup can be cancelled while reverse listeners are awaiting readiness.
// The SDK does not stop a VM merely because its Sandbox handle is dropped.
struct StartupSandbox {
    sandbox: Option<Sandbox>,
    skills: Option<PreparedSkills>,
}

impl Drop for StartupSandbox {
    fn drop(&mut self) {
        if let Some(sandbox) = self.sandbox.take() {
            let skills = self.skills.take();
            tokio::spawn(async move {
                if let Err(error) = sandbox.stop_with_timeout(CLEANUP_TIMEOUT).await {
                    eprintln!("warning: stop cancelled sandbox startup: {error}");
                }
                drop(skills);
            });
        }
    }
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
    pub model_output: Option<String>,
}

#[derive(Debug)]
pub(crate) enum CommandError {
    Timeout(String),
    Message(String),
}

pub struct SandboxStart<'a> {
    pub config: &'a EffectiveSandboxConfig,
    pub secrets: &'a lm_state::config::SecretGrants,
    pub workspace_root: &'a Path,
    pub cwd: &'a Path,
    pub allow_writes: bool,
    pub ports: &'a [PortMapping],
    pub remote_ports: &'a [RemotePortMapping],
    pub skills: Option<PreparedSkills>,
    pub mounts: &'a BindMounts,
}

impl SandboxTurn {
    #[cfg(test)]
    pub async fn start(
        config: &EffectiveSandboxConfig,
        workspace_root: &Path,
        cwd: &Path,
        allow_writes: bool,
        ports: &[PortMapping],
    ) -> Result<Self> {
        Self::start_configured(SandboxStart {
            secrets: &Default::default(),
            config,
            workspace_root,
            cwd,
            allow_writes,
            ports,
            remote_ports: &[],
            skills: None,
            mounts: &BindMounts::default(),
        })
        .await
    }

    #[cfg(test)]
    async fn start_configured(start: SandboxStart<'_>) -> Result<Self> {
        Self::start_cancellable(start, &Cancellation::new()).await
    }

    pub(crate) async fn start_cancellable(
        start: SandboxStart<'_>,
        cancellation: &Cancellation,
    ) -> Result<Self> {
        if cancellation.is_cancelled() {
            return Err(Error::Interrupted);
        }
        let SandboxStart {
            secrets,
            config,
            workspace_root,
            cwd,
            allow_writes,
            ports,
            remote_ports,
            skills,
            mounts,
        } = start;
        secrets.check_network(config)?;
        validate_remote_ports(remote_ports).map_err(Error::Sandbox)?;
        validate_ports(ports).map_err(Error::Sandbox)?;
        check_host_ports(ports)?;
        let backend = microsandbox::configured_context();
        let backend_info = backend
            .info()
            .map_err(|error| Error::Sandbox(format!("detect microsandbox backend: {error}")))?;
        if backend_info.kind != microsandbox::ContextKind::Local {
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
        let local_backend = backend.as_local().ok_or_else(|| {
            Error::Sandbox("selected local microsandbox context is unavailable".into())
        })?;
        protect_backend_paths(local_backend, mounts, &workspace_root)?;
        let image = cancellation
            .run_until_cancelled(crate::sandbox_image::resolve(local_backend, &config.image))
            .await
            .ok_or(Error::Interrupted)?
            .map_err(Error::Sandbox)?;
        let name = format!("lm-{}", Uuid::new_v4().simple());

        // Retain the checked destination so backend selection cannot change
        // between validation and creation.
        let mut builder = Sandbox::ctx(backend.as_ref())
            .builder(&name)
            .image_with(|root| root.oci(image.reference))
            .cpus(config.vcpus)
            .memory(config.memory_mib)
            .security(microsandbox::sandbox::SecurityProfile::Restricted)
            .workdir(guest_cwd_utf8)
            .volume(guest_root_utf8, |mount| {
                let mount = mount
                    .bind(&workspace_root)
                    .stat_virtualization(microsandbox::sandbox::StatVirtualization::Off);
                if allow_writes {
                    mount
                } else {
                    mount.readonly()
                }
            })
            .ephemeral(true);
        if !mounts.entries().is_empty() {
            builder = add_bind_mounts(builder, mounts);
        }
        if image.cached_only {
            // Containerfile images are loaded into Microsandbox directly and
            // have no registry to fall back to.
            builder = builder.pull_policy(microsandbox::sandbox::PullPolicy::Never);
        }
        if let Some(skills) = &skills {
            builder = builder.volume(GUEST_ROOT, |mount| {
                mount
                    .bind(skills.directory())
                    .stat_virtualization(microsandbox::sandbox::StatVirtualization::Off)
                    .readonly()
            });
        }
        if lm_dir.is_dir() {
            let guest_lm_dir = utf8_path(&guest_root.join(".lm"), "guest .lm control directory")?;
            builder = builder.volume(guest_lm_dir, |mount| mount.tmpfs());
        }

        let policy = network_policy(config.network, &config.network_allowlist, ports)
            .map_err(|message| Error::Sandbox(format!("configure network policy: {message}")))?;
        if let Some(policy) = policy {
            builder = builder.network(|network| {
                let network = network.policy(policy).tls(|tls| tls.enabled(true));
                if config.dns_nameservers.is_empty() {
                    network
                } else {
                    network.dns(|dns| dns.nameservers(config.dns_nameservers.iter().copied()))
                }
            });
        } else {
            builder = builder.disable_network();
        }

        for port in ports {
            builder = builder.port(port.host, port.guest);
        }

        let mut forwards = if remote_ports.is_empty() {
            None
        } else {
            Some(
                crate::sandbox_forward::ReverseForwards::prepare(remote_ports, mounts)
                    .map_err(Error::Sandbox)?,
            )
        };
        if let Some(forwards) = &forwards {
            for (path, port) in &forwards.routes {
                builder = builder.vsock(path, *port);
            }
        }
        builder = secrets::configure(builder, secrets);
        let sandbox = cancellation
            .run_until_cancelled(builder.create())
            .await
            .ok_or(Error::Interrupted)?
            .map_err(|error| {
                Error::Sandbox(format!(
                    "start microVM (published ports {ports:?}): {error}"
                ))
            })?;
        let mut startup = StartupSandbox {
            sandbox: Some(sandbox),
            skills,
        };
        let sandbox = startup.sandbox.as_ref().expect("startup owns sandbox");
        // Once we own a VM, cancellation must wait for cleanup before the
        // CLI tears down Tokio. Drop is only a fallback for aborted tasks.
        if let Some(forwards) = &mut forwards {
            let ready = cancellation
                .run_until_cancelled(forwards.start_guest(sandbox, remote_ports))
                .await
                .ok_or(Error::Interrupted)
                .and_then(|result| result.map_err(Error::Sandbox));
            if let Err(error) = ready {
                forwards.shutdown().await;
                if let Err(cleanup) = sandbox.stop_with_timeout(CLEANUP_TIMEOUT).await {
                    eprintln!("warning: stop sandbox after forwarding failure: {cleanup}");
                }
                startup.sandbox.take();
                return Err(error);
            }
        }
        let sandbox = startup.sandbox.take().expect("startup owns sandbox");
        Ok(Self {
            inner: Arc::new(Inner {
                forwards: Mutex::new(forwards),
                _skills: startup.skills.take(),
                bash_logs: Ok(LogStore::guest()),
                runtime: Runtime::Microsandbox(Box::new(sandbox)),
                cwd: guest_cwd,
                active_exec: Mutex::new(None),
                shutdown_lock: Mutex::new(()),
                stopped: AtomicBool::new(false),
                allow_writes,
                mounts: mounts.clone(),
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(cwd: &Path) -> Self {
        Self::for_test_with_allow_writes(cwd, false)
    }

    /// Sets prompt metadata only; the host test runtime does not enforce mounts.
    #[cfg(test)]
    pub(crate) fn for_test_with_allow_writes(cwd: &Path, allow_writes: bool) -> Self {
        Self {
            inner: Arc::new(Inner {
                runtime: Runtime::Host,
                _skills: None,
                bash_logs: LogStore::host(),
                forwards: Mutex::new(None),
                cwd: cwd.to_path_buf(),
                active_exec: Mutex::new(None),
                shutdown_lock: Mutex::new(()),
                stopped: AtomicBool::new(false),
                allow_writes,
                mounts: BindMounts::default(),
            }),
        }
    }

    pub(crate) fn allow_writes(&self) -> bool {
        self.inner.allow_writes
    }

    pub(crate) fn mounts(&self) -> &BindMounts {
        &self.inner.mounts
    }

    pub async fn shutdown(&self) -> std::result::Result<(), String> {
        let _guard = self.inner.shutdown_lock.lock().await;
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.cancel_active().await;
        if let Some(mut forwards) = self.inner.forwards.lock().await.take() {
            forwards.shutdown().await;
        }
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
        #[cfg(test)]
        if let Ok(logs) = &self.inner.bash_logs {
            logs.close()
                .map_err(|error| format!("remove test bash logs: {error}"))?;
        }
        result
    }
}

/// The SDK starts listeners asynchronously and only logs bind failures. Catch
/// occupied/unbindable host ports before provisioning. The SDK cannot accept
/// these sockets, so a bind race after this preflight remains possible.
fn check_host_ports(ports: &[PortMapping]) -> Result<()> {
    let mut listeners = Vec::with_capacity(ports.len());
    for port in ports {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port.host))
            .map_err(|error| {
                Error::Sandbox(format!(
                    "publish TCP port {}:{} on 127.0.0.1: {error}",
                    port.host, port.guest
                ))
            })?;
        listeners.push(listener);
    }
    Ok(())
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

// Some SDK directories are created during provisioning. Resolve their deepest
// existing ancestor, so a new directory below a host symlink is checked too.
fn resolve_future_path(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(error);
            };
            if path.symlink_metadata().is_ok() {
                return Err(error);
            }
            Ok(resolve_future_path(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn protect_backend_paths(
    local: &microsandbox::LocalContext,
    mounts: &BindMounts,
    workspace: &Path,
) -> Result<()> {
    // Other sandboxes can have live credentials even when this one has no grants.
    for path in [
        local.config().home(),
        local.config().secrets_dir(),
        local.sandboxes_dir(),
        local.cache_dir(),
    ] {
        let path = std::path::absolute(&path)
            .map_err(|e| Error::io("resolve Microsandbox storage", &path, e))?;
        let resolved = resolve_future_path(&path)
            .map_err(|e| Error::io("resolve Microsandbox storage", &path, e))?;
        if resolved.starts_with(workspace) || workspace.starts_with(&resolved) {
            return Err(Error::Sandbox(
                "workspace overlaps private Microsandbox storage".into(),
            ));
        }
        if let Some(source) = mounts.overlapping_source(&resolved) {
            return Err(Error::Sandbox(format!(
                "bind mount source {} overlaps private Microsandbox storage {}",
                source.display(),
                resolved.display()
            )));
        }
    }
    Ok(())
}

fn add_bind_mounts(
    mut builder: microsandbox::sandbox::SandboxBuilder,
    mounts: &BindMounts,
) -> microsandbox::sandbox::SandboxBuilder {
    // Microsandbox 0.8.3 applies OCI patches to the private root disk before
    // guest init attaches any shares. Its OCI mkdir and text patches reject
    // non-directory parents, including symlinks. Mkdir also rejects a symlink
    // at its leaf; a replace-text patch installs a regular file at that exact
    // leaf without following the image's old entry. Prepare system mountpoints
    // too, so one of those mounts cannot land *on* a prepared user target.
    builder = builder.root_disk_with(|disk| disk).patch(|mut patch| {
        for path in RESERVED_MOUNT_DIRS {
            patch = patch.mkdir(*path, None);
        }
        for mount in mounts.entries() {
            patch = if mount.is_file() {
                patch.text(mount.guest(), "", Some(0o644), true)
            } else {
                patch.mkdir(mount.guest(), None)
            };
        }
        patch
    });
    for mount in mounts.entries() {
        builder = builder.volume(mount.guest(), |volume| {
            let volume = volume
                .bind(mount.host())
                .stat_virtualization(microsandbox::sandbox::StatVirtualization::Off);
            match mount.mode() {
                MountMode::ReadOnly => volume.readonly(),
                MountMode::ReadWrite => volume,
            }
        });
    }
    builder
}

#[cfg(test)]
mod tests;
