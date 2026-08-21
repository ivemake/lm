use std::{
    io::{BufRead, BufReader, Write as _},
    path::{Path, PathBuf},
};

use serde::Deserialize;

const MAX_READ_LINES: usize = 2_000;
const MAX_READ_BYTES: usize = 50 * 1024;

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

pub fn resolve(cwd: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

pub fn read(cwd: &Path, args: ReadArgs) -> std::result::Result<String, String> {
    if args.offset == 0 {
        return Err("offset must be at least 1".into());
    }
    if args.limit == 0 {
        return Err("limit must be at least 1".into());
    }

    let path = resolve(cwd, &args.path);
    let metadata =
        std::fs::metadata(&path).map_err(|error| format!("inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular text file", path.display()));
    }
    let file =
        std::fs::File::open(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line_number = 1usize;
    while line_number < args.offset {
        let line = consume_line(&mut reader, None)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        if !line.had_data {
            return Ok(format!(
                "[offset {} is past end of file ({} lines)]",
                args.offset,
                line_number - 1
            ));
        }
        line_number += 1;
    }

    let requested = args.limit.min(MAX_READ_LINES);
    let mut bytes = Vec::with_capacity(MAX_READ_BYTES.min(8 * 1024));
    let mut taken = 0usize;
    let mut byte_truncated = false;
    while taken < requested {
        let line = consume_line(&mut reader, Some(&mut bytes))
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        if !line.had_data {
            break;
        }
        taken += 1;
        if line.overflow {
            byte_truncated = true;
            break;
        }
        if !line.ended_with_newline {
            break;
        }
    }

    let more_lines = !byte_truncated
        && taken == requested
        && !reader
            .fill_buf()
            .map_err(|error| format!("read {}: {error}", path.display()))?
            .is_empty();
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if byte_truncated && error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            String::from_utf8(error.into_bytes()[..valid].to_vec())
                .expect("valid UTF-8 prefix reported by the standard library")
        }
        Err(_) => return Err(format!("{} is not valid UTF-8 text", path.display())),
    };
    let mut output = text;
    if byte_truncated {
        if !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&format!(
            "[truncated within line {}; remaining bytes of that line were not returned]",
            args.offset + taken.saturating_sub(1)
        ));
    } else if more_lines {
        if !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&format!(
            "[truncated; continue with offset {}]",
            args.offset + taken
        ));
    }
    Ok(output)
}

#[derive(Default)]
struct ConsumedLine {
    had_data: bool,
    ended_with_newline: bool,
    overflow: bool,
}

fn consume_line<R: BufRead>(
    reader: &mut R,
    mut output: Option<&mut Vec<u8>>,
) -> std::io::Result<ConsumedLine> {
    let mut consumed = ConsumedLine::default();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(consumed);
        }
        consumed.had_data = true;
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if let Some(output) = output.as_deref_mut() {
            let remaining = MAX_READ_BYTES.saturating_sub(output.len());
            let keep = remaining.min(length);
            output.extend_from_slice(&available[..keep]);
            consumed.overflow |= keep < length;
        }
        consumed.ended_with_newline = available[length - 1] == b'\n';
        reader.consume(length);
        if consumed.overflow || consumed.ended_with_newline {
            return Ok(consumed);
        }
    }
}

pub fn write(cwd: &Path, args: WriteArgs) -> std::result::Result<String, String> {
    let path = resolve(cwd, &args.path);
    atomic_write(&path, args.content.as_bytes())?;
    Ok(format!(
        "wrote {} bytes to {}",
        args.content.len(),
        args.path
    ))
}

pub fn edit(cwd: &Path, args: EditArgs) -> std::result::Result<String, String> {
    if args.old_text.is_empty() {
        return Err("old_text cannot be empty".into());
    }
    let path = resolve(cwd, &args.path);
    let bytes =
        std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{} is not valid UTF-8 text", path.display()))?;
    let matches: Vec<_> = text
        .match_indices(&args.old_text)
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [] => Err("old_text was not found".into()),
        [index] => {
            let mut updated =
                String::with_capacity(text.len() - args.old_text.len() + args.new_text.len());
            updated.push_str(&text[..*index]);
            updated.push_str(&args.new_text);
            updated.push_str(&text[*index + args.old_text.len()..]);
            atomic_write(&path, updated.as_bytes())?;
            Ok(format!("updated {}", args.path))
        }
        _ => Err(format!(
            "old_text matched {} locations; it must match exactly once",
            matches.len()
        )),
    }
}

fn atomic_write(path: &Path, contents: &[u8]) -> std::result::Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid path {}", path.display()))?;
    let temporary = parent.join(format!(".lm-write-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|error| format!("create {}: {error}", temporary.display()))?;
        if let Ok(metadata) = std::fs::symlink_metadata(path)
            && metadata.file_type().is_file()
        {
            file.set_permissions(metadata.permissions())
                .map_err(|error| format!("set permissions on {}: {error}", temporary.display()))?;
        }
        file.write_all(contents)
            .map_err(|error| format!("write {}: {error}", temporary.display()))?;
        file.sync_all()
            .map_err(|error| format!("flush {}: {error}", temporary.display()))?;
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("replace {}: {error}", path.display()))?;
        if let Ok(directory) = std::fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_requires_one_match() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "one two one").unwrap();
        let result = edit(
            temp.path(),
            EditArgs {
                path: "file".into(),
                old_text: "one".into(),
                new_text: "1".into(),
            },
        );
        assert!(result.unwrap_err().contains("2 locations"));
    }

    #[test]
    fn oversized_line_is_bounded_without_false_continuation() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), vec![b'x'; MAX_READ_BYTES * 2]).unwrap();
        let result = read(
            temp.path(),
            ReadArgs {
                path: "file".into(),
                offset: 1,
                limit: 1,
            },
        )
        .unwrap();
        assert!(result.len() < MAX_READ_BYTES + 100);
        assert!(result.contains("truncated within line 1"));
        assert!(!result.contains("continue with offset"));
    }

    #[test]
    fn read_supports_line_offsets() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "a\nb\nc\n").unwrap();
        let result = read(
            temp.path(),
            ReadArgs {
                path: "file".into(),
                offset: 2,
                limit: 1,
            },
        )
        .unwrap();
        assert_eq!(result, "b\n[truncated; continue with offset 3]");
    }
}
