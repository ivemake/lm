use std::{
    collections::HashMap,
    io::{self, Write},
};

use crossterm::{
    cursor::{Hide, Show},
    queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};

use crate::{
    event::{BashReport, BashStream, EditSnapshot, Outcome, ProgressEvent},
    ui_layout::*,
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

const BRAILLE: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

pub use crate::ui_driver::{drive, drive_with_ui, drive_with_ui_control};

#[derive(Debug)]
pub(crate) struct ActiveBash {
    pub(crate) internal_call_id: String,
    pub(crate) args: String,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    rendered_rows: usize,
}

/// Stateful renderer. It deliberately uses ordinary stdout/stderr and never
/// enters an alternate screen or terminal raw mode.
pub struct Ui<O: Write, E: Write> {
    stdout: O,
    stderr: E,
    stderr_is_tty: bool,
    /// `Some` enables terminal Markdown and buffers the current model turn.
    pending_markdown: Option<String>,
    width: usize,
    spinner_visible: bool,
    spinner_frame: usize,
    /// Rows occupied by the current retry notice; zero for redirected output.
    retry_rows: Option<usize>,
    reuse_cleared_spinner_line: bool,
    has_visible_event: bool,
    turn_had_text: bool,
    stdout_ends_with_newline: bool,
    pending_edits: HashMap<String, EditSnapshot>,
    active_edit_call: Option<String>,
    active_bash: Option<ActiveBash>,
    pending_bash_report: Option<BashReport>,
    finished: bool,
    redraw_active: bool,
    redraw_restore_pending: bool,
}

/// Ends the synchronized update and restores visibility, including during unwinding.
struct Redraw<'a, O: Write, E: Write> {
    ui: &'a mut Ui<O, E>,
}

impl<O: Write, E: Write> Drop for Redraw<'_, O, E> {
    fn drop(&mut self) {
        self.ui.redraw_active = false;
        let _ = self.ui.restore_terminal();
    }
}

impl<O: Write, E: Write> Ui<O, E> {
    pub fn new(stdout: O, stderr: E, stderr_is_tty: bool, width: usize) -> Self {
        Self::with_markdown(stdout, stderr, stderr_is_tty, false, width)
    }

    /// Construct a UI that renders assistant Markdown on an interactive stdout.
    pub(crate) fn with_markdown(
        stdout: O,
        stderr: E,
        stderr_is_tty: bool,
        markdown_output: bool,
        width: usize,
    ) -> Self {
        Self {
            stdout,
            stderr,
            stderr_is_tty,
            pending_markdown: markdown_output.then(String::new),
            width: width.max(12),
            spinner_visible: false,
            spinner_frame: 0,
            retry_rows: None,
            reuse_cleared_spinner_line: false,
            has_visible_event: false,
            turn_had_text: false,
            stdout_ends_with_newline: true,
            pending_edits: HashMap::new(),
            active_edit_call: None,
            active_bash: None,
            pending_bash_report: None,
            finished: false,
            redraw_active: false,
            redraw_restore_pending: false,
        }
    }

    /// Only the outermost redraw synchronizes output and controls visibility.
    /// Keep restoration pending until both commands and the flush succeed.
    fn redraw(&mut self, draw: impl FnOnce(&mut Self) -> io::Result<()>) -> io::Result<()> {
        if !self.stderr_is_tty || self.redraw_active {
            return draw(self);
        }
        self.redraw_active = true;
        self.redraw_restore_pending = true;
        let guard = Redraw { ui: self };
        let result =
            queue!(guard.ui.stderr, BeginSynchronizedUpdate, Hide).and_then(|()| draw(guard.ui));
        let restored = guard.ui.restore_terminal();
        // Prefer the drawing error, but report restoration failures on success.
        result.and(restored)
    }

    fn restore_terminal(&mut self) -> io::Result<()> {
        if self.redraw_restore_pending {
            // Do not short-circuit: ending synchronization and flushing must be
            // attempted even when restoring cursor visibility fails.
            let show = queue!(self.stderr, Show);
            let end = queue!(self.stderr, EndSynchronizedUpdate);
            let flush = self.stderr.flush();
            show.and(end).and(flush)?;
            self.redraw_restore_pending = false;
        }
        Ok(())
    }

