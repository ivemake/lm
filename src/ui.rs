use std::{
    collections::HashMap,
    future::Future,
    io::{self, IsTerminal, Write},
    time::Duration,
};

use crossterm::{
    queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
};
use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use tokio::sync::mpsc::UnboundedReceiver;
use unicode_width::UnicodeWidthChar;

use crate::{
    error::{Error, Result},
    event::{BashStream, EditSnapshot, Outcome, ProgressEvent},
};

type UiEvent = ProgressEvent;

const RUNNING_BACKGROUND: Color = Color::Rgb {
    r: 48,
    g: 48,
    b: 48,
};
const RUNNING_FOREGROUND: Color = Color::Rgb {
    r: 255,
    g: 255,
    b: 255,
};
const SUCCESS_BACKGROUND: Color = Color::Rgb {
    r: 40,
    g: 50,
    b: 40,
};
const FAILURE_BACKGROUND: Color = Color::Rgb {
    r: 60,
    g: 40,
    b: 40,
};
const CARD_FOREGROUND: Color = Color::Rgb {
    r: 225,
    g: 225,
    b: 225,
};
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
const BRAILLE: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Drive application execution while rendering progress events. Assistant text
/// is streamed to stdout, while tool and status progress is rendered on stderr.
pub async fn drive<F>(future: F, events: UnboundedReceiver<ProgressEvent>) -> Result<()>
where
    F: Future<Output = Result<String>>,
{
    let stderr_is_tty = std::io::stderr().is_terminal();
    let width = if stderr_is_tty {
        crossterm::terminal::size()
            .map(|(columns, _)| usize::from(columns))
            .unwrap_or(80)
    } else {
        80
    };
    let ui = Ui::new(std::io::stdout(), std::io::stderr(), stderr_is_tty, width);
    drive_with_ui(future, events, ui).await
}

/// Injectable variant of [`drive`] used by tests and alternate front ends.
pub async fn drive_with_ui<F, O, E>(
    future: F,
    mut events: UnboundedReceiver<ProgressEvent>,
    mut ui: Ui<O, E>,
) -> Result<()>
where
    F: Future<Output = Result<String>>,
    O: Write,
    E: Write,
{
    tokio::pin!(future);
    let mut events_open = true;
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result = loop {
        tokio::select! {
            biased;
            event = events.recv(), if events_open => match event {
                Some(event) => ui.handle(event).map_err(render_error)?,
                None => events_open = false,
            },
            result = &mut future => break result,
            _ = ticker.tick() => ui.tick().map_err(render_error)?,
        }
    };

    events.close();
    while let Ok(event) = events.try_recv() {
        ui.handle(event).map_err(render_error)?;
    }
    match &result {
        Ok(output) => ui.finish(Some(output)).map_err(render_error)?,
        Err(_) => ui.finish(None).map_err(render_error)?,
    }
    result.map(|_| ())
}

fn render_error(error: io::Error) -> Error {
    Error::Message(format!("render UI: {error}"))
}

#[derive(Debug)]
struct ActiveBash {
    internal_call_id: String,
    args: String,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    rendered_rows: usize,
}

/// Stateful renderer. It deliberately uses ordinary stdout/stderr and never
/// enters an alternate screen or terminal raw mode.
pub struct Ui<O: Write, E: Write> {
    stdout: O,
    stderr: E,
    stderr_is_tty: bool,
    width: usize,
    spinner_visible: bool,
    spinner_frame: usize,
    reuse_cleared_spinner_line: bool,
    has_visible_event: bool,
    turn_had_text: bool,
    stdout_ends_with_newline: bool,
    pending_edits: HashMap<String, EditSnapshot>,
    active_bash: Option<ActiveBash>,
    finished: bool,
}

impl<O: Write, E: Write> Ui<O, E> {
    pub fn new(stdout: O, stderr: E, stderr_is_tty: bool, width: usize) -> Self {
        Self {
            stdout,
            stderr,
            stderr_is_tty,
            width: width.max(12),
            spinner_visible: false,
            spinner_frame: 0,
            reuse_cleared_spinner_line: false,
            has_visible_event: false,
            turn_had_text: false,
            stdout_ends_with_newline: true,
            pending_edits: HashMap::new(),
            active_bash: None,
            finished: false,
        }
    }

