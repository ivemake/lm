use std::path::Path;

use rig::schemars::JsonSchema;
use serde::Deserialize;

use lm_core::EditSnapshot;
use lm_state::session::{AttachmentFormat, MAX_READ_IMAGE_BYTES};
use rig::message::ImageMediaType;

use crate::sandbox::SandboxTurn;

const MAX_READ_LINES: usize = 2_000;
const MAX_READ_BYTES: usize = 50 * 1024;
const MAX_EDIT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(crate) enum ReadOutput {
    Text(String),
    Image {
        bytes: Vec<u8>,
        media_type: ImageMediaType,
        path: String,
    },
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rig::schemars", deny_unknown_fields)]
pub struct ReadArgs {
    /// Relative or absolute file path
    pub path: String,
    #[serde(default = "default_offset")]
    #[schemars(range(min = 1))]
    pub offset: usize,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = MAX_READ_LINES))]
    pub limit: usize,
}

fn default_offset() -> usize {
    1
}

fn default_limit() -> usize {
    MAX_READ_LINES
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rig::schemars", deny_unknown_fields)]
pub struct WriteArgs {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rig::schemars", deny_unknown_fields)]
pub struct EditArgs {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

pub(crate) async fn read(
    sandbox: &SandboxTurn,
    args: ReadArgs,
    remaining_image_bytes: usize,
) -> std::result::Result<ReadOutput, String> {
    if args.offset == 0 {
        return Err("offset must be at least 1".into());
    }
    if args.limit == 0 {
        return Err("limit must be at least 1".into());
    }

    let path = sandbox.resolve(&args.path)?;
    let metadata = sandbox
        .stat(&path, true)
        .await
        .map_err(|error| format!("inspect {}: {error}", path.display()))?;
    if !metadata.is_file {
        return Err(format!("{} is not a regular file", path.display()));
    }

    if let Some(format) = path
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(AttachmentFormat::from_extension)
    {
        let image_type = format
            .image_type()
            .ok_or("PDF files are not supported by read; use --attach for host files")?;
        if args.offset != default_offset() || args.limit != default_limit() {
            return Err("offset and limit apply only to text files".into());
        }
        if metadata.size > MAX_READ_IMAGE_BYTES as u64 {
            return Err(format!(
                "{} is too large to read as an image (maximum 10 MiB)",
                path.display()
            ));
        }
        if metadata.size > remaining_image_bytes as u64 {
            return Err(super::IMAGE_BUDGET_ERROR.into());
        }
        let bytes = sandbox
            .read_bytes_limited(&path, MAX_READ_IMAGE_BYTES.min(remaining_image_bytes))
            .await
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        if ImageMediaType::sniff(&bytes).as_ref() != Some(&image_type) {
            return Err(format!(
                "{} does not have a {} signature",
                path.display(),
                format.mime()
            ));
        }
        return Ok(ReadOutput::Image {
            bytes,
            media_type: image_type,
            path: args.path,
        });
    }

    let mut collector = ReadCollector::new(args.offset, args.limit.min(MAX_READ_LINES));
    sandbox
        .read_chunks(&path, |chunk| collector.consume(chunk))
        .await
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    collector.finish(&path).map(ReadOutput::Text)
}

struct ReadCollector {
    offset: usize,
    requested: usize,
    line_number: usize,
    skipped_partial_line: bool,
    taken: usize,
    bytes: Vec<u8>,
    byte_truncated: bool,
    more_lines: bool,
}

impl ReadCollector {
    fn new(offset: usize, requested: usize) -> Self {
        Self {
            offset,
            requested,
            line_number: 1,
            skipped_partial_line: false,
            taken: 0,
            bytes: Vec::with_capacity(MAX_READ_BYTES.min(8 * 1024)),
            byte_truncated: false,
            more_lines: false,
        }
    }

    fn consume(&mut self, chunk: &[u8]) -> bool {
        for &byte in chunk {
            if self.line_number < self.offset {
                self.skipped_partial_line = true;
                if byte == b'\n' {
                    self.line_number += 1;
                    self.skipped_partial_line = false;
                }
                continue;
            }
            if self.taken == self.requested {
                self.more_lines = true;
                return false;
            }
            if self.bytes.len() == MAX_READ_BYTES {
                self.byte_truncated = true;
                return false;
            }
            self.bytes.push(byte);
            if byte == b'\n' {
                self.taken += 1;
                self.line_number += 1;
            }
        }
        true
    }

    fn finish(mut self, path: &Path) -> std::result::Result<String, String> {
        if self.line_number < self.offset {
            if self.skipped_partial_line {
                self.line_number += 1;
            }
            if self.line_number < self.offset {
                return Ok(format!(
                    "[offset {} is past end of file ({} lines)]",
                    self.offset,
                    self.line_number - 1
                ));
            }
        }

        let text = match String::from_utf8(self.bytes) {
            Ok(text) => text,
            Err(error) if self.byte_truncated && error.utf8_error().error_len().is_none() => {
                let valid = error.utf8_error().valid_up_to();
                String::from_utf8(error.into_bytes()[..valid].to_vec())
                    .expect("valid UTF-8 prefix reported by the standard library")
            }
            Err(_) => return Err(format!("{} is not valid UTF-8 text", path.display())),
        };
        let mut output = text;
        if self.byte_truncated {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&format!(
                "[truncated within line {}; remaining bytes of that line were not returned]",
                self.offset + self.taken
            ));
        } else if self.more_lines {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&format!(
                "[truncated; continue with offset {}]",
                self.offset + self.taken
            ));
        }
        Ok(output)
    }
}

pub async fn write(sandbox: &SandboxTurn, args: WriteArgs) -> std::result::Result<String, String> {
    let path = sandbox.resolve(&args.path)?;
    atomic_write(sandbox, &path, None, args.content.as_bytes()).await?;
    Ok(format!(
        "wrote {} bytes to {}",
        args.content.len(),
        args.path
    ))
}

#[cfg(test)]
pub async fn edit(sandbox: &SandboxTurn, args: EditArgs) -> std::result::Result<String, String> {
    edit_with_snapshot(sandbox, args)
        .await
        .map(|(result, _)| result)
}

pub async fn edit_with_snapshot(
    sandbox: &SandboxTurn,
    args: EditArgs,
) -> std::result::Result<(String, EditSnapshot), String> {
    if args.old_text.is_empty() {
        return Err("old_text cannot be empty".into());
    }
    let path = sandbox.resolve(&args.path)?;
    let destination = sandbox.resolve_write_destination(&path).await?;
    let metadata = sandbox
        .stat(&destination, false)
        .await
        .map_err(|error| format!("inspect {}: {error}", path.display()))?;
    if !metadata.is_file {
        return Err(format!("{} is not a regular text file", path.display()));
    }
    if metadata.size > MAX_EDIT_BYTES {
        return Err(format!(
            "{} is too large to edit (maximum {} MiB)",
            path.display(),
            MAX_EDIT_BYTES / (1024 * 1024)
        ));
    }
    let bytes = sandbox
        .read_bytes_limited(&destination, MAX_EDIT_BYTES as usize)
        .await
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{} is not valid UTF-8 text", path.display()))?;
    let matches: Vec<_> = text
        .match_indices(&args.old_text)
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [] => Err("old_text was not found".into()),
        [index] => {
            let snapshot = EditSnapshot::from_edit(&text, &args.old_text, &args.new_text)
                .expect("old_text was verified to have exactly one match");
            let mut updated =
                String::with_capacity(text.len() - args.old_text.len() + args.new_text.len());
            updated.push_str(&text[..*index]);
            updated.push_str(&args.new_text);
            updated.push_str(&text[*index + args.old_text.len()..]);
            atomic_write(sandbox, &path, Some(&destination), updated.as_bytes()).await?;
            Ok((format!("updated {}", args.path), snapshot))
        }
        _ => Err(format!(
            "old_text matched {} locations; it must match exactly once",
            matches.len()
        )),
    }
}

