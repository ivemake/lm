use super::*;
use lm_state::config::{NetworkMode, SandboxImageSource};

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

#[test]
fn occupied_host_port_fails_with_mapping_context() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().port();
    let error = check_host_ports(&[PortMapping { host, guest: 3000 }]).unwrap_err();
    assert!(error.to_string().contains(&format!("{host}:3000")));
    drop(listener);
    check_host_ports(&[PortMapping { host, guest: 3000 }]).unwrap();
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_uses_configured_dns_without_relaxing_policy() {
    enum Query {
        Public,
        Private,
        Denied,
    }

    async fn serve_dns_fixture(
        resolver: &tokio::net::UdpSocket,
        observed: &mut Vec<Query>,
    ) -> std::io::Result<()> {
        let mut packet = [0; 512];
        loop {
            let (len, peer) = resolver.recv_from(&mut packet).await?;
            // Match the A/IN questions from the fixture, ignoring any EDNS data.
            let questions = [
                (
                    &b"\x06public\x07example\0\0\x01\0\x01"[..],
                    Query::Public,
                    [93, 184, 216, 34],
                ),
                (
                    &b"\x07private\x07example\0\0\x01\0\x01"[..],
                    Query::Private,
                    [10, 23, 45, 67],
                ),
                (
                    &b"\x06denied\x07example\0\0\x01\0\x01"[..],
                    Query::Denied,
                    [93, 184, 216, 34],
                ),
            ];
            let Some((question, query, addr)) = questions.into_iter().find(|(question, _, _)| {
                packet[..len]
                    .get(12..)
                    .is_some_and(|body| body.starts_with(question))
            }) else {
                continue;
            };
            observed.push(query);
            let mut answer = packet[..2].to_vec(); // Keep the transaction ID.
            answer.extend_from_slice(&[0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
            answer.extend_from_slice(question);
            // Pointer to the question name, A/IN, TTL 60, four address bytes.
            answer.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            answer.extend_from_slice(&addr);
            resolver.send_to(&answer, peer).await?;
        }
    }

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let resolver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: vec!["public.example:443".into(), "private.example:443".into()],
        dns_nameservers: vec![resolver.local_addr().unwrap()],
    };
    for mode in [NetworkMode::Allowlist, NetworkMode::Public] {
        config.network = mode;
        let sandbox = SandboxTurn::start(&config, temp.path(), temp.path(), false, &[])
            .await
            .unwrap();

        let mut observed = Vec::new();
        let script = format!("public_mode={}\n", mode == NetworkMode::Public)
            + r#"set -eu
lookup() { busybox nslookup -type=A "$1.example." 2>&1 || :; }
public=$(lookup public)
private=$(lookup private)
denied=$(lookup denied)
printf '%s\n%s\n%s\n' "$public" "$private" "$denied"
case "$public" in *93.184.216.34*) ;; *) exit 1 ;; esac
case "$private" in *10.23.45.67*) exit 1 ;; *NXDOMAIN*) ;; *) exit 1 ;; esac
if $public_mode; then
    case "$denied" in *93.184.216.34*) ;; *) exit 1 ;; esac
else
    case "$denied" in *NXDOMAIN*) ;; *) exit 1 ;; esac