    pub fn handle(&mut self, event: UiEvent) -> io::Result<()> {
        match event {
            UiEvent::CompletionCall => {
                self.abandon_active_bash()?;
                self.finish_streamed_turn()?;
                self.turn_had_text = false;
                self.stdout_ends_with_newline = true;
                self.start_spinner()?;
            }
            UiEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    self.abandon_active_bash()?;
                    self.stop_spinner()?;
                    self.stdout.write_all(delta.as_bytes())?;
                    self.stdout.flush()?;
                    self.turn_had_text = true;
                    self.stdout_ends_with_newline = delta.ends_with('\n');
                }
            }
            UiEvent::ModelTurnFinished => self.finish_streamed_turn()?,
            UiEvent::ToolCall {
                name,
                internal_call_id,
                args,
                edit_snapshot,
            } => {
                if name == "edit"
                    && let Some(snapshot) = edit_snapshot
                {
                    self.pending_edits
                        .insert(internal_call_id.clone(), snapshot);
                }
                if name == "bash" && self.stderr_is_tty {
                    self.start_bash(internal_call_id, args)?;
                } else {
                    self.start_spinner()?;
                }
            }
            UiEvent::ToolResult {
                name,
                internal_call_id,
                args,
                result,
                outcome,
            } => {
                self.stop_spinner()?;
                let snapshot = self.pending_edits.remove(&internal_call_id);
                if name == "bash"
                    && self.stderr_is_tty
                    && self
                        .active_bash
                        .as_ref()
                        .is_some_and(|active| active.internal_call_id == internal_call_id)
                {
                    self.finish_bash(&result, &outcome)?;
                } else {
                    self.abandon_active_bash()?;
                    self.render_tool(&name, &args, &result, &outcome, snapshot.as_ref())?;
                }
                self.start_spinner()?;
            }
            UiEvent::BashOutput { stream, bytes } => {
                if self.stderr_is_tty {
                    self.append_bash_output(stream, &bytes)?;
                }
            }
            UiEvent::InvalidToolCall { name, args } => {
                self.abandon_active_bash()?;
                self.stop_spinner()?;
                let raw_args = args.unwrap_or_else(|| "<arguments unavailable>".to_owned());
                self.render_tool(
                    &name,
                    &raw_args,
                    "model requested an unknown or invalid tool",
                    &Outcome::Failure {
                        kind: "invalid_tool_call".to_owned(),
                        message: "model requested an unknown or invalid tool".to_owned(),
                    },
                    None,
                )?;
                self.start_spinner()?;
            }
            UiEvent::AuthDeviceCode { url, code } => {
                self.abandon_active_bash()?;
                self.stop_spinner()?;
                self.begin_visible_event()?;
                writeln!(self.stderr, "Open {url} and enter code: {code}")?;
                self.stderr.flush()?;
            }
            UiEvent::AuthWaiting => {
                writeln!(self.stderr, "Waiting for authorization...")?;
                self.stderr.flush()?;
            }
            UiEvent::Warning(message) => {
                self.abandon_active_bash()?;
                self.stop_spinner()?;
                self.begin_visible_event()?;
                writeln!(self.stderr, "warning: {}", sanitize(&message))?;
                self.stderr.flush()?;
            }
        }
        Ok(())
    }

    pub fn tick(&mut self) -> io::Result<()> {
        if self.spinner_visible && self.stderr_is_tty {
            self.spinner_frame = (self.spinner_frame + 1) % BRAILLE.len();
            self.draw_spinner()?;
        }
        Ok(())
    }

    /// Clear transient UI and finish a successful response without replaying
    /// text that was already streamed. The returned output is a fallback for
    /// providers that emitted no text deltas for the final turn.
    pub fn finish(&mut self, output: Option<&str>) -> io::Result<()> {
        self.abandon_active_bash()?;
        self.stop_spinner()?;
        self.finish_streamed_turn()?;
        if !self.turn_had_text
            && let Some(text) = output
            && !text.is_empty()
        {
            self.stdout
                .write_all(text.trim_end_matches('\n').as_bytes())?;
            self.stdout.write_all(b"\n")?;
            self.stdout.flush()?;
        }
        self.finished = true;
        Ok(())
    }

    fn finish_streamed_turn(&mut self) -> io::Result<()> {
        if self.turn_had_text && !self.stdout_ends_with_newline {
            self.stdout.write_all(b"\n")?;
            self.stdout.flush()?;
            self.stdout_ends_with_newline = true;
        }
        Ok(())
    }

    fn start_spinner(&mut self) -> io::Result<()> {
        // Progress rendering may share a terminal with stdout, so never draw a
        // spinner on the same row as streamed assistant text.
        self.finish_streamed_turn()?;
        if !self.stderr_is_tty || self.spinner_visible {
            return Ok(());
        }
        self.begin_visible_event()?;
        self.spinner_visible = true;
        self.draw_spinner()
    }

    fn begin_visible_event(&mut self) -> io::Result<()> {
        if self.stderr_is_tty {
            if self.reuse_cleared_spinner_line {
                self.reuse_cleared_spinner_line = false;
            } else if self.has_visible_event {
                self.stderr.write_all(b"\r\n")?;
                self.stderr.flush()?;
            }
            self.has_visible_event = true;
        }
        Ok(())
    }

    fn draw_spinner(&mut self) -> io::Result<()> {
        write!(
            self.stderr,
            "\r\x1b[2K{} Working...",
            BRAILLE[self.spinner_frame]
        )?;
        self.stderr.flush()
    }

    fn stop_spinner(&mut self) -> io::Result<()> {
        if self.spinner_visible && self.stderr_is_tty {
            self.stderr.write_all(b"\r\x1b[2K")?;
            self.stderr.flush()?;
            self.reuse_cleared_spinner_line = true;
        }
        self.spinner_visible = false;
        Ok(())
    }

    fn start_bash(&mut self, internal_call_id: String, args: String) -> io::Result<()> {
        self.abandon_active_bash()?;
        self.stop_spinner()?;
        self.finish_streamed_turn()?;
        self.begin_visible_event()?;
        let card = running_bash_card(&args, &[], &[], self.width);
        self.write_card(&card, RUNNING_BACKGROUND, RUNNING_FOREGROUND)?;
        self.active_bash = Some(ActiveBash {
            internal_call_id,
            args,
            stdout: Vec::new(),
            stderr: Vec::new(),
            rendered_rows: card.len(),
        });
        Ok(())
    }

    fn append_bash_output(&mut self, stream: BashStream, bytes: &[u8]) -> io::Result<()> {
        let Some(mut active) = self.active_bash.take() else {
            return Ok(());
        };
        match stream {
            BashStream::Stdout => active.stdout.extend_from_slice(bytes),
            BashStream::Stderr => active.stderr.extend_from_slice(bytes),
        }
        let card = running_bash_card(&active.args, &active.stdout, &active.stderr, self.width);
        self.replace_card(
            active.rendered_rows,
            &card,
            RUNNING_BACKGROUND,
            RUNNING_FOREGROUND,
        )?;
        active.rendered_rows = card.len();
        self.active_bash = Some(active);
        Ok(())
    }

    fn finish_bash(&mut self, result: &str, outcome: &Outcome) -> io::Result<()> {
        let Some(active) = self.active_bash.take() else {
            return Ok(());
        };
        let displayed_result = if result.contains("[discarded after timeout]")
            && (!active.stdout.is_empty() || !active.stderr.is_empty())
        {
            captured_bash_result("status: timed out", &active)
        } else {
            result.to_owned()
        };
        let card = tool_card(
            "bash",
            &active.args,
            &displayed_result,
            outcome,
            None,
            self.width,
        );
        let background = if outcome.succeeded() {
            SUCCESS_BACKGROUND
        } else {
            FAILURE_BACKGROUND
        };
        self.replace_card(active.rendered_rows, &card, background, CARD_FOREGROUND)
    }

    fn abandon_active_bash(&mut self) -> io::Result<()> {
        let Some(active) = self.active_bash.take() else {
            return Ok(());
        };
        let result = captured_bash_result("status: interrupted", &active);
        let outcome = Outcome::Failure {
            kind: "interrupted".to_owned(),
            message: "Command ended without a result".to_owned(),
        };
        let card = tool_card("bash", &active.args, &result, &outcome, None, self.width);
        self.replace_card(
            active.rendered_rows,
            &card,
            FAILURE_BACKGROUND,
            CARD_FOREGROUND,
        )
    }

    fn replace_card(
        &mut self,
        old_rows: usize,
        card: &[Line],
        background: Color,
        foreground: Color,
    ) -> io::Result<()> {
        if old_rows > 0 {
            write!(self.stderr, "\x1b[{old_rows}A")?;
        }
        let rows = old_rows.max(card.len());
        for index in 0..rows {
            self.stderr.write_all(b"\r\x1b[2K")?;
            if let Some(line) = card.get(index) {
                self.write_card_line(line, background, foreground)?;
            }
            self.stderr.write_all(b"\n")?;
        }
        if old_rows > card.len() {
            write!(self.stderr, "\x1b[{}A", old_rows - card.len())?;
        }
        self.stderr.flush()
    }

    fn write_card(
        &mut self,
        card: &[Line],
        background: Color,
        foreground: Color,
    ) -> io::Result<()> {
        for line in card {
            self.write_card_line(line, background, foreground)?;
            self.stderr.write_all(b"\n")?;
        }
        self.stderr.flush()
    }

    fn write_card_line(
        &mut self,
        line: &Line,
        background: Color,
        foreground: Color,
    ) -> io::Result<()> {
        queue!(
            self.stderr,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(background),
            SetForegroundColor(foreground)
        )?;
        self.stderr.write_all(b"  ")?;
        let mut used = 0;
        for span in line {
            apply_style(&mut self.stderr, span.style, foreground)?;
            self.stderr.write_all(span.text.as_bytes())?;
            used += display_width(&span.text);
        }
        queue!(
            self.stderr,
            SetForegroundColor(foreground),
            SetAttribute(Attribute::NormalIntensity)
        )?;
        let inner = self.width.saturating_sub(4);
        for _ in used..inner {
            self.stderr.write_all(b" ")?;
        }
        self.stderr.write_all(b"  ")?;
        queue!(self.stderr, ResetColor, SetAttribute(Attribute::Reset))
    }

    fn render_tool(
        &mut self,
        name: &str,
        args: &str,
        result: &str,
        outcome: &Outcome,
        edit: Option<&EditSnapshot>,
    ) -> io::Result<()> {
        if !self.stderr_is_tty {
            writeln!(
                self.stderr,
                "{}",
                plain_summary(name, args, result, outcome)
            )?;
            return self.stderr.flush();
        }

        self.begin_visible_event()?;
        let card = tool_card(name, args, result, outcome, edit, self.width);
        let background = if outcome.succeeded() {
            SUCCESS_BACKGROUND
        } else {
            FAILURE_BACKGROUND
        };
        self.write_card(&card, background, CARD_FOREGROUND)
    }
}