    pub fn handle(&mut self, event: UiEvent) -> io::Result<()> {
        // Once other output arrives, leave the last retry notice in the transcript.
        // A later retry sequence must never overwrite intervening output.
        if !matches!(&event, UiEvent::LlmRequestRetry { .. }) {
            self.retry_rows = None;
        }
        match event {
            UiEvent::CompletionCall => self.redraw(|ui| {
                ui.abandon_active_bash()?;
                ui.finish_streamed_turn()?;
                ui.turn_had_text = false;
                ui.stdout_ends_with_newline = true;
                ui.start_spinner()
            })?,
            UiEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    self.abandon_active_bash()?;
                    self.stop_spinner()?;
                    if let Some(markdown) = &mut self.pending_markdown {
                        markdown.push_str(&delta);
                    } else {
                        self.stdout.write_all(delta.as_bytes())?;
                        self.stdout.flush()?;
                        self.stdout_ends_with_newline = delta.ends_with('\n');
                    }
                    self.turn_had_text = true;
                }
            }
            UiEvent::ModelTurnFinished => self.finish_streamed_turn()?,
            UiEvent::ToolCall {
                name,
                internal_call_id,
                args,
                edit_snapshot,
            } => {
                if name == "edit" {
                    self.active_edit_call = Some(internal_call_id.clone());
                    if let Some(snapshot) = edit_snapshot {
                        self.pending_edits
                            .insert(internal_call_id.clone(), snapshot);
                    }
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
            } => self.redraw(|ui| {
                ui.stop_spinner()?;
                let snapshot = ui.pending_edits.remove(&internal_call_id);
                if name == "edit" {
                    ui.active_edit_call = None;
                }
                let bash_report = (name == "bash")
                    .then(|| ui.pending_bash_report.take())
                    .flatten();
                if name == "bash"
                    && ui.stderr_is_tty
                    && ui
                        .active_bash
                        .as_ref()
                        .is_some_and(|active| active.internal_call_id == internal_call_id)
                {
                    ui.finish_bash(&result, &outcome, bash_report.as_ref())?;
                } else {
                    ui.abandon_active_bash()?;
                    ui.render_tool(
                        &name,
                        &args,
                        &result,
                        &outcome,
                        snapshot.as_ref(),
                        bash_report.as_ref(),
                    )?;
                }
                ui.start_spinner()
            })?,
            UiEvent::EditPreview(snapshot) => {
                if let Some(call_id) = self.active_edit_call.take() {
                    self.pending_edits.insert(call_id, snapshot);
                }
            }
            UiEvent::BashFinished(report) => {
                self.pending_bash_report = Some(report);
            }
            UiEvent::BashOutput { stream, bytes } => {
                if self.stderr_is_tty {
                    self.append_bash_output(stream, &bytes)?;
                }
            }
            UiEvent::InvalidToolCall { name, args } => self.redraw(|ui| {
                ui.abandon_active_bash()?;
                ui.stop_spinner()?;
                let raw_args = args.unwrap_or_else(|| "<arguments unavailable>".to_owned());
                ui.render_tool(
                    &name,
                    &raw_args,
                    "model requested an unknown or invalid tool",
                    &Outcome::Failure {
                        kind: "invalid_tool_call".to_owned(),
                        message: "model requested an unknown or invalid tool".to_owned(),
                    },
                    None,
                    None,
                )?;
                ui.start_spinner()
            })?,
            UiEvent::AuthDeviceCode { url, code } => self.redraw(|ui| {
                ui.abandon_active_bash()?;
                ui.stop_spinner()?;
                ui.begin_visible_event()?;
                writeln!(ui.stderr, "Open {url} and enter code: {code}")?;
                if !ui.stderr_is_tty {
                    ui.stderr.flush()?;
                }
                Ok(())
            })?,
            UiEvent::AuthWaiting => self.redraw(|ui| {
                writeln!(ui.stderr, "Waiting for authorization...")?;
                if !ui.stderr_is_tty {
                    ui.stderr.flush()?;
                }
                Ok(())
            })?,
            UiEvent::LlmRequestRetry {
                attempt,
                delay,
                reason,
            } => {
                self.render_retry(&format!(
                    "LLM request failed: {}. Retrying in {}s (retry #{attempt})…",
                    sanitize(&reason),
                    delay.as_secs()
                ))?;
            }
            UiEvent::Warning(message) => self.redraw(|ui| {
                ui.abandon_active_bash()?;
                ui.stop_spinner()?;
                ui.begin_visible_event()?;
                writeln!(ui.stderr, "warning: {}", sanitize(&message))?;
                if !ui.stderr_is_tty {
                    ui.stderr.flush()?;
                }
                Ok(())
            })?,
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
        self.restore_terminal()?;
        self.abandon_active_bash()?;
        self.stop_spinner()?;
        self.finish_streamed_turn()?;
        if !self.turn_had_text
            && let Some(text) = output
            && !text.is_empty()
        {
            self.write_complete_response(text.trim_end_matches('\n'))?;
        }
        self.finished = true;
        Ok(())
    }