async fn atomic_write(
    sandbox: &SandboxTurn,
    requested_path: &Path,
    expected_destination: Option<&Path>,
    contents: &[u8],
) -> std::result::Result<(), String> {
    let destination = sandbox.resolve_write_destination(requested_path).await?;
    if expected_destination.is_some_and(|expected| expected != destination) {
        return Err(format!(
            "destination {} changed while it was being edited",
            requested_path.display()
        ));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| format!("invalid path {}", destination.display()))?;
    let temporary = parent.join(format!(".lm-write-{}.tmp", uuid::Uuid::new_v4()));
    let existing_mode = sandbox
        .stat(&destination, false)
        .await
        .ok()
        .filter(|metadata| metadata.is_file)
        .map(|metadata| metadata.mode & 0o7777);

    let result = async {
        sandbox
            .write_bytes(&temporary, contents)
            .await
            .map_err(|error| format!("create {}: {error}", temporary.display()))?;
        if let Some(mode) = existing_mode {
            sandbox
                .set_mode(&temporary, mode)
                .await
                .map_err(|error| format!("set permissions on {}: {error}", temporary.display()))?;
        }
        sandbox
            .sync_filesystem()
            .await
            .map_err(|error| format!("flush {}: {error}", temporary.display()))?;
        let revalidated = sandbox.resolve_write_destination(requested_path).await?;
        if revalidated != destination {
            return Err(format!(
                "destination {} changed while it was being written",
                requested_path.display()
            ));
        }
        sandbox
            .rename(&temporary, &destination)
            .await
            .map_err(|error| format!("replace {}: {error}", destination.display()))?;
        let _ = sandbox.sync_filesystem().await;
        Ok(())
    }
    .await;
    if result.is_err() {
        sandbox.remove_file(&temporary).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edit_requires_one_match() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "one two one").unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let result = edit(
            &sandbox,
            EditArgs {
                path: "file".into(),
                old_text: "one".into(),
                new_text: "1".into(),
            },
        )
        .await;
        assert!(result.unwrap_err().contains("2 locations"));
    }

    #[tokio::test]
    async fn edit_returns_preview_from_the_mutated_source() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "before\nold\nafter\n").unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let (_, snapshot) = edit_with_snapshot(
            &sandbox,
            EditArgs {
                path: "file".into(),
                old_text: "old".into(),
                new_text: "new".into(),
            },
        )
        .await
        .unwrap();

        assert_eq!(snapshot.start_line, 2);
        assert_eq!(snapshot.before, vec![(1, "before".into())]);
        assert_eq!(snapshot.after, vec![(3, "after".into())]);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("file")).unwrap(),
            "before\nnew\nafter\n"
        );
    }

    #[tokio::test]
    async fn oversized_line_is_bounded_without_false_continuation() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), vec![b'x'; MAX_READ_BYTES * 2]).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let result = read(
            &sandbox,
            ReadArgs {
                path: "file".into(),
                offset: 1,
                limit: 1,
            },
            MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap();
        let ReadOutput::Text(result) = result else {
            panic!("expected text")
        };
        assert!(result.len() < MAX_READ_BYTES + 100);
        assert!(result.contains("truncated within line 1"));
        assert!(!result.contains("continue with offset"));
    }

    #[tokio::test]
    async fn image_reads_are_bounded_and_do_not_accept_line_ranges() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("image.WeBp"), b"RIFF\x04\0\0\0WEBP").unwrap();
        let oversized = std::fs::File::create(temp.path().join("large.png")).unwrap();
        oversized.set_len(MAX_READ_IMAGE_BYTES as u64 + 1).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);

        let output = read(
            &sandbox,
            ReadArgs {
                path: "image.WeBp".into(),
                offset: 1,
                limit: MAX_READ_LINES,
            },
            MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap();
        assert!(matches!(
            output,
            ReadOutput::Image {
                bytes,
                media_type: ImageMediaType::WEBP,
                ..
            } if bytes == b"RIFF\x04\0\0\0WEBP"
        ));

        let ranged = read(
            &sandbox,
            ReadArgs {
                path: "image.WeBp".into(),
                offset: 2,
                limit: 1,
            },
            MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap_err();
        assert!(ranged.contains("only to text"));
        let too_large = read(
            &sandbox,
            ReadArgs {
                path: "large.png".into(),
                offset: 1,
                limit: MAX_READ_LINES,
            },
            MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap_err();
        assert!(too_large.contains("maximum 10 MiB"));
    }

    #[tokio::test]
    async fn image_reads_check_the_remaining_budget_and_file_signature() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let sandbox = SandboxTurn::for_test(temp.path());
        let path = temp.path().join("image.png");
        let args = ReadArgs {
            path: "image.png".into(),
            offset: 1,
            limit: MAX_READ_LINES,
        };
        for bytes in [
            b"version https://git-lfs.github.com/spec/v1".as_slice(),
            b"GIF89a",
        ] {
            std::fs::write(&path, bytes).unwrap();
            // The size check wins before even attempting to inspect the signature.
            assert_eq!(
                read(&sandbox, args.clone(), bytes.len() - 1)
                    .await
                    .unwrap_err(),
                super::super::IMAGE_BUDGET_ERROR
            );
            assert!(
                read(&sandbox, args.clone(), bytes.len())
                    .await
                    .unwrap_err()
                    .contains("image/png signature")
            );
        }
    }

    #[tokio::test]
    async fn read_supports_line_offsets() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "a\nb\nc\n").unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let result = read(
            &sandbox,
            ReadArgs {
                path: "file".into(),
                offset: 2,
                limit: 1,
            },
            MAX_READ_IMAGE_BYTES,
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            ReadOutput::Text(text) if text == "b\n[truncated; continue with offset 3]"
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_follows_symlink_to_workspace_destination() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("target"), "original").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            temp.path().join("target"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("target", temp.path().join("link")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        write(
            &sandbox,
            WriteArgs {
                path: "link".into(),
                content: "replacement".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("target")).unwrap(),
            "replacement"
        );
        assert_eq!(
            std::fs::metadata(temp.path().join("target"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(
            std::fs::symlink_metadata(temp.path().join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_follows_symlink_to_workspace_destination() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("target"), "original").unwrap();
        std::os::unix::fs::symlink("target", temp.path().join("link")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        edit(
            &sandbox,
            EditArgs {
                path: "link".into(),
                old_text: "original".into(),
                new_text: "changed".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("target")).unwrap(),
            "changed"
        );
        assert!(
            std::fs::symlink_metadata(temp.path().join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follows_symlink_to_guest_destination_outside_workspace() {
        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        let target = outside.path().join("target");
        std::fs::write(&target, "outside").unwrap();
        std::os::unix::fs::symlink(&target, workspace.path().join("link")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(workspace.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: "link".into(),
                content: "replacement".into(),
            },
        )
        .await
        .unwrap();

        edit(
            &sandbox,
            EditArgs {
                path: "link".into(),
                old_text: "replacement".into(),
                new_text: "edited".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "edited");
        assert!(
            std::fs::symlink_metadata(workspace.path().join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            read(
                &sandbox,
                ReadArgs {
                    path: "link".into(),
                    offset: 1,
                    limit: 1,
                },
                MAX_READ_IMAGE_BYTES,
            )
            .await
            .unwrap(),
            ReadOutput::Text("edited".into())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follows_chained_and_parent_symlinks_inside_workspace() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir(temp.path().join("data")).unwrap();
        std::fs::write(temp.path().join("data/file"), "old").unwrap();
        std::os::unix::fs::symlink("data", temp.path().join("linked-dir")).unwrap();
        std::os::unix::fs::symlink("linked-dir/file", temp.path().join("first")).unwrap();
        std::os::unix::fs::symlink("first", temp.path().join("second")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: "second".into(),
                content: "new".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("data/file")).unwrap(),
            "new"
        );
        assert!(
            std::fs::symlink_metadata(temp.path().join("second"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_follows_dangling_symlink_with_workspace_parent() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir(temp.path().join("data")).unwrap();
        std::os::unix::fs::symlink("data/new", temp.path().join("link")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: "link".into(),
                content: "created".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("data/new")).unwrap(),
            "created"
        );
        assert!(
            std::fs::symlink_metadata(temp.path().join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nested_invocation_can_follow_symlink_within_workspace() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let nested = temp.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(temp.path().join("target"), "old").unwrap();
        std::os::unix::fs::symlink("../target", nested.join("link")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(&nested, true);

        write(
            &sandbox,
            WriteArgs {
                path: "link".into(),
                content: "new".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("target")).unwrap(),
            "new"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_guest_destination_outside_workspace_remains_allowed() {
        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        let destination = outside.path().join("direct");
        let sandbox = SandboxTurn::for_test_with_allow_writes(workspace.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: destination.to_string_lossy().into_owned(),
                content: "allowed in isolated guest".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            "allowed in isolated guest"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follows_parent_traversal_after_an_intermediate_symlink() {
        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir(workspace.path().join("data")).unwrap();
        std::os::unix::fs::symlink("data", workspace.path().join("link")).unwrap();
        let target = outside.path().join("target");
        std::fs::write(&target, "outside").unwrap();
        let outside_name = outside.path().file_name().unwrap().to_string_lossy();
        let target_through_link = format!("link/../../{outside_name}/target");
        let missing_through_link = format!("link/../../{outside_name}/missing");
        let sandbox = SandboxTurn::for_test_with_allow_writes(workspace.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: target_through_link.clone(),
                content: "replacement".into(),
            },
        )
        .await
        .unwrap();

        write(
            &sandbox,
            WriteArgs {
                path: missing_through_link,
                content: "created".into(),
            },
        )
        .await
        .unwrap();

        edit(
            &sandbox,
            EditArgs {
                path: target_through_link,
                old_text: "replacement".into(),
                new_text: "edited".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "edited");
        assert_eq!(
            std::fs::read_to_string(outside.path().join("missing")).unwrap(),
            "created"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn allows_parent_traversal_after_symlink_when_destination_stays_in_workspace() {
        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::create_dir(workspace.path().join("data")).unwrap();
        std::os::unix::fs::symlink("data", workspace.path().join("link")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(workspace.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: "link/../target".into(),
                content: "inside".into(),
            },
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(workspace.path().join("target")).unwrap(),
            "inside"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follows_symlinked_parent_outside_workspace() {
        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("linked-dir")).unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(workspace.path(), true);

        write(
            &sandbox,
            WriteArgs {
                path: "linked-dir/new".into(),
                content: "created".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(outside.path().join("new")).unwrap(),
            "created"
        );
    }
}