impl<O: Write, E: Write> Drop for Ui<O, E> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.stop_spinner();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpanStyle {
    Normal,
    Bold,
    Path,
    Dim,
    Removed,
    Added,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    text: String,
    style: SpanStyle,
}

type Line = Vec<Span>;

fn span(text: impl Into<String>, style: SpanStyle) -> Span {
    Span {
        text: sanitize(&text.into()),
        style,
    }
}

fn line(text: impl Into<String>) -> Line {
    vec![span(text, SpanStyle::Normal)]
}

fn apply_style(writer: &mut impl Write, style: SpanStyle, foreground: Color) -> io::Result<()> {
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

fn running_bash_card(args: &str, stdout: &[u8], stderr: &[u8], width: usize) -> Vec<Line> {
    let value = serde_json::from_str::<Value>(args).ok();
    let command = value
        .as_ref()
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("<command unavailable>");
    let timeout = value
        .as_ref()
        .and_then(|value| value.get("timeout_seconds"))
        .and_then(Value::as_u64)
        .unwrap_or(120);
    let inner_width = width.max(12).saturating_sub(4).max(1);
    let mut card = vec![Vec::new()];
    card.extend(wrap_line(
        vec![
            span("$ ", SpanStyle::Normal),
            span(command, SpanStyle::Bold),
            span(format!(" (running; timeout {timeout}s)"), SpanStyle::Dim),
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

fn captured_bash_result(status: &str, active: &ActiveBash) -> String {
    format!(
        "{status}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&active.stdout),
        String::from_utf8_lossy(&active.stderr)
    )
}

fn tool_card(
    name: &str,
    args: &str,
    result: &str,
    outcome: &Outcome,
    edit: Option<&EditSnapshot>,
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
        "bash" if value.is_some() => bash_body(value.as_ref(), result, outcome),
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

fn generic_body(args: &str, result: &str, outcome: &Outcome) -> Vec<Line> {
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

fn bash_body(value: Option<&Value>, result: &str, outcome: &Outcome) -> Vec<Line> {
    let parsed = parse_bash_result(result);
    let mut body = text_lines(&parsed.output);
    if !outcome.succeeded() {
        let summary = if let Some(code) = parsed.status_code {
            format!("Command exited with code {code}")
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

struct BashResult {
    status_code: Option<i32>,
    output: String,
}

fn parse_bash_result(result: &str) -> BashResult {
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

fn edit_body(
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

fn diff_line(marker: char, number: Option<usize>, content: &str, style: SpanStyle) -> Line {
    vec![span(
        format!(
            "{marker}{:>5}  {content}",
            number.map_or_else(String::new, |number| number.to_string())
        ),
        style,
    )]
}

fn text_lines(text: &str) -> Vec<Line> {
    let clean = sanitize(text);
    if clean.is_empty() {
        return Vec::new();
    }
    clean.split('\n').map(line).collect()
}

fn trim_body(lines: Vec<Line>) -> Vec<Line> {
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

fn wrap_line(line: Line, width: usize) -> Vec<Line> {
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

fn plain_summary(name: &str, args: &str, result: &str, outcome: &Outcome) -> String {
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
        let parsed = (name == "bash").then(|| parse_bash_result(result));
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

fn outcome_label(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Success => "success",
        Outcome::Failure { .. } => "failed",
        Outcome::Skipped => "skipped",
        Outcome::Denied => "denied",
    }
}

fn failure_summary(outcome: &Outcome, result: &str) -> String {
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

fn sanitize(value: &str) -> String {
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

fn display_width(value: &str) -> usize {
    value
        .chars()
        .map(|character| UnicodeWidthChar::width(character).unwrap_or(0))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_ansi(value: &[u8]) -> String {
        sanitize(&String::from_utf8_lossy(value))
    }

    #[test]
    fn non_tty_streams_assistant_text_only_to_stdout() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::TextDelta("hello".into())).unwrap();
            ui.handle(UiEvent::ModelTurnFinished).unwrap();
            ui.handle(UiEvent::ToolResult {
                name: "read".into(),
                internal_call_id: "1".into(),
                args: r#"{"path":"a.txt"}"#.into(),
                result: "contents".into(),
                outcome: Outcome::Success,
            })
            .unwrap();
            ui.finish(Some("hello")).unwrap();
        }
        assert_eq!(String::from_utf8(stdout).unwrap(), "hello\n");
        assert_eq!(String::from_utf8(stderr).unwrap(), "read a.txt: success\n");
    }

    #[test]
    fn streams_each_assistant_turn_to_stdout() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::TextDelta("before the tool".into()))
                .unwrap();
            ui.handle(UiEvent::ModelTurnFinished).unwrap();
            ui.handle(UiEvent::ToolCall {
                name: "read".into(),
                internal_call_id: "1".into(),
                args: r#"{"path":"a.txt"}"#.into(),
                edit_snapshot: None,
            })
            .unwrap();
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::TextDelta("after the tool".into()))
                .unwrap();
            ui.handle(UiEvent::ModelTurnFinished).unwrap();
            ui.finish(Some("after the tool")).unwrap();
        }
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            "before the tool\nafter the tool\n"
        );
        assert!(stderr.is_empty());
    }

    #[test]
    fn final_response_is_printed_when_turn_has_no_deltas() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
        ui.handle(UiEvent::CompletionCall).unwrap();
        ui.finish(Some("final only")).unwrap();
        drop(ui);
        assert_eq!(String::from_utf8(stdout).unwrap(), "final only\n");
    }

    #[tokio::test]
    async fn driver_emits_the_final_response_once() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let future = async move {
            let _ = sender.send(UiEvent::TextDelta("streamed final".into()));
            Ok("streamed final\n\n".to_owned())
        };
        let ui = Ui::new(&mut stdout, &mut stderr, false, 80);

        drive_with_ui(future, events, ui).await.unwrap();

        assert_eq!(String::from_utf8(stdout).unwrap(), "streamed final\n");
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn driver_keeps_partial_stream_on_failure() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let future = async move {
            let _ = sender.send(UiEvent::TextDelta("partial response".into()));
            Err(Error::Message("persistence failed".into()))
        };
        let ui = Ui::new(&mut stdout, &mut stderr, false, 80);

        let result = drive_with_ui(future, events, ui).await;

        assert!(result.is_err());
        assert_eq!(String::from_utf8(stdout).unwrap(), "partial response\n");
        assert!(stderr.is_empty());
    }

    #[test]
    fn spinner_hides_for_text_and_returns_for_tool_work() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, true, 80);
        ui.handle(UiEvent::CompletionCall).unwrap();
        ui.handle(UiEvent::TextDelta("prose".into())).unwrap();
        ui.tick().unwrap();
        ui.handle(UiEvent::ToolCall {
            name: "read".into(),
            internal_call_id: "1".into(),
            args: r#"{"path":"a.txt"}"#.into(),
            edit_snapshot: None,
        })
        .unwrap();
        ui.finish(None).unwrap();
        drop(ui);
        assert_eq!(String::from_utf8(stdout).unwrap(), "prose\n");
        let rendered = String::from_utf8(stderr).unwrap();
        assert_eq!(rendered.matches("Working...").count(), 2);
        assert!(!rendered.contains("prose"));
        assert!(rendered.ends_with("\r\x1b[2K"));
    }

    #[test]
    fn reuses_cleared_spinner_row_without_adding_a_second_gap() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, true, 80);
        ui.handle(UiEvent::ToolResult {
            name: "read".into(),
            internal_call_id: "1".into(),
            args: r#"{"path":"a.txt"}"#.into(),
            result: "contents".into(),
            outcome: Outcome::Success,
        })
        .unwrap();
        ui.handle(UiEvent::TextDelta("answer".into())).unwrap();
        ui.finish(None).unwrap();
        drop(ui);

        assert_eq!(String::from_utf8(stdout).unwrap(), "answer\n");
        let rendered = String::from_utf8(stderr).unwrap();
        assert_eq!(rendered.matches("\r\n").count(), 1);
    }

    #[test]
    fn skipped_cards_use_failure_background_and_trim_bodies() {
        let result = (0..40)
            .map(|number| format!("line {number}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, true, 40);
        ui.handle(UiEvent::ToolResult {
            name: "unknown".into(),
            internal_call_id: "1".into(),
            args: "{}".into(),
            result,
            outcome: Outcome::Skipped,
        })
        .unwrap();
        ui.finish(None).unwrap();
        drop(ui);
        let rendered = String::from_utf8(stderr).unwrap();
        assert!(rendered.contains("\x1b[48;2;60;40;40m"));
        assert!(strip_ansi(rendered.as_bytes()).contains("lines omitted"));
    }

    #[test]
    fn bash_success_hides_machine_labels() {
        let card = tool_card(
            "bash",
            r#"{"command":"printf hi","timeout_seconds":5}"#,
            "status: 0\nstdout:\nhi\nstderr:\n",
            &Outcome::Success,
            None,
            80,
        );
        let text = card
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("$ printf hi"));
        assert!(text.contains("hi"));
        assert!(!text.contains("status:"));
        assert!(!text.contains("stdout:"));
        assert!(!text.contains("stderr:"));
    }

    #[test]
    fn bash_result_parser_handles_empty_stdout() {
        let empty = parse_bash_result("status: 0\nstdout:\nstderr:\n");
        assert_eq!(empty.output, "");
        let stderr_only = parse_bash_result("status: 0\nstdout:\nstderr:\nwarning\n");
        assert_eq!(stderr_only.output, "warning");
    }

    #[test]
    fn wrapping_respects_wide_unicode_cells() {
        let wrapped = wrap_line(line("123界界"), 5);
        assert_eq!(wrapped.len(), 2);
        for line in wrapped {
            let width: usize = line.iter().map(|span| display_width(&span.text)).sum();
            assert!(width <= 5);
        }
    }

    #[test]
    fn sanitization_removes_terminal_control_sequences() {
        assert_eq!(sanitize("ok\x1b[31mred\x1b[0m\tend"), "okred    end");
    }

    #[test]
    fn bash_output_updates_a_dark_gray_card_with_white_text_in_place() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut ui = Ui::new(&mut stdout, &mut stderr, true, 80);
            ui.handle(UiEvent::ToolCall {
                name: "bash".into(),
                internal_call_id: "1".into(),
                args: r#"{"command":"printf hello","timeout_seconds":5}"#.into(),
                edit_snapshot: None,
            })
            .unwrap();
            ui.handle(UiEvent::BashOutput {
                stream: BashStream::Stdout,
                bytes: b"hello".to_vec(),
            })
            .unwrap();
            ui.handle(UiEvent::ToolResult {
                name: "bash".into(),
                internal_call_id: "1".into(),
                args: r#"{"command":"printf hello","timeout_seconds":5}"#.into(),
                result: "status: 0\nstdout:\nhello\nstderr:\n".into(),
                outcome: Outcome::Success,
            })
            .unwrap();
            ui.finish(None).unwrap();
        }

        assert!(stdout.is_empty());
        let rendered = String::from_utf8(stderr).unwrap();
        assert!(rendered.contains("\x1b[48;2;48;48;48m"));
        assert!(rendered.contains("\x1b[38;2;255;255;255m"));
        assert!(rendered.contains("running; timeout 5s"));
        assert!(rendered.contains("hello"));
        assert!(rendered.contains("\x1b[3A"));
        assert!(rendered.contains("\x1b[48;2;40;50;40m"));
        assert!(!rendered.contains("Working...") || rendered.ends_with("\r\x1b[2K"));
    }

    #[test]
    fn non_tty_ignores_intermediate_bash_output() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
        ui.handle(UiEvent::ToolCall {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: r#"{"command":"printf hello"}"#.into(),
            edit_snapshot: None,
        })
        .unwrap();
        ui.handle(UiEvent::BashOutput {
            stream: BashStream::Stdout,
            bytes: b"hello".to_vec(),
        })
        .unwrap();
        ui.handle(UiEvent::ToolResult {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: r#"{"command":"printf hello"}"#.into(),
            result: "status: 0\nstdout:\nhello\nstderr:\n".into(),
            outcome: Outcome::Success,
        })
        .unwrap();
        ui.finish(None).unwrap();
        drop(ui);
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "bash $ printf hello: success\n"
        );
    }

    #[test]
    fn warnings_are_written_to_stderr() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
        ui.handle(UiEvent::Warning("sandbox cleanup failed".into()))
            .unwrap();
        ui.finish(None).unwrap();
        drop(ui);
        assert!(stdout.is_empty());
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "warning: sandbox cleanup failed\n"
        );
    }
}
