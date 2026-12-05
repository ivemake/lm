use super::*;
use lm_state::config::SandboxImageSource;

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
        network_allowlist: Vec::new(),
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
        network_allowlist: Vec::new(),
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
            network_allowlist: Vec::new(),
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
        network_allowlist: Vec::new(),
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
        network_allowlist: vec![],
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
        network_allowlist: vec![],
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
        network_allowlist: vec![],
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
