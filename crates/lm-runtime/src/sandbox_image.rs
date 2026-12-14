use std::{
    ffi::OsString,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
};

use lm_state::config::SandboxImageSource;
use microsandbox::{Image, LocalContext, MicrosandboxError};
use tokio::io::AsyncWriteExt;

const OUTPUT_LIMIT: u64 = 64 * 1024;
// Microsandbox 0.8 records archive provenance in its image cache. References
// imported by older versions remain visible in the catalog but are not valid
// offline cache hits, so keep the importer/cache format in the key.
const CONTAINERFILE_CACHE_VERSION: u8 = 2;

pub(crate) struct ResolvedImage {
    pub reference: String,
    pub cached_only: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EngineKind {
    Docker,
    Podman,
}

#[derive(Debug)]
struct Engine {
    kind: EngineKind,
    executable: PathBuf,
}

pub async fn resolve(
    local: &LocalContext,
    source: &SandboxImageSource,
) -> Result<ResolvedImage, String> {
    match source {
        SandboxImageSource::Oci(reference) => Ok(ResolvedImage {
            reference: reference.clone(),
            cached_only: false,
        }),
        SandboxImageSource::Containerfile(path) => {
            build(local, path).await.map(|reference| ResolvedImage {
                reference,
                cached_only: true,
            })
        }
    }
}

fn containerfile_reference(contents: &[u8]) -> String {
    format!(
        "localhost/lm-containerfile:cache-v{CONTAINERFILE_CACHE_VERSION}-blake3-{}",
        blake3::hash(contents)
    )
}

async fn build(local: &LocalContext, path: &Path) -> Result<String, String> {
    let contents = tokio::fs::read(path)
        .await
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let reference = containerfile_reference(&contents);

    match Image::get_local(local, &reference).await {
        Ok(_) => return Ok(reference),
        Err(MicrosandboxError::ImageNotFound(_)) => {}
        Err(error) => return Err(format!("inspect cached Containerfile image: {error}")),
    }

    let engine = find_engine().ok_or_else(|| {
        "build Containerfile: neither `docker` nor `podman` was found in PATH".to_owned()
    })?;
    let temporary = tempfile::tempdir()
        .map_err(|error| format!("create empty Containerfile build context: {error}"))?;

    let build_args = build_args(engine.kind, &reference);
    run(
        &engine,
        "build Containerfile",
        &build_args,
        Some(&contents),
        temporary.path(),
    )
    .await?;

    let archive = temporary.path().join("image.tar");
    let save_args = save_args(engine.kind, &reference, &archive);
    run(
        &engine,
        "export Containerfile image",
        &save_args,
        None,
        temporary.path(),
    )
    .await?;

    Image::load_local(local, &archive, vec![reference.clone()])
        .await
        .map_err(|error| format!("load Containerfile image into microsandbox: {error}"))?;
    Image::get_local(local, &reference)
        .await
        .map_err(|error| format!("verify loaded Containerfile image: {error}"))?;
    Ok(reference)
}

fn find_engine() -> Option<Engine> {
    [
        (EngineKind::Docker, "docker"),
        (EngineKind::Podman, "podman"),
    ]
    .into_iter()
    .find_map(|(kind, name)| find_in_path(name).map(|executable| Engine { kind, executable }))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn build_args(kind: EngineKind, reference: &str) -> Vec<OsString> {
    match kind {
        EngineKind::Docker => ["build", "--tag", reference, "-"]
            .into_iter()
            .map(OsString::from)
            .collect(),
        EngineKind::Podman => ["build", "--tag", reference, "-f", "-", "."]
            .into_iter()
            .map(OsString::from)
            .collect(),
    }
}

fn save_args(kind: EngineKind, reference: &str, archive: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = match kind {
        EngineKind::Docker => ["image", "save", "--output"]
            .into_iter()
            .map(OsString::from)
            .collect(),
        EngineKind::Podman => ["save", "--format", "docker-archive", "--output"]
            .into_iter()
            .map(OsString::from)
            .collect(),
    };
    args.push(archive.as_os_str().to_owned());
    args.push(reference.into());
    args
}

async fn run(
    engine: &Engine,
    operation: &str,
    args: &[OsString],
    input: Option<&[u8]>,
    cwd: &Path,
) -> Result<(), String> {
    let mut stdout =
        tempfile::tempfile().map_err(|error| format!("capture {operation} output: {error}"))?;
    let mut stderr = tempfile::tempfile()
        .map_err(|error| format!("capture {operation} diagnostics: {error}"))?;
    let mut command = tokio::process::Command::new(&engine.executable);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::from(stdout.try_clone().map_err(|error| {
            format!("capture {operation} output: {error}")
        })?))
        .stderr(Stdio::from(stderr.try_clone().map_err(|error| {
            format!("capture {operation} diagnostics: {error}")
        })?))
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{operation} with {}: {error}", engine.executable.display()))?;

    let write_error = if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("piped stdin was requested");
        let result = stdin.write_all(input).await;
        drop(stdin);
        result.err()
    } else {
        None
    };
    let status = child
        .wait()
        .await
        .map_err(|error| format!("wait for {operation}: {error}"))?;
    if status.success() && write_error.is_none() {
        return Ok(());
    }

