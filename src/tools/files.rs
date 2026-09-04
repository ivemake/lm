use std::path::Path;

use serde::Deserialize;

use crate::{event::EditSnapshot, sandbox::SandboxTurn};

const MAX_READ_LINES: usize = 2_000;
const MAX_READ_BYTES: usize = 50 * 1024;
const MAX_EDIT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct ReadArgs {
    pub path: String,
    #[serde(default = "default_offset")]
    pub offset: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_offset() -> usize {
    1
}

fn default_limit() -> usize {
    MAX_READ_LINES
}

#[derive(Clone, Debug, Deserialize)]
pub struct WriteArgs {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EditArgs {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

pub async fn read(sandbox: &SandboxTurn, args: ReadArgs) -> std::result::Result<String, String> {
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
        return Err(format!("{} is not a regular text file", path.display()));
    }
    let mut collector = ReadCollector::new(args.offset, args.limit.min(MAX_READ_LINES));
    sandbox
        .read_chunks(&path, |chunk| collector.consume(chunk))
        .await
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    collector.finish(&path)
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
    atomic_write(sandbox, &path, args.content.as_bytes()).await?;
    Ok(format!(
        "wrote {} bytes to {}",
        args.content.len(),
        args.path
    ))
}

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
    let metadata = sandbox
        .stat(&path, true)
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
        .read_bytes_limited(&path, MAX_EDIT_BYTES as usize)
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
            atomic_write(sandbox, &path, updated.as_bytes()).await?;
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
    path: &Path,
    contents: &[u8],
) -> std::result::Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid path {}", path.display()))?;
    let temporary = parent.join(format!(".lm-write-{}.tmp", uuid::Uuid::new_v4()));
    let existing_mode = sandbox
        .stat(path, false)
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
        sandbox
            .rename(&temporary, path)
            .await
            .map_err(|error| format!("replace {}: {error}", path.display()))?;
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
        let sandbox = SandboxTurn::for_test(temp.path());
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
        let sandbox = SandboxTurn::for_test(temp.path());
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
        let sandbox = SandboxTurn::for_test(temp.path());
        let result = read(
            &sandbox,
            ReadArgs {
                path: "file".into(),
                offset: 1,
                limit: 1,
            },
        )
        .await
        .unwrap();
        assert!(result.len() < MAX_READ_BYTES + 100);
        assert!(result.contains("truncated within line 1"));
        assert!(!result.contains("continue with offset"));
    }

    #[tokio::test]
    async fn read_supports_line_offsets() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "a\nb\nc\n").unwrap();
        let sandbox = SandboxTurn::for_test(temp.path());
        let result = read(
            &sandbox,
            ReadArgs {
                path: "file".into(),
                offset: 2,
                limit: 1,
            },
        )
        .await
        .unwrap();
        assert_eq!(result, "b\n[truncated; continue with offset 3]");
    }
}
