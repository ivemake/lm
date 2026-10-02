use std::io::{self, Write};

use crossterm::{
    queue,
    style::{Attribute, Color, SetAttribute, SetForegroundColor},
};
use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use unicode_width::UnicodeWidthChar;

use crate::event::{BashReport, BashStatus, EditSnapshot, Outcome};

const PATH_FOREGROUND: Color = Color::Rgb {
    r: 80,
    g: 200,
    b: 220,
};
const REMOVED_FOREGROUND: Color = Color::Rgb {
    r: 245,
    g: 130,
    b: 130,
};
const ADDED_FOREGROUND: Color = Color::Rgb {
    r: 190,
    g: 190,
    b: 90,
};
const MAX_BODY_ROWS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpanStyle {
    Normal,
    Bold,
    Path,
    Dim,
    Removed,
    Added,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) text: String,
    pub(crate) style: SpanStyle,
}

pub(crate) type Line = Vec<Span>;

pub(crate) fn span(text: impl Into<String>, style: SpanStyle) -> Span {
    Span {
        text: sanitize(&text.into()),
        style,
    }
}

pub(crate) fn line(text: impl Into<String>) -> Line {
    vec![span(text, SpanStyle::Normal)]
}

pub(crate) fn apply_style(
    writer: &mut impl Write,
    style: SpanStyle,
    foreground: Color,
) -> io::Result<()> {
    queue!(writer, SetAttribute(Attribute::NormalIntensity))?;
    match style {
        SpanStyle::Normal => queue!(writer, SetForegroundColor(foreground))?,
        SpanStyle::Bold => {
            queue!(
                writer,
                SetForegroundColor(foreground),
                SetAttribute(Attribute::Bold)
            )?;
        }
        SpanStyle::Path => queue!(writer, SetForegroundColor(PATH_FOREGROUND))?,
        SpanStyle::Dim => {
            queue!(
                writer,
                SetForegroundColor(foreground),
                SetAttribute(Attribute::Dim)
            )?;
        }
        SpanStyle::Removed => queue!(writer, SetForegroundColor(REMOVED_FOREGROUND))?,
        SpanStyle::Added => queue!(writer, SetForegroundColor(ADDED_FOREGROUND))?,
    }
    Ok(())
}

pub(crate) fn pending_tool_card(name: &str, args: &str, status: &str, width: usize) -> Vec<Line> {
    if name == "bash" {
        return bash_progress_card(args, &[], &[], status, width);
    }

    let value = serde_json::from_str::<Value>(args).ok();
    let path = value
        .as_ref()
        .and_then(|value| value.get("path"))
        .and_then(Value::as_str);
    let mut header = vec![span(sanitize(name).to_lowercase(), SpanStyle::Bold)];
    if let Some(path) = path {
        header.push(span(" ", SpanStyle::Normal));
        header.push(span(path, SpanStyle::Path));
    }
    header.push(span(format!(" ({status})"), SpanStyle::Dim));
    let inner_width = width.max(12).saturating_sub(4).max(1);
    let mut card = vec![Vec::new()];
    card.extend(wrap_line(header, inner_width));
    card.push(Vec::new());
    card
}

pub(crate) fn running_bash_card(
    args: &str,
    stdout: &[u8],
    stderr: &[u8],
    width: usize,
) -> Vec<Line> {
    let value = serde_json::from_str::<Value>(args).ok();
    let timeout = value
        .as_ref()
        .and_then(|value| value.get("timeout_seconds"))
        .and_then(Value::as_u64)
        .unwrap_or(120);
    bash_progress_card(
        args,
        stdout,
        stderr,
        &format!("running; timeout {timeout}s"),
        width,
    )
}

pub(crate) fn unfinished_bash_card(
    args: &str,
    stdout: &[u8],
    stderr: &[u8],
    width: usize,
) -> Vec<Line> {
    bash_progress_card(args, stdout, stderr, "unfinished", width)
}