    fn write_complete_response(&mut self, text: &str) -> io::Result<()> {
        if self.pending_markdown.is_some() {
            crate::ui_markdown::write(&mut self.stdout, text, self.width)?;
        } else {
            writeln!(self.stdout, "{text}")?;
        }
        self.stdout.flush()
    }

    fn render_retry(&mut self, message: &str) -> io::Result<()> {
        self.finish_streamed_turn()?;
        if !self.stderr_is_tty {
            // Logs cannot replace earlier output. Emit one notice per sequence,
            // without carriage returns or terminal escape codes.
            if self.retry_rows.is_none() {
                writeln!(self.stderr, "{message}")?;
                self.stderr.flush()?;
                self.retry_rows = Some(0);
            }
            return Ok(());
        }

        self.redraw(|ui| {
            ui.stop_spinner()?;
            // Keep the cursor immediately below the notice, with no separate spinner
            // row. Explicit wrapping leaves a spare column to avoid terminal autowrap.
            let lines = wrap_line(line(message), ui.width.saturating_sub(1).max(1));
            let old_rows = ui.retry_rows.unwrap_or(0);
            if old_rows > 0 {
                write!(ui.stderr, "\x1b[{old_rows}A")?;
            } else {
                ui.begin_visible_event()?;
            }
            for index in 0..old_rows.max(lines.len()) {
                ui.stderr.write_all(b"\r\x1b[2K")?;
                if let Some(line) = lines.get(index) {
                    for span in line {
                        ui.stderr.write_all(span.text.as_bytes())?;
                    }
                }
                ui.stderr.write_all(b"\r\n")?;
            }
            if old_rows > lines.len() {
                write!(ui.stderr, "\x1b[{}A", old_rows - lines.len())?;
            }
            ui.retry_rows = Some(lines.len());
            Ok(())
        })
    }

    fn finish_streamed_turn(&mut self) -> io::Result<()> {
        if let Some(markdown) = &mut self.pending_markdown
            && !markdown.is_empty()
        {
            crate::ui_markdown::write(&mut self.stdout, markdown, self.width)?;
            self.stdout.flush()?;
            markdown.clear();
            self.stdout_ends_with_newline = true;
        }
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
        self.redraw(|ui| {
            ui.begin_visible_event()?;
            ui.spinner_visible = true;
            ui.draw_spinner()
        })
    }

    fn begin_visible_event(&mut self) -> io::Result<()> {
        if self.stderr_is_tty {
            if self.reuse_cleared_spinner_line {
                self.reuse_cleared_spinner_line = false;
            } else if self.has_visible_event {
                self.stderr.write_all(b"\r\n")?;
            }
            self.has_visible_event = true;
        }
        Ok(())
    }

