//! Reverse forwarding uses dedicated vsock routes, never guest IP egress.
//! Each host socket has exactly one destination; the guest cannot choose it.
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

use microsandbox::{ExecEvent, Sandbox};
use tokio::{
    net::{TcpStream, UnixListener},
    task::JoinSet,
};

use lm_core::{BindMounts, Error, RemotePortMapping, Result};

fn staging_parent(mounts: &BindMounts) -> Result<PathBuf> {
    let tmp = Path::new("/tmp");
    let tmp = tmp
        .canonicalize()
        .map_err(|e| Error::io("resolve forwarding staging", tmp, e))?;
    if let Some(source) = mounts.covering_source(&tmp) {
        return Err(Error::Sandbox(format!(
            "cannot stage reverse forwarding sockets: bind mount source {} covers {}",
            source.display(),
            tmp.display()
        )));
    }
    Ok(tmp)
}

pub fn validate_forward_staging(mounts: &BindMounts) -> Result<()> {
    if !mounts.entries().is_empty() {
        staging_parent(mounts)?;
    }
    Ok(())
}

const START_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 256;

pub(crate) struct ReverseForwards {
    // Dropping the JoinSet aborts listeners and their owned connection sets.
    tasks: JoinSet<()>,
    directory: tempfile::TempDir,
    pub routes: Vec<(PathBuf, u32)>,
}

impl ReverseForwards {
    pub fn prepare(
        ports: &[RemotePortMapping],
        mounts: &BindMounts,
    ) -> std::result::Result<Self, String> {
        // A private, short absolute path also fits macOS's Unix socket limit.
        let directory = tempfile::Builder::new()
            .prefix("lm-forward-")
            .tempdir_in(staging_parent(mounts).map_err(|e| e.to_string())?)
            .map_err(|e| format!("create forwarding directory: {e}"))?;
        let mut forwards = Self {
            tasks: JoinSet::new(),
            directory,
            routes: Vec::new(),
        };
        for (index, mapping) in ports.iter().enumerate() {
            let path = forwards.directory.path().join(index.to_string());
            let listener = UnixListener::bind(&path)
                .map_err(|e| format!("bind reverse-forward relay: {e}"))?;
            let vsock_port = 100_000 + u32::from(mapping.guest);
            forwards.routes.push((path, vsock_port));
            let host = mapping.host;
            forwards
                .tasks
                .spawn(async move { serve(listener, host).await });
        }
        Ok(forwards)
    }

    pub async fn start_guest(
        &mut self,
        sandbox: &Sandbox,
        ports: &[RemotePortMapping],
    ) -> std::result::Result<(), String> {
        for (mapping, (_, vsock_port)) in ports.iter().zip(&self.routes) {
            // Use exec, not a background shell: retain the stream and let VM
            // teardown kill the listener and all forked connection processes.
            let command = format!(
                "export LC_ALL=C; socat -hh 2>&1 | grep -qi vsock-connect || {{ echo 'socat with VSOCK support is required' >&2; exit 1; }}; exec socat -d -d TCP4-LISTEN:{},bind=127.0.0.1,reuseaddr,fork,max-children=256 VSOCK-CONNECT:2:{}",
                mapping.guest, vsock_port
            );
            let mut handle = sandbox
                .shell_stream_with(&command, |exec| exec.stdin_null())
                .await
                .map_err(|e| format!("start reverse forward: {e}"))?;
            let mut diagnostics = Vec::new();
            let ready = tokio::time::timeout(START_TIMEOUT, async {
                while let Some(event) = handle.recv().await {
                    match event {
                        ExecEvent::Stderr(bytes) => {
                            diagnostics.extend_from_slice(&bytes);
                            if String::from_utf8_lossy(&diagnostics).contains("listening on ") {
                                return Ok(());
                            }
                            if diagnostics.len() > 8192 {
                                return Err("excessive listener startup output".to_owned());
                            }
                        }
                        ExecEvent::Exited { code } => {
                            return Err(format!("listener exited with code {code}"));
                        }
                        ExecEvent::Failed(error) => {
                            return Err(format!("listener failed: {error:?}"));
                        }
                        _ => {}
                    }
                }
                Err("listener stream ended".to_owned())
            })
            .await
            .unwrap_or_else(|_| Err("listener startup timed out".into()));
            if let Err(error) = ready {
                return Err(format!(
                    "reverse forward {}:{}: {error}; the guest image must provide socat with VSOCK support. {}",
                    mapping.guest,
                    mapping.host,
                    String::from_utf8_lossy(&diagnostics).trim()
                ));
            }
            let guest_port = mapping.guest;
            self.tasks.spawn(async move {
                while let Some(event) = handle.recv().await {
                    if matches!(event, ExecEvent::Exited { .. } | ExecEvent::Failed(_)) {
                        eprintln!("warning: reverse-forward listener on guest port {guest_port} stopped: {event:?}");
                        break;
                    }
                }
            });
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        self.tasks.shutdown().await;
    }
}

async fn serve(listener: UnixListener, host_port: u16) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let Ok((mut guest, _)) = accepted else { break };
                connections.spawn(async move {
                    if let Ok(Ok(mut host)) = tokio::time::timeout(
                        START_TIMEOUT, TcpStream::connect((Ipv4Addr::LOCALHOST, host_port))
                    ).await {
                        let _ = tokio::io::copy_bidirectional(&mut guest, &mut host).await;
                    }
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UnixStream},
    };

    #[tokio::test]
    async fn relay_is_bidirectional_preserves_half_close_and_cleans_up() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let host = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let host_port = host.local_addr().unwrap().port();
            let mut forwards = ReverseForwards::prepare(
                &[RemotePortMapping {
                    guest: 5432,
                    host: host_port,
                }],
                &BindMounts::default(),
            )
            .unwrap();
            let path = forwards.routes[0].0.clone();
            let directory = forwards.directory.path().to_path_buf();
            for _ in 0..2 {
                let mut guest = UnixStream::connect(&path).await.unwrap();
                let (mut server, peer) = host.accept().await.unwrap();
                assert!(peer.ip().is_loopback());
                server.write_all(b"greeting").await.unwrap();
                let mut greeting = [0; 8];
                guest.read_exact(&mut greeting).await.unwrap();
                assert_eq!(&greeting, b"greeting");
                guest.write_all(b"request\0\xff").await.unwrap();
                guest.shutdown().await.unwrap();
                let mut request = Vec::new();
                server.read_to_end(&mut request).await.unwrap();
                assert_eq!(request, b"request\0\xff");
                server.write_all(b"response").await.unwrap();
                server.shutdown().await.unwrap();
                let mut response = Vec::new();
                guest.read_to_end(&mut response).await.unwrap();
                assert_eq!(response, b"response");
            }
            let mut active = UnixStream::connect(&path).await.unwrap();
            let (mut server, _) = host.accept().await.unwrap();
            forwards.shutdown().await;
            // Connection tasks belong to the listener task and are aborted too.
            let mut byte = [0];
            assert_eq!(active.read(&mut byte).await.unwrap(), 0);
            assert_eq!(server.read(&mut byte).await.unwrap(), 0);
            assert!(UnixStream::connect(&path).await.is_err());
            drop(forwards);
            assert!(!directory.exists());
        })
        .await
        .unwrap();
    }
}