fi
"#;
        let lookup = sandbox.run_shell(&script, Duration::from_secs(30), 4096, None);
        let result = tokio::select! {
            result = lookup => result.map_err(|error| format!("DNS lookup: {error:?}")),
            result = serve_dns_fixture(&resolver, &mut observed) => Err(format!("DNS fixture stopped: {result:?}")),
        };
        sandbox.shutdown().await.unwrap();
        let output = result.unwrap();
        assert_eq!(
            output.code,
            0,
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(observed.iter().any(|query| matches!(query, Query::Public)));
        assert!(observed.iter().any(|query| matches!(query, Query::Private)));
        assert_eq!(
            observed.iter().any(|query| matches!(query, Query::Denied)),
            mode == NetworkMode::Public
        );
    }
    for mode in [NetworkMode::None, NetworkMode::Allowlist] {
        config.network = mode;
        if mode == NetworkMode::Allowlist {
            config.network_allowlist.clear();
        }

        let sandbox = SandboxTurn::start(&config, temp.path(), temp.path(), false, &[])
            .await
            .unwrap();
        let result = sandbox
            .run_shell("ls /sys/class/net", Duration::from_secs(10), 1024, None)
            .await;
        sandbox.shutdown().await.unwrap();
        let output = result.unwrap();
        assert_eq!(output.code, 0);
        assert_eq!(
            output.stdout, b"lo\n",
            "unexpected network interface in {mode:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_publishes_tcp_with_no_egress_and_releases_port() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(temp.path().join("index.html"), "published-port-ok").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().port();
    drop(listener);
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: Vec::new(),
        dns_nameservers: Vec::new(),
    };
    let sandbox = SandboxTurn::start(
        &config,
        temp.path(),
        temp.path(),
        false,
        &[PortMapping { host, guest: 3000 }],
    )
    .await
    .unwrap();
    // Always stop the sandbox before asserting the exercise result.
    let result: std::result::Result<(), String> = async {
        let output = sandbox
            .run_shell(
                "busybox httpd -p 0.0.0.0:3000 -h /workspace",
                Duration::from_secs(10),
                1024,
                None,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        if output.code != 0 {
            return Err(format!(
                "httpd failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut last_error = String::new();
        for _ in 0..20 {
            match client.get(format!("http://127.0.0.1:{host}/")).send().await {
                Ok(response) => {
                    let body = response.text().await.map_err(|error| error.to_string())?;
                    if body == "published-port-ok" {
                        return Ok(());
                    }
                    last_error = format!("unexpected response: {body}");
                }
                Err(error) => last_error = error.to_string(),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(last_error)
    }
    .await;
    let shutdown = sandbox.shutdown().await;
    shutdown.unwrap();
    result.unwrap();
    let released = std::net::TcpListener::bind(("127.0.0.1", host));
    assert!(
        released.is_ok(),
        "forwarded port was not released: {released:?}"
    );
}

#[tokio::test]
#[ignore = "requires hardware virtualization and LM_FORWARD_TEST_IMAGE with socat and busybox"]
async fn real_microvm_forwards_both_directions() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(temp.path().join("index.html"), "guest-response").unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci(
            std::env::var("LM_FORWARD_TEST_IMAGE")
                .expect("set an OCI image containing socat and busybox"),
        ),
        memory_mib: 512,
        vcpus: 1,
        network: NetworkMode::None,
        network_allowlist: Vec::new(),
        dns_nameservers: Vec::new(),
    };
    // Keep the destination bound: reverse forwarding must not preflight
    // or attempt to bind this host service port.
    let service = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = RemotePortMapping {
        guest: 15432,
        host: service.local_addr().unwrap().port(),
    };
    let available = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let local = PortMapping {
        host: available.local_addr().unwrap().port(),
        guest: 3000,
    };
    drop(available);
    // Exercise reverse-only (IP NIC disabled) as well as both directions.
    for ports in [vec![], vec![local]] {
        let sandbox = SandboxTurn::start_configured(SandboxStart {
            config: &config,
            workspace_root: temp.path(),
            cwd: temp.path(),
            allow_writes: false,
            ports: &ports,
            remote_ports: &[remote],
            skills: None,
            mounts: &BindMounts::default(),
        })
        .await
        .unwrap();
        let exercise = async {
            let exchange = async {
                let (mut socket, _) = service.accept().await.unwrap();
                let mut request = [0; 7];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"request");
                socket.write_all(b"host-response").await.unwrap();
                socket.shutdown().await.unwrap();
            };
            let guest = sandbox.run_shell(
                "printf request | socat - TCP4:127.0.0.1:15432",
                Duration::from_secs(10),
                4096,
                None,
            );
            let (_, output) = tokio::join!(exchange, guest);
            let output = output.unwrap();
            assert_eq!(
                output.code,
                0,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, b"host-response");
            if !ports.is_empty() {
                let output = sandbox
                    .run_shell(
                        "busybox httpd -p 0.0.0.0:3000 -h /workspace",
                        Duration::from_secs(10),
                        4096,
                        None,
                    )
                    .await
                    .unwrap();
                assert_eq!(output.code, 0);
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap();
                let mut body = String::new();
                for _ in 0..20 {
                    if let Ok(response) = client
                        .get(format!("http://127.0.0.1:{}/", local.host))
                        .send()
                        .await
                    {
                        body = response.text().await.unwrap();
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                assert_eq!(body, "guest-response");
            }
            // A second listener on the occupied guest port must not report
            // readiness or connect to the service as a startup probe.
            if let Runtime::Microsandbox(vm) = &sandbox.inner.runtime {
                let mut duplicate = crate::sandbox_forward::ReverseForwards::prepare(
                    &[remote],
                    &BindMounts::default(),
                )
                .unwrap();
                let error = duplicate.start_guest(vm, &[remote]).await.unwrap_err();
                assert!(error.contains("15432"));
            }
        };
        // Spawn the exercise so panics still pass through VM cleanup.
        let result =
            std::panic::AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(30), exercise));
        let result = futures::FutureExt::catch_unwind(result).await;
        sandbox.shutdown().await.unwrap();
        result.unwrap().unwrap();
    }
    std::net::TcpListener::bind(("127.0.0.1", local.host)).unwrap();
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_default_workspace_rejects_mutation() {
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
            image: SandboxImageSource::Oci("alpine".into()),
            memory_mib: 512,
            vcpus: 1,
            network: Default::default(),
            network_allowlist: Vec::new(),
            dns_nameservers: Vec::new(),
        };
        let cwd = if context {
            temp.path().join("nested")
        } else {
            temp.path().to_path_buf()
        };

        let sandbox = SandboxTurn::start(&config, temp.path(), &cwd, false, &[])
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
                },
                lm_state::session::MAX_READ_IMAGE_BYTES,
            )
            .await
            .unwrap(),
            files::ReadOutput::Text("original".into())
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
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: Vec::new(),
        dns_nameservers: Vec::new(),
    };
    let invocation_dir = temp.path().join("nested");
    std::fs::create_dir(&invocation_dir).unwrap();
    let sandbox = SandboxTurn::start(&config, temp.path(), &invocation_dir, false, &[])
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
    files::write(
        &sandbox,
        WriteArgs {
            path: "tool-file.txt".into(),
            content: "original".into(),
        },
    )
    .await
    .unwrap();
    files::edit(
        &sandbox,
        EditArgs {
            path: "tool-file.txt".into(),
            old_text: "original".into(),
            new_text: "edited".into(),
        },
    )
    .await
    .unwrap();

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
            },
            lm_state::session::MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap(),
        files::ReadOutput::Text("edited".into())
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
        std::fs::read_to_string(invocation_dir.join("tool-file.txt")).unwrap(),
        "edited"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("result.txt")).unwrap(),
        "isolated"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".lm/secret")).unwrap(),
        "host state"
    );
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_skill_snapshot_is_executable_and_read_only_with_write_enabled() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    let paths = lm_state::config::ConfigPaths {
        global: global.path().join("config.toml"),
    };
    let dir = global.path().join("skills/demo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(global.path().join("not-mounted"), "private").unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo\n---\nUse the script",
    )
    .unwrap();
    std::fs::write(dir.join("reference"), "ok").unwrap();
    std::fs::write(dir.join("run"), "#!/bin/sh\ncat /skills/demo/reference").unwrap();
    std::fs::set_permissions(dir.join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let skills = lm_state::skills::prepare(&paths, workspace.path(), &lm_core::Cancellation::new())
        .await
        .unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: vec![],
        dns_nameservers: Vec::new(),
    };
    let sandbox = SandboxTurn::start_configured(SandboxStart {
        config: &config,
        workspace_root: workspace.path(),
        cwd: workspace.path(),
        allow_writes: true,
        ports: &[],
        remote_ports: &[],
        skills,
        mounts: &BindMounts::default(),
    })
    .await
    .unwrap();
    let output = sandbox.run_shell(
        r#"set -e
touch /workspace/allowed
test ! -e /skills/not-mounted
if touch /skills/demo/new; then exit 1; fi
cd /tmp
su -s /bin/sh -c 'test "$(id -u)" != 0 && cat /skills/demo/SKILL.md >/dev/null && /skills/demo/run' nobody"#,
        Duration::from_secs(10), 1024, None).await;
    sandbox.shutdown().await.unwrap();
    let output = output.unwrap();
    assert_eq!(
        output.code,
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"ok");
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_enforces_bind_modes_and_keeps_workspace_readonly() {
    use crate::tools::files::{self, ReadArgs, WriteArgs};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = root.path().join("project");
    let inputs = root.path().join("inputs");
    std::fs::create_dir_all(workspace.join("out")).unwrap();
    std::fs::create_dir_all(workspace.join(".lm")).unwrap();
    std::fs::create_dir_all(&inputs).unwrap();
    std::fs::write(workspace.join(".lm/state"), "private").unwrap();
    std::fs::write(inputs.join("note"), "original").unwrap();
    std::fs::write(inputs.join("neighbor"), "not shared through the file bind").unwrap();
    let specs = [
        "../inputs/note:/single/note",
        "../inputs:/fixture:ro",
        "out:/output:rw",
    ]
    .map(|s| s.parse().unwrap());
    let mounts = BindMounts::prepare(&specs, &workspace, &workspace, false).unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: vec![],
        dns_nameservers: Vec::new(),
    };
    let sandbox = SandboxTurn::start_configured(SandboxStart {
        config: &config,
        workspace_root: &workspace,
        cwd: &workspace,
        allow_writes: false,
        ports: &[],
        remote_ports: &[],
        skills: None,
        mounts: &mounts,
    })
    .await
    .unwrap();
    let exercise = async {
        let result = sandbox
            .run_shell(
                r#"set -eu
[ "$(cat /single/note)" = original ]
[ "$(cat /fixture/note)" = original ]
[ ! -e /single/neighbor ]
[ ! -e /workspace/.lm/state ]
if (printf bad > /single/note); then exit 1; fi
if (printf bad > /fixture/note); then exit 1; fi
printf report > /output/report
[ "$(cat /workspace/out/report)" = report ]
if (printf bad > /workspace/out/report); then exit 1; fi
"#,
                Duration::from_secs(10),
                4096,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            result.code,
            0,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        for path in ["/single/note", "/fixture/note", "/workspace/out/report"] {
            assert!(
                files::write(
                    &sandbox,
                    WriteArgs {
                        path: path.into(),
                        content: "bad".into()
                    }
                )
                .await
                .is_err(),
                "{path}"
            );
        }
        files::write(
            &sandbox,
            WriteArgs {
                path: "/output/tool-report".into(),
                content: "tool".into(),
            },
        )
        .await
        .unwrap();
        let read = files::read(
            &sandbox,
            ReadArgs {
                path: "/single/note".into(),
                offset: 1,
                limit: 1,
            },
            lm_state::session::MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(read, files::ReadOutput::Text("original".into()));
    };
    let result = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(exercise)).await;
    sandbox.shutdown().await.unwrap();
    result.unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.join("out/report")).unwrap(),
        "report"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("out/tool-report")).unwrap(),
        "tool"
    );
    assert_eq!(
        std::fs::read_to_string(inputs.join("note")).unwrap(),
        "original"
    );
}