    fn draw_spinner(&mut self) -> io::Result<()> {
        self.redraw(|ui| {
            write!(
                ui.stderr,
                "\r\x1b[2K{} Working...",
                BRAILLE[ui.spinner_frame]
            )?;
            Ok(())
        })
    }

    fn stop_spinner(&mut self) -> io::Result<()> {
        if self.spinner_visible && self.stderr_is_tty {
            self.redraw(|ui| ui.stderr.write_all(b"\r\x1b[2K"))?;
            self.reuse_cleared_spinner_line = true;
        }
        self.spinner_visible = false;
        Ok(())
    }

    fn start_bash(&mut self, internal_call_id: String, args: String) -> io::Result<()> {
        self.redraw(|ui| {
            ui.abandon_active_bash()?;
            ui.stop_spinner()?;
            ui.finish_streamed_turn()?;
            ui.begin_visible_event()?;
            let card = running_bash_card(&args, &[], &[], ui.width);
            ui.write_card(&card, RUNNING_BACKGROUND, RUNNING_FOREGROUND)?;
            ui.active_bash = Some(ActiveBash {
                internal_call_id,
                args,
                stdout: Vec::new(),
                stderr: Vec::new(),
                rendered_rows: card.len(),
            });
            Ok(())
        })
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

    fn finish_bash(
        &mut self,
        result: &str,
        outcome: &Outcome,
        report: Option<&BashReport>,
    ) -> io::Result<()> {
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
            report,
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
        let card = tool_card(
            "bash",
            &active.args,
            &result,
            &outcome,
            None,
            None,
            self.width,
        );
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
        self.redraw(|ui| {
            if old_rows > 0 {
                write!(ui.stderr, "\x1b[{old_rows}A")?;
            }
            let rows = old_rows.max(card.len());
            for index in 0..rows {
                ui.stderr.write_all(b"\r\x1b[2K")?;
                if let Some(line) = card.get(index) {
                    ui.write_card_line(line, background, foreground)?;
                }
                ui.stderr.write_all(b"\n")?;
            }
            if old_rows > card.len() {
                write!(ui.stderr, "\x1b[{}A", old_rows - card.len())?;
            }
            Ok(())
        })
    }

    fn write_card(
        &mut self,
        card: &[Line],
        background: Color,
        foreground: Color,
    ) -> io::Result<()> {
        self.redraw(|ui| {
            for line in card {
                ui.write_card_line(line, background, foreground)?;
                ui.stderr.write_all(b"\n")?;
            }
            Ok(())
        })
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
        bash_report: Option<&BashReport>,
    ) -> io::Result<()> {
        if !self.stderr_is_tty {
            writeln!(
                self.stderr,
                "{}",
                plain_summary(name, args, result, outcome, bash_report)
            )?;
            return self.stderr.flush();
        }

        let card = tool_card(name, args, result, outcome, edit, bash_report, self.width);
        let background = if outcome.succeeded() {
            SUCCESS_BACKGROUND
        } else {
            FAILURE_BACKGROUND
        };
        self.redraw(|ui| {
            ui.begin_visible_event()?;
            ui.write_card(&card, background, CARD_FOREGROUND)
        })
    }
}

impl<O: Write, E: Write> Drop for Ui<O, E> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.stop_spinner();
        }
        let _ = self.restore_terminal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn strip_ansi(value: &[u8]) -> String {
        sanitize(&String::from_utf8_lossy(value))
    }

    #[derive(Default)]
    struct FaultWriter {
        bytes: Vec<u8>,
        fail_at: Option<usize>,
        flush_failures: usize,
        flushes: usize,
    }

    impl Write for FaultWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_at.is_some_and(|at| self.bytes.len() >= at) {
                self.fail_at = None;
                return Err(io::Error::other("draw failed"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.flush_failures > 0 {
                self.flush_failures -= 1;
                return Err(io::Error::other("flush failed"));
            }
            Ok(())
        }
    }

    fn assert_synchronized_frame(bytes: &[u8]) {
        let output = String::from_utf8_lossy(bytes);
        assert!(output.starts_with("\x1b[?2026h\x1b[?25l"), "{output:?}");
        assert!(output.ends_with("\x1b[?25h\x1b[?2026l"), "{output:?}");
        for command in ["\x1b[?2026h", "\x1b[?25l", "\x1b[?25h", "\x1b[?2026l"] {
            assert_eq!(output.matches(command).count(), 1, "{output:?}");
        }
    }

    #[test]
    fn synchronized_frames_initial_cards_and_growing_and_shrinking_replacements() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 20);
        let card = vec![line("one"), line("two")];
        ui.write_card(&card, RUNNING_BACKGROUND, RUNNING_FOREGROUND)
            .unwrap();
        assert_synchronized_frame(&ui.stderr);
        for (old_rows, new_rows) in [(2, 1), (1, 2)] {
            ui.stderr.clear();
            ui.replace_card(
                old_rows,
                &card[..new_rows],
                SUCCESS_BACKGROUND,
                CARD_FOREGROUND,
            )
            .unwrap();
            assert_synchronized_frame(&ui.stderr);
            let output = String::from_utf8_lossy(&ui.stderr);
            assert!(output.starts_with(&format!("\x1b[?2026h\x1b[?25l\x1b[{old_rows}A")));
            assert_eq!(output.matches("\r\x1b[2K").count(), 2);
            if new_rows < old_rows {
                assert!(output.ends_with("\x1b[1A\x1b[?25h\x1b[?2026l"));
            }
        }
        assert!(ui.stdout.is_empty());
    }

    #[test]
    fn synchronized_frames_spinner_start_tick_and_clear() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.start_spinner().unwrap();
        assert_synchronized_frame(&ui.stderr);
        ui.stderr.clear();
        ui.tick().unwrap();
        assert_synchronized_frame(&ui.stderr);
        ui.stderr.clear();
        ui.stop_spinner().unwrap();
        assert_eq!(
            ui.stderr,
            b"\x1b[?2026h\x1b[?25l\r\x1b[2K\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn nested_redraw_restores_only_after_outer_drawing_and_flushes_once() {
        let mut ui = Ui::new(Vec::new(), FaultWriter::default(), true, 80);
        ui.redraw(|ui| {
            ui.redraw(|ui| ui.stderr.write_all(b"inner"))?;
            ui.stderr.write_all(b"outer")
        })
        .unwrap();
        assert_eq!(
            ui.stderr.bytes,
            b"\x1b[?2026h\x1b[?25linnerouter\x1b[?25h\x1b[?2026l"
        );
        assert_eq!(ui.stderr.flushes, 1);
    }

    #[test]
    fn compound_transitions_are_single_synchronized_frames() {
        let events = [
            UiEvent::ToolCall {
                name: "bash".into(),
                internal_call_id: "bash-1".into(),
                args: r#"{"command":"echo hello"}"#.into(),
                edit_snapshot: None,
            },
            UiEvent::BashOutput {
                stream: BashStream::Stdout,
                bytes: b"hello\n".to_vec(),
            },
            UiEvent::ToolResult {
                name: "bash".into(),
                internal_call_id: "bash-1".into(),
                args: r#"{"command":"echo hello"}"#.into(),
                result: "status: 0\nstdout:\nhello\nstderr:\n".into(),
                outcome: Outcome::Success,
            },
            UiEvent::ToolResult {
                name: "read".into(),
                internal_call_id: "read-1".into(),
                args: r#"{"path":"README.md"}"#.into(),
                result: "contents".into(),
                outcome: Outcome::Success,
            },
            UiEvent::InvalidToolCall {
                name: "unknown".into(),
                args: None,
            },
            UiEvent::LlmRequestRetry {
                attempt: 1,
                delay: std::time::Duration::from_secs(1),
                reason: "temporary failure".into(),
            },
            UiEvent::LlmRequestRetry {
                attempt: 2,
                delay: std::time::Duration::from_secs(2),
                reason: "temporary failure".into(),
            },
            UiEvent::Warning("warning".into()),
            UiEvent::AuthDeviceCode {
                url: "https://example.com".into(),
                code: "1234".into(),
            },
            UiEvent::AuthWaiting,
            UiEvent::CompletionCall,
        ];
        for tty in [false, true] {
            let mut ui = Ui::new(Vec::new(), FaultWriter::default(), tty, 40);
            ui.start_spinner().unwrap();
            for event in &events {
                ui.stderr.bytes.clear();
                ui.stderr.flushes = 0;
                ui.handle(event.clone()).unwrap();
                if tty {
                    assert_synchronized_frame(&ui.stderr.bytes);
                    assert_eq!(ui.stderr.flushes, 1, "{event:?}");
                } else {
                    assert!(!ui.stderr.bytes.contains(&b'\x1b'), "{event:?}");
                }
                assert!(ui.stdout.is_empty());
            }
        }
    }

    #[test]
    fn initial_spacing_is_inside_the_synchronized_frame() {
        let mut ui = Ui::new(Vec::new(), FaultWriter::default(), true, 40);
        ui.has_visible_event = true;
        ui.start_spinner().unwrap();
        assert_synchronized_frame(&ui.stderr.bytes);
        assert!(ui.stderr.bytes.starts_with(b"\x1b[?2026h\x1b[?25l\r\n"));
        assert_eq!(ui.stderr.flushes, 1);
    }

    #[test]
    fn metadata_and_idle_ticks_do_not_open_synchronized_updates() {
        let mut ui = Ui::new(Vec::new(), FaultWriter::default(), true, 40);
        ui.handle(UiEvent::EditPreview(
            EditSnapshot::from_edit("old", "old", "new").unwrap(),
        ))
        .unwrap();
        ui.handle(UiEvent::BashFinished(BashReport {
            status: crate::event::BashStatus::Exited(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        }))
        .unwrap();
        ui.handle(UiEvent::TextDelta(String::new())).unwrap();
        ui.handle(UiEvent::ModelTurnFinished).unwrap();
        ui.tick().unwrap();
        ui.finish(None).unwrap();
        assert!(ui.stderr.bytes.is_empty());
        assert_eq!(ui.stderr.flushes, 0);
    }

    #[test]
    fn restoration_attempts_both_commands_and_flush_even_after_write_failure() {
        for (fail_at, expected) in [
            (0, b"\x1b[?2026l".as_slice()),
            (b"\x1b[?25h".len(), b"\x1b[?25h".as_slice()),
        ] {
            let writer = FaultWriter {
                fail_at: Some(fail_at),
                ..Default::default()
            };
            let mut ui = Ui::new(Vec::new(), writer, true, 80);
            ui.redraw_restore_pending = true;
            let error = ui.restore_terminal().unwrap_err();
            assert_eq!(error.to_string(), "draw failed");
            assert_eq!(ui.stderr.bytes, expected);
            assert_eq!(ui.stderr.flushes, 1);
            assert!(ui.redraw_restore_pending);

            ui.restore_terminal().unwrap();
            assert!(ui.stderr.bytes.ends_with(b"\x1b[?25h\x1b[?2026l"));
            assert_eq!(ui.stderr.flushes, 2);
            assert!(!ui.redraw_restore_pending);
        }
    }

    #[test]
    fn redirected_redraw_does_not_control_terminal() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), false, 80);
        ui.redraw(|ui| ui.stderr.write_all(b"plain")).unwrap();
        ui.finish(None).unwrap();
        assert_eq!(ui.stderr, b"plain");
    }

    #[test]
    fn write_errors_restore_terminal_before_returning_and_preserve_original_error() {
        // Fail while beginning synchronization, hiding, or at the first draw write. Also fail the
        // first restoration flush to check that the draw error takes priority.
        for fail_at in [0, b"\x1b[?2026h".len(), b"\x1b[?2026h\x1b[?25l".len()] {
            let writer = FaultWriter {
                fail_at: Some(fail_at),
                flush_failures: 1,
                ..Default::default()
            };
            let mut ui = Ui::new(Vec::new(), writer, true, 80);
            let error = ui.draw_spinner().unwrap_err();
            assert_eq!(error.to_string(), "draw failed");
            assert!(ui.stderr.bytes.ends_with(b"\x1b[?25h\x1b[?2026l"));
            assert!(!ui.redraw_restore_pending);
            assert!(!ui.redraw_active);
            assert_eq!(ui.stderr.flushes, 2);
        }
    }

    #[test]
    fn finish_and_drop_retry_failed_terminal_restoration() {
        for finish in [false, true] {
            let mut writer = FaultWriter {
                // Explicit restoration and the redraw guard both fail; the
                // next attempt by finish or Ui::drop must succeed.
                flush_failures: 2,
                ..Default::default()
            };
            {
                let mut ui = Ui::new(Vec::new(), &mut writer, true, 80);
                let error = ui.draw_spinner().unwrap_err();
                assert_eq!(error.to_string(), "flush failed");
                assert!(ui.redraw_restore_pending);
                if finish {
                    ui.finish(None).unwrap();
                    assert!(!ui.redraw_restore_pending);
                }
            }
            assert_eq!(writer.flushes, 3);
            assert!(writer.bytes.ends_with(b"\x1b[?25h\x1b[?2026l"));
        }
    }

    #[test]
    fn panic_unwinding_restores_terminal_and_allows_subsequent_redraws() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = ui.redraw(|ui| {
                ui.stderr.write_all(b"partial")?;
                panic!("draw panicked");
            });
        }));
        assert!(result.is_err());
        assert_eq!(
            ui.stderr,
            b"\x1b[?2026h\x1b[?25lpartial\x1b[?25h\x1b[?2026l"
        );
        assert!(!ui.redraw_restore_pending);
        assert!(!ui.redraw_active);
        ui.stderr.clear();
        ui.draw_spinner().unwrap();
        assert_synchronized_frame(&ui.stderr);
    }

    #[test]
    fn terminal_markdown_is_buffered_and_rendered_once_per_turn() {
        let mut ui = Ui::with_markdown(Vec::new(), Vec::new(), false, true, 80);
        ui.handle(UiEvent::CompletionCall).unwrap();
        ui.handle(UiEvent::TextDelta("# Ti".into())).unwrap();
        ui.handle(UiEvent::TextDelta("tle".into())).unwrap();
        assert!(ui.stdout.is_empty());

        ui.handle(UiEvent::ModelTurnFinished).unwrap();
        assert_eq!(strip_ansi(&ui.stdout), "Title\n");
        let rendered_len = ui.stdout.len();

        ui.finish(Some("# Title")).unwrap();
        assert_eq!(ui.stdout.len(), rendered_len);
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
        assert!(rendered.ends_with("\r\x1b[2K\x1b[?25h\x1b[?2026l"));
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
    fn bash_card_uses_structured_report_instead_of_display_text() {
        let report = BashReport {
            status: crate::event::BashStatus::Exited(7),
            stdout: b"typed output".to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let card = tool_card(
            "bash",
            r#"{"command":"false"}"#,
            "wording that cannot be parsed",
            &Outcome::Failure {
                kind: "tool_error".into(),
                message: String::new(),
            },
            None,
            Some(&report),
            80,
        );
        let text = card
            .iter()
            .flat_map(|line| line.iter())
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert!(text.contains("typed output"));
        assert!(text.contains("Command exited with code 7"));
        assert!(!text.contains("wording that cannot be parsed"));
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
        assert!(
            !rendered.contains("Working...") || rendered.ends_with("\r\x1b[2K\x1b[?25h\x1b[?2026l")
        );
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
    fn retry_notices_are_visible_without_contaminating_stdout() {
        for tty in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut ui = Ui::new(&mut stdout, &mut stderr, tty, 80);
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::LlmRequestRetry {
                attempt: 3,
                delay: std::time::Duration::from_secs(4),
                reason: "HTTP request failed".into(),
            })
            .unwrap();
            ui.finish(None).unwrap();
            drop(ui);
            assert!(stdout.is_empty());
            let stderr = String::from_utf8(stderr).unwrap();
            assert!(
                stderr.contains(
                    "LLM request failed: HTTP request failed. Retrying in 4s (retry #3)…"
                )
            );
            if !tty {
                assert!(!stderr.contains('\u{1b}'));
            }
        }
    }

    #[test]
    fn consecutive_retries_replace_the_notice_and_do_not_restart_the_spinner() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 100);
        ui.handle(UiEvent::CompletionCall).unwrap();
        for attempt in 1..=3 {
            let start = ui.stderr.len();
            ui.handle(UiEvent::LlmRequestRetry {
                attempt,
                delay: std::time::Duration::from_secs(1 << (attempt - 1)),
                reason: "HTTP request failed".into(),
            })
            .unwrap();
            assert_eq!(ui.retry_rows, Some(1));
            assert!(!ui.spinner_visible);
            let update = String::from_utf8_lossy(&ui.stderr[start..]);
            if attempt > 1 {
                assert!(update.starts_with("\x1b[?2026h\x1b[?25l\x1b[1A\r\x1b[2K"));
            }
            assert!(update.contains(&format!("retry #{attempt}")));
            assert_eq!(update.matches("\r\n").count(), 1);
            let before_tick = ui.stderr.len();
            ui.tick().unwrap();
            assert_eq!(ui.stderr.len(), before_tick);
        }
        ui.finish(Some("done")).unwrap();
        assert_eq!(ui.stdout, b"done\n");
    }

    #[test]
    fn retry_updates_clear_old_wrapped_rows_when_the_notice_shrinks() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 12);
        ui.render_retry("界界界界界界界界界界界界").unwrap();
        assert_eq!(ui.retry_rows, Some(3));
        let start = ui.stderr.len();
        ui.render_retry("short").unwrap();
        assert_eq!(ui.retry_rows, Some(1));
        assert_eq!(
            &ui.stderr[start..],
            b"\x1b[?2026h\x1b[?25l\x1b[3A\r\x1b[2Kshort\r\n\r\x1b[2K\r\n\r\x1b[2K\r\n\x1b[2A\x1b[?25h\x1b[?2026l"
        );
        let start = ui.stderr.len();
        ui.render_retry("123456789012345").unwrap();
        assert_eq!(ui.retry_rows, Some(2));
        assert_eq!(
            &ui.stderr[start..],
            b"\x1b[?2026h\x1b[?25l\x1b[1A\r\x1b[2K12345678901\r\n\r\x1b[2K2345\r\n\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn intervening_output_starts_a_new_retry_notice() {
        for event in [
            UiEvent::TextDelta("answer".into()),
            UiEvent::ModelTurnFinished,
            UiEvent::Warning("interrupted".into()),
            UiEvent::CompletionCall,
        ] {
            let mut ui = Ui::new(Vec::new(), Vec::new(), true, 100);
            ui.render_retry("first retry sequence").unwrap();
            ui.handle(event).unwrap();
            assert_eq!(ui.retry_rows, None);
            let start = ui.stderr.len();
            ui.render_retry("new retry sequence").unwrap();
            let update = String::from_utf8_lossy(&ui.stderr[start..]);
            assert!(!update.contains("[1A"));
            assert!(update.contains("new retry sequence"));
        }
    }

    #[test]
    fn redirected_output_emits_only_one_notice_per_retry_sequence() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), false, 80);
        ui.render_retry("first retry").unwrap();
        ui.render_retry("second retry").unwrap();
        ui.tick().unwrap();
        assert_eq!(ui.stderr, b"first retry\n");
        ui.handle(UiEvent::ModelTurnFinished).unwrap();
        ui.render_retry("new sequence").unwrap();
        ui.finish(None).unwrap();
        assert_eq!(ui.stderr, b"first retry\nnew sequence\n");
        assert!(ui.stdout.is_empty());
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