fn bash_progress_card(
    args: &str,
    stdout: &[u8],
    stderr: &[u8],
    status: &str,
    width: usize,
) -> Vec<Line> {
    let value = serde_json::from_str::<Value>(args).ok();
    let command = value
        .as_ref()
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("<command unavailable>");
    let inner_width = width.max(12).saturating_sub(4).max(1);
    let mut card = vec![Vec::new()];
    card.extend(wrap_line(
        vec![
            span("$ ", SpanStyle::Normal),
            span(command, SpanStyle::Bold),
            span(format!(" ({status})"), SpanStyle::Dim),
        ],
        inner_width,
    ));

    let output = [
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .map(|part| part.into_owned())
    .collect::<Vec<_>>()
    .join("\n");
    let body = trim_body(
        text_lines(&output)
            .into_iter()
            .flat_map(|line| wrap_line(line, inner_width))
            .collect::<Vec<_>>(),
    );
    if !body.is_empty() {
        card.push(Vec::new());
        card.extend(body);
    }
    card.push(Vec::new());
    card
}

pub(crate) fn tool_card(
    name: &str,
    args: &str,
    result: &str,
    outcome: &Outcome,
    edit: Option<&EditSnapshot>,
    bash_report: Option<&BashReport>,
    width: usize,
) -> Vec<Line> {
    let value = serde_json::from_str::<Value>(args).ok();
    let path = value
        .as_ref()
        .and_then(|value| value.get("path"))
        .and_then(Value::as_str);
    let clean_name = sanitize(name).to_lowercase();
    let mut header = vec![span(clean_name, SpanStyle::Bold)];
    if let Some(path) = path {
        header.push(span(" ", SpanStyle::Normal));
        header.push(span(path, SpanStyle::Path));
    }

    let mut body = match name {
        "read" if outcome.succeeded() && path.is_some() => Vec::new(),
        "write" if value.is_some() => value
            .as_ref()
            .and_then(|value| value.get("content"))
            .and_then(Value::as_str)
            .map(text_lines)
            .unwrap_or_else(|| generic_body(args, result, outcome)),
        "edit" if value.is_some() => edit_body(value.as_ref(), edit, result, outcome),
        "bash" if value.is_some() => bash_body(value.as_ref(), result, outcome, bash_report),
        _ => generic_body(args, result, outcome),
    };

    if !outcome.succeeded() && name != "bash" {
        let summary = failure_summary(outcome, result);
        if summary.trim() != result.trim() || matches!(name, "write" | "edit") {
            body.push(line(summary));
        }
    }

    let inner_width = width.max(12).saturating_sub(4).max(1);
    let mut wrapped_body: Vec<Line> = body
        .into_iter()
        .flat_map(|line| wrap_line(line, inner_width))
        .collect();
    wrapped_body = trim_body(wrapped_body);

    let bash_command = (name == "bash")
        .then(|| {
            value
                .as_ref()
                .and_then(|value| value.get("command"))
                .and_then(Value::as_str)
        })
        .flatten();
    let mut card = vec![Vec::new()];
    if bash_command.is_none() {
        card.extend(wrap_line(header, inner_width));
    }
    if let Some(command) = bash_command {
        let timeout = value
            .as_ref()
            .and_then(|value| value.get("timeout_seconds"))
            .and_then(Value::as_u64)
            .unwrap_or(120);
        card.extend(wrap_line(
            vec![
                span("$ ", SpanStyle::Normal),
                span(command, SpanStyle::Bold),
                span(format!(" (timeout {timeout}s)"), SpanStyle::Dim),
            ],
            inner_width,
        ));
    }
    if !wrapped_body.is_empty() {
        card.push(Vec::new());
        card.extend(wrapped_body);
    }
    card.push(Vec::new());
    card
}

pub(crate) fn generic_body(args: &str, result: &str, outcome: &Outcome) -> Vec<Line> {
    let mut lines = Vec::new();
    if serde_json::from_str::<Value>(args).is_err() && !args.trim().is_empty() {
        lines.push(line(format!("arguments: {args}")));
    }
    if !result.trim().is_empty() {
        lines.extend(text_lines(result));
    } else if !outcome.succeeded() {
        lines.push(line(failure_summary(outcome, result)));
    }
    lines
}

pub(crate) fn bash_body(
    value: Option<&Value>,
    result: &str,
    outcome: &Outcome,
    report: Option<&BashReport>,
) -> Vec<Line> {
    let parsed = report
        .map(bash_report_result)
        .unwrap_or_else(|| parse_bash_result(result));
    let mut body = text_lines(&parsed.output);
    if !outcome.succeeded() {
        let summary = if let Some(code) = parsed.status_code {
            format!("Command exited with code {code}")
        } else if let Some(BashReport {
            status: BashStatus::TimedOut { seconds },
            ..
        }) = report
        {
            format!("Command timed out after {seconds}s")
        } else if result.contains("timed out") {
            let timeout = value
                .and_then(|value| value.get("timeout_seconds"))
                .and_then(Value::as_u64)
                .unwrap_or(120);
            format!("Command timed out after {timeout}s")
        } else {
            failure_summary(outcome, result)
        };
        body.push(vec![span(summary, SpanStyle::Bold)]);
    }
    body
}

pub(crate) struct BashResult {
    pub(crate) status_code: Option<i32>,
    pub(crate) output: String,
}

pub(crate) fn bash_report_result(report: &BashReport) -> BashResult {
    let mut parts = Vec::new();
    if !report.stdout.is_empty() {
        parts.push(
            String::from_utf8_lossy(&report.stdout)
                .trim_end()
                .to_owned(),
        );
    }
    if !report.stderr.is_empty() {
        parts.push(
            String::from_utf8_lossy(&report.stderr)
                .trim_end()
                .to_owned(),
        );
    }
    if report.stdout_truncated {
        parts.push("[stdout truncated]".to_owned());
    }
    if report.stderr_truncated {
        parts.push("[stderr truncated]".to_owned());
    }
    BashResult {
        status_code: match report.status {
            BashStatus::Exited(code) => Some(code),
            BashStatus::Signaled | BashStatus::TimedOut { .. } => None,
        },
        output: parts.join("\n"),
    }
}

pub(crate) fn parse_bash_result(result: &str) -> BashResult {
    let clean = sanitize(result);
    let mut lines = clean.lines();
    let first = lines.next().unwrap_or_default();
    let status_code = first
        .strip_prefix("status: ")
        .and_then(|code| code.parse().ok());
    if !first.starts_with("status: ") {
        return BashResult {
            status_code: None,
            output: clean,
        };
    }
    let remainder = lines.collect::<Vec<_>>().join("\n");
    let output = if let Some(stdout) = remainder.strip_prefix("stdout:\n") {
        let (stdout, stderr) = if let Some(stderr) = stdout.strip_prefix("stderr:") {
            ("", stderr)
        } else if let Some((stdout, stderr)) = stdout.rsplit_once("\nstderr:") {
            (stdout, stderr)
        } else {
            (stdout, "")
        };
        [
            stdout.trim_end(),
            stderr.trim_start_matches('\n').trim_end(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
    } else {
        remainder
    };
    BashResult {
        status_code,
        output,
    }
}

pub(crate) fn edit_body(
    value: Option<&Value>,
    snapshot: Option<&EditSnapshot>,
    result: &str,
    outcome: &Outcome,
) -> Vec<Line> {
    let owned;
    let snapshot = if let Some(snapshot) = snapshot {
        snapshot
    } else {
        let old_text = value
            .and_then(|value| value.get("old_text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let new_text = value
            .and_then(|value| value.get("new_text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        owned = EditSnapshot {
            start_line: 1,
            before: Vec::new(),
            after: Vec::new(),
            old_text,
            new_text,
            omitted_before: false,
            omitted_after: false,
        };
        &owned
    };

    let mut lines = Vec::new();
    if snapshot.omitted_before {
        lines.push(vec![span("…", SpanStyle::Dim)]);
    }
    for (number, content) in &snapshot.before {
        lines.push(diff_line(' ', Some(*number), content, SpanStyle::Normal));
    }

    let diff = TextDiff::from_lines(&snapshot.old_text, &snapshot.new_text);
    let mut old_number = snapshot.start_line;
    let mut new_number = snapshot.start_line;
    for change in diff.iter_all_changes() {
        let content = change.value().trim_end_matches('\n');
        match change.tag() {
            ChangeTag::Delete => {
                lines.push(diff_line(
                    '-',
                    Some(old_number),
                    content,
                    SpanStyle::Removed,
                ));
                old_number += 1;
            }
            ChangeTag::Insert => {
                lines.push(diff_line('+', Some(new_number), content, SpanStyle::Added));
                new_number += 1;
            }
            ChangeTag::Equal => {
                lines.push(diff_line(' ', Some(old_number), content, SpanStyle::Normal));
                old_number += 1;
                new_number += 1;
            }
        }
    }
    for (number, content) in &snapshot.after {
        lines.push(diff_line(' ', Some(*number), content, SpanStyle::Normal));
    }
    if snapshot.omitted_after {
        lines.push(vec![span("…", SpanStyle::Dim)]);
    }
    if lines.is_empty() && !outcome.succeeded() {
        lines.extend(text_lines(result));
    }
    lines
}

pub(crate) fn diff_line(
    marker: char,
    number: Option<usize>,
    content: &str,
    style: SpanStyle,
) -> Line {
    vec![span(
        format!(
            "{marker}{:>5}  {content}",
            number.map_or_else(String::new, |number| number.to_string())
        ),
        style,
    )]
}

pub(crate) fn text_lines(text: &str) -> Vec<Line> {
    let clean = sanitize(text);
    if clean.is_empty() {
        return Vec::new();
    }
    clean.split('\n').map(line).collect()
}

pub(crate) fn trim_body(lines: Vec<Line>) -> Vec<Line> {
    if lines.len() <= MAX_BODY_ROWS {
        return lines;
    }
    let head = MAX_BODY_ROWS / 2;
    let tail = MAX_BODY_ROWS - head - 1;
    let omitted = lines.len() - head - tail;
    let mut trimmed = Vec::with_capacity(MAX_BODY_ROWS);
    trimmed.extend(lines[..head].iter().cloned());
    trimmed.push(vec![span(
        format!("… {omitted} lines omitted …"),
        SpanStyle::Dim,
    )]);
    trimmed.extend(lines[lines.len() - tail..].iter().cloned());
    trimmed
}

pub(crate) fn wrap_line(line: Line, width: usize) -> Vec<Line> {
    if line.is_empty() {
        return vec![Vec::new()];
    }
    let mut output = vec![Vec::new()];
    let mut used = 0;
    for source in line {
        let mut current = String::new();
        for character in source.text.chars() {
            if character == '\n' {
                if !current.is_empty() {
                    output
                        .last_mut()
                        .expect("one output row")
                        .push(span(std::mem::take(&mut current), source.style));
                }
                output.push(Vec::new());
                used = 0;
                continue;
            }
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if used > 0 && used + character_width > width {
                if !current.is_empty() {
                    output
                        .last_mut()
                        .expect("one output row")
                        .push(span(std::mem::take(&mut current), source.style));
                }
                output.push(Vec::new());
                used = 0;
            }
            current.push(character);
            used += character_width;
        }
        if !current.is_empty() {
            output
                .last_mut()
                .expect("one output row")
                .push(span(current, source.style));
        }
    }
    output
}

pub(crate) fn plain_tool_label(name: &str, args: &str) -> String {
    let value = serde_json::from_str::<Value>(args).ok();
    let detail = match name {
        "bash" => value
            .as_ref()
            .and_then(|value| value.get("command"))
            .and_then(Value::as_str)
            .map(|command| format!(" $ {command}")),
        _ => value
            .as_ref()
            .and_then(|value| value.get("path"))
            .and_then(Value::as_str)
            .map(|path| format!(" {path}")),
    }
    .unwrap_or_default();
    format!("{}{}", sanitize(name), sanitize(&detail))
}

pub(crate) fn plain_summary(
    name: &str,
    args: &str,
    result: &str,
    outcome: &Outcome,
    bash_report: Option<&BashReport>,
) -> String {
    let value = serde_json::from_str::<Value>(args).ok();
    let detail = match name {
        "bash" => value
            .as_ref()
            .and_then(|value| value.get("command"))
            .and_then(Value::as_str)
            .map(|command| format!(" $ {command}")),
        _ => value
            .as_ref()
            .and_then(|value| value.get("path"))
            .and_then(Value::as_str)
            .map(|path| format!(" {path}")),
    }
    .unwrap_or_default();
    let mut summary = format!(
        "{}{}: {}",
        sanitize(name),
        sanitize(&detail),
        outcome_label(outcome)
    );
    if !outcome.succeeded() {
        let parsed = (name == "bash").then(|| {
            bash_report
                .map(bash_report_result)
                .unwrap_or_else(|| parse_bash_result(result))
        });
        let reason = parsed
            .and_then(|parsed| {
                parsed
                    .status_code
                    .map(|code| format!("Command exited with code {code}"))
            })
            .unwrap_or_else(|| failure_summary(outcome, result));
        summary.push_str(" — ");
        summary.push_str(&sanitize(&reason).replace('\n', " "));
    }
    summary
}

pub(crate) fn outcome_label(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Success => "success",
        Outcome::Failure { .. } => "failed",
        Outcome::Skipped => "skipped",
        Outcome::Denied => "denied",
    }
}

pub(crate) fn failure_summary(outcome: &Outcome, result: &str) -> String {
    match outcome {
        Outcome::Success => String::new(),
        Outcome::Failure { message, .. } if !message.trim().is_empty() => message.clone(),
        Outcome::Failure { kind, .. } => format!("Tool failed ({kind})"),
        Outcome::Skipped => {
            if result.trim().is_empty() {
                "Tool call was skipped".to_owned()
            } else {
                result.trim().to_owned()
            }
        }
        Outcome::Denied => {
            if result.trim().is_empty() {
                "Tool call was denied".to_owned()
            } else {
                result.trim().to_owned()
            }
        }
    }
}

pub(crate) fn sanitize(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut escaped = false;
                    for next in chars.by_ref() {
                        if next == '\x07' || (escaped && next == '\\') {
                            break;
                        }
                        escaped = next == '\x1b';
                    }
                }
                Some(_) | None => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    continue;
                }
                output.push('\n');
            }
            '\n' => output.push('\n'),
            '\t' => output.push_str("    "),
            character if character.is_control() => {}
            character => output.push(character),
        }
    }
    output
}

pub(crate) fn display_width(value: &str) -> usize {
    value
        .chars()
        .map(|character| UnicodeWidthChar::width(character).unwrap_or(0))
        .sum()
}
