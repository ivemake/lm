use lm_core::InvocationHeading;

use crate::ui_markdown::{self, Line};

const MAX_PREVIEW_BYTES: usize = 16 * 1024;

pub(super) fn lines(heading: &InvocationHeading) -> Vec<Line> {
    let session = match &heading.session {
        Some(session) => {
            let mut value = single_line(&session.id);
            if session.created {
                value.push_str(" (new)");
            }
            value
        }
        None => "none".into(),
    };
    let mut model = single_line(&heading.model);
    if let Some(effort) = heading.effort {
        model.push_str(&format!(" ({})", effort.as_str()));
    }
    let mut lines = vec![
        Line::labeled(
            "Context:",
            &single_line(&heading.workspace_root.to_string_lossy()),
        ),
        Line::labeled("Session:", &session),
        Line::labeled("Model:", &model),
    ];
    if !heading.remote_ports.is_empty() {
        lines.push(forwarded(
            "Host ports forwarded:",
            "guest",
            "host",
            heading.remote_ports.iter().map(|p| (p.guest, p.host)),
        ));
    }
    if !heading.ports.is_empty() {
        lines.push(forwarded(
            "Guest ports forwarded:",
            "host",
            "guest",
            heading.ports.iter().map(|p| (p.host, p.guest)),
        ));
    }
    if heading.allow_writes {
        lines.push(Line::plain("Workspace writes allowed"));
    }
    if !heading.mounts.is_empty() {
        lines.push(Line::plain("Bind mounts:"));
        lines.extend(heading.mounts.iter().map(|mount| {
            Line::plain(&single_line(&format!(
                "- {:?} → {:?} ({})",
                mount.host(),
                mount.guest(),
                mount.mode().as_str()
            )))
        }));
    }
    let end = heading.prompt.floor_char_boundary(MAX_PREVIEW_BYTES);
    let preview = &heading.prompt[..end];
    let truncated = end < heading.prompt.len();
    if truncated || !preview.trim().is_empty() {
        lines.push(Line::default());
        lines.extend(ui_markdown::parse_lines(preview));
        if truncated {
            lines.push(Line::plain(
                "[Prompt preview truncated; only the display is shortened.]",
            ));
        }
    }
    if !heading.attachment_paths.is_empty() {
        lines.push(Line::default());
        lines.push(Line::plain("Attachments:"));
        lines.extend(
            heading
                .attachment_paths
                .iter()
                .map(|path| Line::plain(&format!("- {path:?}"))),
        );
    }
    lines
}

fn forwarded(
    label: &str,
    source: &str,
    destination: &str,
    ports: impl Iterator<Item = (u16, u16)>,
) -> Line {
    let mappings = ports
        .map(|(listener, target)| {
            if listener == target {
                listener.to_string()
            } else {
                format!("{source} {listener} → {destination} {target}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    Line::labeled(label, &mappings)
}

/// Keep metadata on one line without changing ordinary characters.
fn single_line(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            escaped.extend(ch.escape_debug());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

    #[test]
    fn existing_session_has_no_suffix() {
        let mut heading = super::super::tests::invocation_heading();
        heading.session.as_mut().unwrap().created = false;
        let lines = lines(&heading);
        let session_row: String = ui_markdown::rows(&lines, 80)
            .nth(1)
            .unwrap()
            .text()
            .collect();
        assert_eq!(session_row, "Session: session-id");
    }

    #[test]
    fn attachment_paths_keep_distinct_bytes_and_escape_line_breaks() {
        let mut heading = super::super::tests::invocation_heading();
        heading.attachment_paths = [
            b"/project/a\x80.pdf".as_slice(),
            b"/project/a\x81.pdf",
            b"/project/a\n.pdf",
            b"/project/a\\n.pdf",
        ]
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .into();
        let lines = lines(&heading);
        let rows: Vec<String> = ui_markdown::rows(&lines, 80)
            .map(|row| row.text().collect())
            .collect();
        assert!(rows.ends_with(&[
            r#"- "/project/a\x80.pdf""#.into(),
            r#"- "/project/a\x81.pdf""#.into(),
            r#"- "/project/a\n.pdf""#.into(),
            r#"- "/project/a\\n.pdf""#.into(),
        ]));
    }

    #[test]
    fn bind_mounts_display_the_effective_mode_and_escape_paths() {
        let mut heading = super::super::tests::invocation_heading();
        let cwd = std::env::current_dir().unwrap();
        let spec = "Cargo.toml:/input\nfile".parse().unwrap();
        let mounts = lm_core::BindMounts::prepare(&[spec], &cwd, &cwd, false).unwrap();
        heading.mounts = mounts.entries().to_vec();
        let rows: Vec<String> = ui_markdown::rows(&lines(&heading), 4096)
            .map(|row| row.text().collect())
            .collect();
        assert!(
            rows.windows(2).any(|pair| {
                pair[0] == "Bind mounts:" && pair[1].ends_with(r#" → "/input\nfile" (ro)"#)
            }),
            "{rows:?}"
        );
    }

    #[test]
    fn prompt_preview_stops_at_a_utf8_boundary() {
        let mut heading = super::super::tests::invocation_heading();
        let prefix = "x".repeat(MAX_PREVIEW_BYTES - 1);
        heading.prompt = format!("{prefix}界omitted");
        let lines = lines(&heading);
        let rows: Vec<String> = ui_markdown::rows(&lines, MAX_PREVIEW_BYTES + 1)
            .map(|row| row.text().collect())
            .collect();
        assert!(rows.windows(2).any(|pair| {
            pair[0] == prefix && pair[1].starts_with("[Prompt preview truncated;")
        }));
    }
}
