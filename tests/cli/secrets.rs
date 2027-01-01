use std::{fs, process::Command};

use super::lm;

#[test]
fn workspace_cannot_expose_backend_storage_without_grants() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("msb");
    let nested = storage.join("project");
    std::fs::create_dir_all(&nested).unwrap();
    for workspace in [dir.path(), nested.as_path()] {
        let output = lm(workspace, dir.path())
            .env("MSB_HOME", &storage)
            .args(["exec", "--", "true"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("workspace overlaps private Microsandbox storage"),
            "{output:?}"
        );
    }
}

#[test]
fn secret_listing_and_grant_validation_do_not_require_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".config/lm")).unwrap();
    std::fs::write(
        root.join(".config/lm/config.toml"),
        r#"
[secrets.internal_api]
env = "TOKEN"
allow = ["internal.test"]
[secrets.TOKEN]
allow = ["host.test","second.test"]
"#,
    )
    .unwrap();
    let list = lm(root, root)
        .env_remove("TOKEN")
        .args(["secret", "list"])
        .output()
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    assert_eq!(
        String::from_utf8(list.stdout).unwrap(),
        "NAME          ENV    ALLOWED HOSTS\nTOKEN         TOKEN  host.test, second.test\ninternal_api  TOKEN  internal.test\n"
    );
    for (name, error) in [
        ("internal_api", "both use environment variable TOKEN"),
        ("TOKEN", "duplicate secret"),
        ("UNKNOWN", "unknown secret"),
    ] {
        for exec in [false, true] {
            let mut command = lm(root, root);
            if exec {
                command.arg("exec");
            }
            command.args(["--network", "public", "--secret", "TOKEN", "--secret", name]);
            if exec {
                command.args(["--", "true"]);
            } else {
                command.arg("hello");
            }
            let output = command.output().unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(error),
                "{output:?}"
            );
        }
    }
    let output = lm(root, root)
        .args([
            "exec",
            "--network",
            "none",
            "-L1234",
            "--secret",
            "TOKEN",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("outbound networking"),
        "{output:?}"
    );
}

#[test]
#[ignore = "requires KVM or HVF and the HTTPS fixture in tests/secret_endpoint.py"]
fn https_fixture_exec_secret_headers_and_rotation() {
    let host = std::env::var("LM_SECRET_TEST_HOST").expect("set LM_SECRET_TEST_HOST");
    let other = std::env::var("LM_SECRET_TEST_OTHER_HOST").expect("set LM_SECRET_TEST_OTHER_HOST");
    assert!(
        !host.eq_ignore_ascii_case(&other),
        "use two distinct DNS names"
    );
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let root = workspace.path();
    let config = tempfile::tempdir().unwrap();
    fs::create_dir(config.path().join("lm")).unwrap();
    fs::create_dir(root.join(".lm")).unwrap();
    fs::write(
        config.path().join("lm/config.toml"),
        format!(
            r#"
[secrets.api]
env="TEST_TOKEN"
allow=["{host}"]
[secrets.TEST_TOKEN_USER]
allow=["{host}"]
[secrets.TEST_PASSWORD]
allow=["{host}"]
[secrets.TEST_KEY]
allow=["{host}","{other}"]
headers=["X-Key"]
"#
        ),
    )
    .unwrap();
    for version in ["one", "two"] {
        let mut allow = vec![format!("{host}:443")];
        if version == "one" {
            allow.push(format!("{other}:443"));
        }
        fs::write(
            root.join(".lm/config.toml"),
            format!("[sandbox]\nimage='curlimages/curl:latest'\nnetwork_allowlist={allow:?}\n"),
        )
        .unwrap();
        let token = format!("fixture-token-{version}");
        let output = Command::new(assert_cmd::cargo::cargo_bin!("lm"))
            .current_dir(root)
            .env("XDG_CONFIG_HOME", config.path())
            .env("TEST_TOKEN", &token)
            .env("TEST_TOKEN_USER", "fixture-user")
            .env("TEST_PASSWORD", "fixture-pass")
            .env("TEST_KEY", "fixture-key")
            .env("UNGRANTED_TOKEN", "ungranted")
            .env_remove("LM_SHELL_ID")
            .args([
                "exec",
                "--secret",
                "api",
                "--secret",
                "TEST_KEY",
                "--secret",
                "TEST_TOKEN_USER",
                "--secret",
                "TEST_PASSWORD",
                "--",
                "sh",
                "-ec",
                r#"
test "$TEST_TOKEN" = '$LM_TEST_TOKEN$'
test "$TEST_TOKEN_USER" = '$LM_TEST_TOKEN_USER$'
test "$TEST_PASSWORD" = '$LM_TEST_PASSWORD$'
test "$TEST_KEY" = '$LM_TEST_KEY$'
test -z "${UNGRANTED_TOKEN-}"
request() { curl --http1.1 --max-time 12 -fsS -o /dev/null "$@"; }
request -H "Authorization: Bearer $TEST_TOKEN" "https://$1/$3"
request -u "$TEST_TOKEN_USER:$TEST_PASSWORD" "https://$1/basic"
check_key() { request -H "X-Key: $TEST_KEY" -H "X-Unrelated: $TEST_KEY" "https://$1/custom"; }
check_key "$1"
if test "$3" = one; then
    check_key "$2"
    request "https://$2/probe"
    if request -H "Authorization: Bearer $TEST_TOKEN" "https://$2/probe"; then exit 11; fi
else
    if request -H "X-Key: $TEST_KEY" "https://$2/probe"; then exit 12; fi
fi
"#,
                "sh",
                &host,
                &other,
                version,
            ])
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&output.stderr).contains(&token));
        assert!(
            output.status.success(),
            "fixture checks failed: {}",
            output.status
        );
    }
}