#[tokio::test]
#[ignore = "requires hardware virtualization and Docker or Podman"]
async fn real_microvm_rejects_symlinked_bind_parents_before_mounting() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = root.path().join("project");
    let source = root.path().join("source");
    std::fs::create_dir_all(workspace.join("out")).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("file"), "contents").unwrap();
    let containerfile = root.path().join("Containerfile");
    std::fs::write(
        &containerfile,
        "FROM alpine\nRUN ln -s /workspace/out /mount-alias\n",
    )
    .unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Containerfile(containerfile),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: vec![],
        dns_nameservers: Vec::new(),
    };
    for spec in [
        "../source:/mount-alias:ro",
        "../source/file:/mount-alias/file:ro",
    ] {
        let mounts =
            BindMounts::prepare(&[spec.parse().unwrap()], &workspace, &workspace, false).unwrap();
        let result = SandboxTurn::start_configured(SandboxStart {
            config: &config,
            workspace_root: &workspace,
            cwd: &workspace,
            allow_writes: true,
            ports: &[],
            remote_ports: &[],
            skills: None,
            mounts: &mounts,
        })
        .await;
        let error = match result {
            Err(error) => error.to_string(),
            Ok(sandbox) => {
                sandbox.shutdown().await.unwrap();
                panic!("accepted symlink in {spec}");
            }
        };
        assert!(
            error.contains("/mount-alias") && error.contains("symlink"),
            "{error}"
        );
        assert!(!workspace.join("out/file").exists());
    }
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_bash_log_is_guest_scratch_in_a_read_only_workspace() {
    use lm_core::BASH_LOG_DIR;

    use crate::tools::bash::{BashArgs, run};

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    // Cross multiple exec flow-control windows, including with binary bytes
    // in the omitted prefix. The model still only receives the final lines.
    let input = [
        vec![b'x'; 2 * 1024 * 1024].as_slice(),
        b"\x80\x00\n",
        &b"row\n".repeat(2_000),
    ]
    .concat();
    std::fs::write(temp.path().join("input.txt"), &input).unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: Vec::new(),
        dns_nameservers: Vec::new(),
    };
    let sandbox = SandboxTurn::start(&config, temp.path(), temp.path(), false, &[])
        .await
        .unwrap();
    let result: std::result::Result<PathBuf, String> = async {
        let small = run(
            &sandbox,
            BashArgs {
                command: format!("test ! -e {BASH_LOG_DIR} && printf small"),
                timeout_seconds: 10,
            },
            None,
        )
        .await?;
        if !small.ends_with("small") || sandbox.stat(Path::new(BASH_LOG_DIR), false).await.is_ok() {
            return Err("unexpected result for small output".into());
        }
        let output = run(
            &sandbox,
            BashArgs {
                command: "cat input.txt".into(),
                timeout_seconds: 10,
            },
            None,
        )
        .await?;
        let prefix = format!(
            "status: 0\noutput:\n{}[Showing lines 2-2001 of 2001. Full output: ",
            "row\n".repeat(2_000)
        );
        let path = Path::new(
            output
                .strip_prefix(&prefix)
                .and_then(|text| text.strip_suffix(']'))
                .ok_or_else(|| format!("unexpected notice: {:?}", output.lines().last()))?,
        );
        if !path.starts_with(BASH_LOG_DIR) {
            return Err(format!("unexpected guest log location: {}", path.display()));
        }
        if sandbox.read_bytes_limited(path, input.len()).await? != input {
            return Err("saved log differs from the original output".into());
        }
        let output = sandbox
            .run_shell(
                &format!(
                    "! grep -q ' {BASH_LOG_DIR} ' /proc/self/mountinfo && printf changed > {}",
                    path.display()
                ),
                Duration::from_secs(10),
                100,
                None,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        if output.code != 0 || sandbox.read_bytes_limited(path, 7).await? != b"changed" {
            return Err("guest cannot mutate a published scratch log".into());
        }
        let timed_out = run(
            &sandbox,
            BashArgs {
                command: "cat input.txt; sleep 30".into(),
                timeout_seconds: 2,
            },
            None,
        )
        .await;
        if !timed_out.is_err_and(|text| {
            text.starts_with(&format!(
                "status: timed out after 2s\noutput:\n{}[Showing lines 2-2001 of 2001.",
                "row\n".repeat(2_000)
            )) && !text.contains("Full output:")
        }) {
            return Err("expected the bounded output tail after timeout".into());
        }
        let check = run(
            &sandbox,
            BashArgs {
                command: format!("ls -A {BASH_LOG_DIR}"),
                timeout_seconds: 10,
            },
            None,
        )
        .await?;
        if check
            != format!(
                "status: 0\noutput:\n{}\n",
                path.file_name().unwrap().display()
            )
        {
            return Err("timed-out command left a partial log".into());
        }
        Ok(path.to_owned())
    }
    .await;
    sandbox.shutdown().await.unwrap();
    let path = result.unwrap();

    let fresh = SandboxTurn::start(&config, temp.path(), temp.path(), false, &[])
        .await
        .unwrap();
    let result = fresh
        .run_shell(
            &format!("test ! -e {}", path.display()),
            Duration::from_secs(10),
            100,
            None,
        )
        .await;
    fresh.shutdown().await.unwrap();
    assert_eq!(
        result.unwrap().code,
        0,
        "fresh VM has a previous prompt's log"
    );
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_bash_log_saves_on_ram_backed_tmpfs() {
    // Use the SDK directly: lm's extra-bind setup selects a managed root disk.
    let backend = microsandbox::configured_context();
    let sandbox = Sandbox::ctx(backend.as_ref())
        .builder(format!("lm-test-{}", Uuid::new_v4().simple()))
        .image_with(|root| root.oci("alpine").root_disk_with(|disk| disk.tmpfs()))
        .memory(512)
        .cpus(1)
        .security(microsandbox::sandbox::SecurityProfile::Restricted)
        .disable_network()
        .ephemeral(true)
        .create()
        .await
        .unwrap();
    let result: std::result::Result<(), String> = async {
        let mount = sandbox
            .exec(
                "awk",
                [
                    r#"$5 == "/tmp" && / - tmpfs / { found = 1 } END { exit !found }"#,
                    "/proc/self/mountinfo",
                ],
            )
            .await
            .map_err(|error| error.to_string())?;
        if !mount.status().success {
            return Err("expected a separate tmpfs mount at /tmp".into());
        }

        let input = b"row\x00\x80\xff\n".repeat(2_001);
        let mut spool = bash_log_guest::GuestSpool::new(&sandbox);
        spool.write(&input).await?;
        let path = guest_path(&spool.publish().await?)?;
        let output = sandbox
            .exec("cat", [path])
            .await
            .map_err(|error| error.to_string())?;
        if !output.status().success || output.stdout_bytes().as_ref() != input.as_slice() {
            return Err("saved tmpfs log differs from the original output".into());
        }
        Ok(())
    }
    .await;
    sandbox.stop_with_timeout(CLEANUP_TIMEOUT).await.unwrap();
    result.unwrap();
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_bash_log_refuses_redirect_into_writable_bind() {
    use lm_core::BASH_LOG_DIR;

    use crate::tools::bash::{BashArgs, run};

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = temp.path().join("project");
    let shared = temp.path().join("shared");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&shared).unwrap();
    std::fs::write(workspace.join("input.txt"), "row\n".repeat(2_001)).unwrap();
    let mounts = BindMounts::prepare(
        &["../shared:/shared:rw".parse().unwrap()],
        &workspace,
        &workspace,
        false,
    )
    .unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: Vec::new(),
        dns_nameservers: Vec::new(),
    };
    let sandbox = SandboxTurn::start_configured(SandboxStart {
        config: &config,
        workspace_root: &workspace,
        cwd: &workspace,
        allow_writes: false,
        ports: &[],
        remote_ports: &[],
        skills: None,
        mounts: &mounts,
    })
    .await
    .unwrap();
    let result = run(
        &sandbox,
        BashArgs {
            command: format!("ln -s /shared {BASH_LOG_DIR} && cat input.txt"),
            timeout_seconds: 10,
        },
        None,
    )
    .await;
    sandbox.shutdown().await.unwrap();
    assert!(result.unwrap().contains("Could not save the full output"));
    assert!(std::fs::read_dir(shared).unwrap().next().is_none());
}