    let stdout = read_bounded(&mut stdout);
    let stderr = read_bounded(&mut stderr);
    let detail = if !stderr.trim().is_empty() {
        stderr
    } else if !stdout.trim().is_empty() {
        stdout
    } else if let Some(error) = write_error {
        format!("write Containerfile to stdin: {error}")
    } else {
        "no diagnostics produced".into()
    };
    Err(format!(
        "{operation} with {} failed ({status}): {detail}",
        engine.executable.display()
    ))
}

fn read_bounded(file: &mut std::fs::File) -> String {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    let _ = file.take(OUTPUT_LIMIT).read_to_end(&mut bytes);
    let mut output = String::from_utf8_lossy_owned(bytes);
    if file
        .metadata()
        .is_ok_and(|metadata| metadata.len() > OUTPUT_LIMIT)
    {
        output.push_str("\n[output truncated]");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: Vec<OsString>) -> Vec<String> {
        values
            .into_iter()
            .map(|value| value.into_string().unwrap())
            .collect()
    }

    #[test]
    fn build_commands_use_stdin_and_no_host_context() {
        assert_eq!(
            strings(build_args(EngineKind::Docker, "image:tag")),
            ["build", "--tag", "image:tag", "-"]
        );
        assert_eq!(
            strings(build_args(EngineKind::Podman, "image:tag")),
            ["build", "--tag", "image:tag", "-f", "-", "."]
        );
    }

    #[test]
    fn containerfile_reference_is_versioned_and_content_addressed() {
        let alpine = containerfile_reference(b"FROM alpine\n");
        assert_eq!(alpine, containerfile_reference(b"FROM alpine\n"));
        assert_ne!(alpine, containerfile_reference(b"FROM busybox\n"));
        assert!(alpine.starts_with("localhost/lm-containerfile:cache-v2-blake3-"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_supplies_exact_stdin_from_an_empty_working_directory() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = temp.path().join("context");
        std::fs::create_dir(&context).unwrap();
        let stdin_log = temp.path().join("stdin");
        let cwd_log = temp.path().join("cwd");
        let args_log = temp.path().join("args");
        let executable = temp.path().join("engine");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\npwd -P > '{}'\nprintf '%s\\n' \"$@\" > '{}'\ncat > '{}'\n",
                cwd_log.display(),
                args_log.display(),
                stdin_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let engine = Engine {
            kind: EngineKind::Docker,
            executable,
        };
        let input = b"FROM alpine\n# exact bytes: \xff\n";

        run(
            &engine,
            "test build",
            &build_args(engine.kind, "image:tag"),
            Some(input),
            &context,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(stdin_log).unwrap(), input);
        // Compare physical paths because /tmp may be a symlink.
        assert_eq!(
            Path::new(std::fs::read_to_string(cwd_log).unwrap().trim_end()),
            context.canonicalize().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(args_log).unwrap(),
            "build\n--tag\nimage:tag\n-\n"
        );
        assert_eq!(std::fs::read_dir(context).unwrap().count(), 0);
    }

    #[test]
    fn save_commands_select_compatible_archive_formats() {
        let archive = Path::new("/tmp/image.tar");
        assert_eq!(
            strings(save_args(EngineKind::Docker, "image:tag", archive)),
            ["image", "save", "--output", "/tmp/image.tar", "image:tag"]
        );
        assert_eq!(
            strings(save_args(EngineKind::Podman, "image:tag", archive)),
            [
                "save",
                "--format",
                "docker-archive",
                "--output",
                "/tmp/image.tar",
                "image:tag"
            ]
        );
    }
}
