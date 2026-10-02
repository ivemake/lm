use std::io::{self, Write};

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    },
};

use crate::{
    event::{
        BashReport, BashStatus, BashStream, EditSnapshot, Outcome, ProgressEvent, ToolCallUpdate,
    },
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

fn common_prefix_len<T: PartialEq>(old: &[T], new: &[T]) -> usize {
    old.iter()
        .zip(new)
        .take_while(|(old, new)| old == new)
        .count()
}

fn render_prose(prose: &str, width: usize) -> Vec<Line> {
    let mut lines: Vec<_> = text_lines(prose)
        .into_iter()
        .flat_map(|line| wrap_line(line, width.saturating_sub(1).max(1)))
        .collect();
    let is_blank = |line: &Line| line.iter().all(|span| span.text.trim().is_empty());
    let start = lines.iter().position(|line| !is_blank(line));
    let end = lines.iter().rposition(|line| !is_blank(line));
    match (start, end) {
        (Some(start), Some(end)) => lines.drain(start..=end).collect(),
        _ => Vec::new(),
    }
}

pub use crate::ui_driver::{drive, drive_with_ui, drive_with_ui_control};

#[derive(Debug)]
struct ActiveTool {
    internal_call_id: String,
    name: String,
    args: String,
    arguments_buffer: String,
    state: ActiveToolState,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    edit: Option<EditSnapshot>,
    bash_report: Option<BashReport>,
}

#[derive(Debug)]
enum ActiveToolState {
    InProgress,
    Executing,
    Unfinished,
    Finished { result: String, outcome: Outcome },
}

struct RenderedCard {
    lines: Vec<Line>,
    background: Color,
    foreground: Color,
}

#[derive(Clone, PartialEq, Eq)]
enum RenderedRow {
    Plain(Line),
    Card {
        line: Line,
        background: Color,
        foreground: Color,
    },
}

enum ActiveItem {
    Tool(Box<ActiveTool>),
    Prose(String),
}

impl ActiveTool {
    fn new(internal_call_id: String) -> Self {
        Self {
            internal_call_id,
            name: "tool".into(),
            args: String::new(),
            arguments_buffer: String::new(),
            state: ActiveToolState::InProgress,
            stdout: Vec::new(),
            stderr: Vec::new(),
            edit: None,
            bash_report: None,
        }
    }

    fn is_executing(&self, name: &str) -> bool {
        self.name == name && matches!(self.state, ActiveToolState::Executing)
    }

    fn render(&self, width: usize) -> RenderedCard {
        match &self.state {
            ActiveToolState::InProgress | ActiveToolState::Executing => {
                let lines = if self.name == "bash"
                    && (!self.stdout.is_empty() || !self.stderr.is_empty())
                {
                    running_bash_card(&self.args, &self.stdout, &self.stderr, width)
                } else {
                    pending_tool_card(&self.name, &self.args, "in progress", width)
                };
                RenderedCard {
                    lines,
                    background: RUNNING_BACKGROUND,
                    foreground: RUNNING_FOREGROUND,
                }
            }
            ActiveToolState::Unfinished => {
                let lines = if self.name == "bash"
                    && (!self.stdout.is_empty() || !self.stderr.is_empty())
                {
                    unfinished_bash_card(&self.args, &self.stdout, &self.stderr, width)
                } else {
                    pending_tool_card(&self.name, &self.args, "unfinished", width)
                };
                RenderedCard {
                    lines,
                    background: RUNNING_BACKGROUND,
                    foreground: CARD_FOREGROUND,
                }
            }
            ActiveToolState::Finished { result, outcome } => RenderedCard {
                lines: tool_card(
                    &self.name,
                    &self.args,
                    result,
                    outcome,
                    self.edit.as_ref(),
                    self.bash_report.as_ref(),
                    width,
                ),
                background: if outcome.succeeded() {
                    SUCCESS_BACKGROUND
                } else {
                    FAILURE_BACKGROUND
                },
                foreground: CARD_FOREGROUND,
            },
        }
    }

    fn preserve_timed_out_output(&mut self) {
        let Some(report) = &mut self.bash_report else {
            return;
        };
        if !matches!(report.status, BashStatus::TimedOut { .. }) {
            return;
        }
        if report.stdout.is_empty() {
            report.stdout.clone_from(&self.stdout);
        }
        if report.stderr.is_empty() {
            report.stderr.clone_from(&self.stderr);
        }
    }
}

#[derive(Default)]
struct ActiveTranscript {
    items: Vec<ActiveItem>,
    rendered_rows: Vec<RenderedRow>,
}

impl ActiveTranscript {
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn push_prose(&mut self, delta: &str) {
        if let Some(ActiveItem::Prose(prose)) = self.items.last_mut() {
            prose.push_str(delta);
        } else {
            self.items.push(ActiveItem::Prose(delta.to_owned()));
        }
    }

    fn tools(&self) -> impl DoubleEndedIterator<Item = &ActiveTool> {
        self.items.iter().filter_map(|item| match item {
            ActiveItem::Tool(tool) => Some(tool.as_ref()),
            ActiveItem::Prose(_) => None,
        })
    }

    fn tools_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut ActiveTool> {
        self.items.iter_mut().filter_map(|item| match item {
            ActiveItem::Tool(tool) => Some(tool.as_mut()),
            ActiveItem::Prose(_) => None,
        })
    }

    fn ensure_tool(&mut self, internal_call_id: String) -> &mut ActiveTool {
        if let Some(index) = self.items.iter().position(
            |item| matches!(item, ActiveItem::Tool(tool) if tool.internal_call_id == internal_call_id),
        ) {
            let ActiveItem::Tool(tool) = &mut self.items[index] else {
                unreachable!("tool index must identify a tool")
            };
            return tool;
        }
        self.items.push(ActiveItem::Tool(Box::new(ActiveTool::new(
            internal_call_id,
        ))));
        let Some(ActiveItem::Tool(tool)) = self.items.last_mut() else {
            unreachable!("the appended item must be a tool")
        };
        tool
    }
}

/// Stateful renderer. Interactive progress is confined to an alternate screen;
/// completed responses are written to stdout after the primary screen returns.
pub struct Ui<O: Write, E: Write> {
    stdout: O,
    stderr: E,
    stderr_is_tty: bool,
    alternate_screen_active: bool,
    /// Whether completed stdout responses use terminal Markdown.
    markdown_output: bool,
    width: usize,
    spinner_visible: bool,
    spinner_frame: usize,
    /// Rows occupied by the current retry notice; zero for redirected output.
    retry_rows: Option<usize>,
    /// The cursor row can be reused without inserting another separator.
    event_row_ready: bool,
    has_visible_event: bool,
    streamed_prose: String,
    rendered_prose: Vec<Line>,
    active_transcript: ActiveTranscript,
    final_response_written: bool,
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
            alternate_screen_active: false,
            markdown_output,
            width: width.max(12),
            spinner_visible: false,
            spinner_frame: 0,
            retry_rows: None,
            event_row_ready: false,
            has_visible_event: false,
            streamed_prose: String::new(),
            rendered_prose: Vec::new(),
            active_transcript: ActiveTranscript::default(),
            final_response_written: false,
            finished: false,
            redraw_active: false,
            redraw_restore_pending: false,
        }
    }

    /// Start the transient interactive session. The active flag is set before
    /// writing so `Drop` will attempt restoration after a partial write or a
    /// failed flush.
    pub(crate) fn start(&mut self) -> io::Result<()> {
        if !self.stderr_is_tty || self.alternate_screen_active {
            return Ok(());
        }
        self.alternate_screen_active = true;
        let enter = queue!(self.stderr, EnterAlternateScreen, MoveTo(0, 0));
        let flush = self.stderr.flush();
        enter.and(flush)
    }

    /// Restore the primary screen. Restoration commands and the flush are all
    /// attempted, and failed restoration remains pending for `Drop` to retry.
    fn leave_alternate_screen(&mut self) -> io::Result<()> {
        let redraw = self.restore_terminal();
        if !self.alternate_screen_active {
            return redraw;
        }

        let show = queue!(self.stderr, Show);
        let leave = queue!(self.stderr, LeaveAlternateScreen);
        let flush = self.stderr.flush();
        let screen = show.and(leave).and(flush);
        if screen.is_ok() {
            self.alternate_screen_active = false;
            self.spinner_visible = false;
            self.retry_rows = None;
            self.event_row_ready = false;
            self.has_visible_event = false;
            self.streamed_prose.clear();
            self.rendered_prose.clear();
            self.active_transcript = ActiveTranscript::default();
        }
        redraw.and(screen)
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
                ui.finish_active_transcript(false)?;
                ui.commit_streamed_prose()?;
                ui.start_spinner()
            })?,
            UiEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    self.stop_spinner()?;
                    self.stream_prose(&delta)?;
                }
            }
            UiEvent::ToolCallDelta {
                internal_call_id,
                update,
            } => self.update_tool_delta(internal_call_id, update)?,
            UiEvent::FinalResponse(output) => self.write_final_response(&output)?,
            UiEvent::ToolCall {
                name,
                internal_call_id,
                args,
            } => self.discover_tool(name, internal_call_id, args)?,
            UiEvent::ToolExecutionStarted {
                name,
                internal_call_id,
                args,
            } => self.start_tool_execution(name, internal_call_id, args)?,
            UiEvent::ToolResult {
                name,
                internal_call_id,
                args,
                result,
                outcome,
            } => self.finish_tool(name, internal_call_id, args, result, outcome)?,
            UiEvent::EditPreview(snapshot) => {
                let updated = if let Some(tool) = self
                    .active_transcript
                    .tools_mut()
                    .find(|tool| tool.is_executing("edit"))
                {
                    tool.edit = Some(snapshot);
                    true
                } else {
                    false
                };
                if updated {
                    self.redraw_active_transcript()?;
                }
            }
            UiEvent::BashFinished(report) => {
                if let Some(tool) = self
                    .active_transcript
                    .tools_mut()
                    .find(|tool| tool.is_executing("bash"))
                {
                    tool.bash_report = Some(report);
                }
            }
            UiEvent::BashOutput { stream, bytes } => {
                self.append_active_bash_output(stream, &bytes)?;
            }
            UiEvent::InvalidToolCall { name, args } => {
                self.redraw(|ui| ui.finish_invalid_tool(name, args))?;
            }
            UiEvent::AuthDeviceCode { url, code } => self.redraw(|ui| {
                ui.finish_active_transcript(true)?;
                ui.commit_streamed_prose()?;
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
                let message = format!(
                    "LLM request failed: {}. Retrying in {}s (retry #{attempt})…",
                    sanitize(&reason),
                    delay.as_secs()
                );
                self.redraw(|ui| {
                    ui.interrupt_streamed_attempt()?;
                    ui.render_retry(&message)
                })?;
            }
            UiEvent::Warning(message) => self.redraw(|ui| {
                ui.finish_active_transcript(true)?;
                ui.commit_streamed_prose()?;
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

    /// Clear transient UI, restore the primary screen, and emit a fallback
    /// result for commands that do not produce a `FinalResponse` event.
    pub fn finish(&mut self, output: Option<&str>) -> io::Result<()> {
        let cleanup = (|| {
            self.restore_terminal()?;
            self.stop_spinner()?;
            if output.is_none() {
                self.interrupt_streamed_attempt()?;
            } else {
                self.finish_active_transcript(false)?;
                self.commit_streamed_prose()?;
            }
            Ok(())
        })();
        let leave = self.leave_alternate_screen();
        cleanup.and(leave)?;

        if !self.final_response_written
            && let Some(text) = output
            && !text.is_empty()
        {
            self.write_complete_response(text.trim_end_matches('\n'))?;
            self.final_response_written = true;
        }
        self.finished = true;
        Ok(())
    }

    fn write_complete_response(&mut self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if self.markdown_output {
            crate::ui_markdown::write(&mut self.stdout, text, self.width)?;
        } else {
            writeln!(self.stdout, "{text}")?;
        }
        self.stdout.flush()
    }

    fn replace_rows(
        &mut self,
        old_rows: usize,
        new_rows: usize,
        unchanged_rows: usize,
        mut draw_row: impl FnMut(&mut Self, usize) -> io::Result<()>,
    ) -> io::Result<()> {
        if old_rows == new_rows && unchanged_rows == new_rows {
            return Ok(());
        }
        self.redraw(|ui| {
            if old_rows == 0 {
                ui.begin_visible_event()?;
            } else if old_rows > unchanged_rows {
                write!(ui.stderr, "\x1b[{}A", old_rows - unchanged_rows)?;
            }
            for index in unchanged_rows..old_rows.max(new_rows) {
                ui.stderr.write_all(b"\r\x1b[2K")?;
                if index < new_rows {
                    draw_row(ui, index)?;
                }
                ui.stderr.write_all(b"\n")?;
            }
            if old_rows > new_rows {
                write!(ui.stderr, "\x1b[{}A", old_rows - new_rows)?;
            }
            Ok(())
        })
    }

    fn stream_prose(&mut self, delta: &str) -> io::Result<()> {
        self.retry_rows = None;
        if !self.stderr_is_tty {
            self.streamed_prose.push_str(delta);
            self.stderr.write_all(delta.as_bytes())?;
            self.stderr.flush()?;
            return Ok(());
        }
        if !self.active_transcript.is_empty() {
            self.active_transcript.push_prose(delta);
            return self.redraw_active_transcript();
        }
        self.streamed_prose.push_str(delta);
        let lines = render_prose(&self.streamed_prose, self.width);
        let old_rows = self.rendered_prose.len();
        let unchanged_rows = common_prefix_len(&self.rendered_prose, &lines);
        self.replace_rows(old_rows, lines.len(), unchanged_rows, |ui, index| {
            ui.write_plain_line(&lines[index])
        })?;
        self.rendered_prose = lines;
        Ok(())
    }

    fn commit_streamed_prose(&mut self) -> io::Result<()> {
        if !self.stderr_is_tty
            && !self.streamed_prose.is_empty()
            && !self.streamed_prose.ends_with('\n')
        {
            self.stderr.write_all(b"\n")?;
            self.stderr.flush()?;
        }
        self.streamed_prose.clear();
        self.rendered_prose.clear();
        Ok(())
    }

    fn update_tool_delta(
        &mut self,
        internal_call_id: String,
        update: ToolCallUpdate,
    ) -> io::Result<()> {
        self.stop_spinner()?;
        if self.active_transcript.is_empty() {
            self.commit_streamed_prose()?;
        }
        let tool = self.ensure_active_tool(internal_call_id);
        match update {
            ToolCallUpdate::Name(name) => {
                // Rig exposes the latest complete non-empty name, rather than
                // an append-only fragment.
                if !name.is_empty() {
                    tool.name = name;
                }
            }
            ToolCallUpdate::Arguments(delta) => {
                tool.arguments_buffer.push_str(&delta);
                tool.args.clone_from(&tool.arguments_buffer);
            }
        }
        self.redraw_active_transcript()
    }

    fn discover_tool(
        &mut self,
        name: String,
        internal_call_id: String,
        args: String,
    ) -> io::Result<()> {
        let tty = self.stderr_is_tty;
        if tty {
            return self.redraw(|ui| {
                ui.stop_spinner()?;
                if ui.active_transcript.is_empty() {
                    ui.commit_streamed_prose()?;
                }
                let tool = ui.ensure_active_tool(internal_call_id);
                tool.name = name;
                tool.args = args;
                ui.redraw_active_transcript()
            });
        }
        self.stop_spinner()?;
        self.commit_streamed_prose()?;
        let tool = self.ensure_active_tool(internal_call_id);
        tool.name = name.clone();
        tool.args = args.clone();
        writeln!(
            self.stderr,
            "{}: in progress",
            plain_tool_label(&name, &args)
        )?;
        self.stderr.flush()
    }

    fn start_tool_execution(
        &mut self,
        name: String,
        internal_call_id: String,
        args: String,
    ) -> io::Result<()> {
        self.stop_spinner()?;
        let tool = self.ensure_active_tool(internal_call_id);
        tool.name = name;
        tool.args = args;
        tool.state = ActiveToolState::Executing;
        if self.stderr_is_tty {
            self.redraw_active_transcript()
        } else {
            Ok(())
        }
    }

    fn ensure_active_tool(&mut self, internal_call_id: String) -> &mut ActiveTool {
        self.active_transcript.ensure_tool(internal_call_id)
    }

    fn redraw_active_transcript(&mut self) -> io::Result<()> {
        if !self.stderr_is_tty || self.active_transcript.is_empty() {
            return Ok(());
        }
        let rows = self.render_active_transcript();
        let old_rows = self.active_transcript.rendered_rows.len();
        let unchanged_rows = common_prefix_len(&self.active_transcript.rendered_rows, &rows);
        self.replace_rows(old_rows, rows.len(), unchanged_rows, |ui, index| {
            ui.write_rendered_row(&rows[index])
        })?;
        self.event_row_ready = !rows.is_empty();
        self.active_transcript.rendered_rows = rows;
        Ok(())
    }

    fn render_active_transcript(&self) -> Vec<RenderedRow> {
        let mut rows = Vec::new();
        for item in &self.active_transcript.items {
            let item_rows: Vec<RenderedRow> = match item {
                ActiveItem::Tool(tool) => {
                    let card = tool.render(self.width);
                    card.lines
                        .into_iter()
                        .map(|line| RenderedRow::Card {
                            line,
                            background: card.background,
                            foreground: card.foreground,
                        })
                        .collect()
                }
                ActiveItem::Prose(prose) => render_prose(prose, self.width)
                    .into_iter()
                    .map(RenderedRow::Plain)
                    .collect(),
            };
            if item_rows.is_empty() {
                continue;
            }
            rows.extend(item_rows);
            // Keep the inter-event gap in the row model. The next event can
            // replace the row below it without relying on an untracked newline.
            rows.push(RenderedRow::Plain(Vec::new()));
        }
        rows
    }

    fn write_rendered_row(&mut self, row: &RenderedRow) -> io::Result<()> {
        match row {
            RenderedRow::Plain(line) => self.write_plain_line(line),
            RenderedRow::Card {
                line,
                background,
                foreground,
            } => self.write_card_line(line, *background, *foreground),
        }
    }

    fn write_plain_line(&mut self, line: &Line) -> io::Result<()> {
        for span in line {
            self.stderr.write_all(span.text.as_bytes())?;
        }
        Ok(())
    }

    fn append_active_bash_output(&mut self, stream: BashStream, bytes: &[u8]) -> io::Result<()> {
        let updated = if let Some(tool) = self
            .active_transcript
            .tools_mut()
            .find(|tool| tool.is_executing("bash"))
        {
            match stream {
                BashStream::Stdout => tool.stdout.extend_from_slice(bytes),
                BashStream::Stderr => tool.stderr.extend_from_slice(bytes),
            }
            true
        } else {
            false
        };
        if updated {
            self.redraw_active_transcript()?;
        }
        Ok(())
    }

    fn finish_tool(
        &mut self,
        name: String,
        internal_call_id: String,
        args: String,
        result: String,
        outcome: Outcome,
    ) -> io::Result<()> {
        if self.stderr_is_tty {
            return self
                .redraw(|ui| ui.finish_tool_inner(name, internal_call_id, args, result, outcome));
        }
        self.finish_tool_inner(name, internal_call_id, args, result, outcome)
    }

    fn finish_tool_inner(
        &mut self,
        name: String,
        internal_call_id: String,
        args: String,
        result: String,
        outcome: Outcome,
    ) -> io::Result<()> {
        self.stop_spinner()?;
        let tty = self.stderr_is_tty;
        if !tty || self.active_transcript.is_empty() {
            self.commit_streamed_prose()?;
        }
        let report_for_summary = {
            let tool = self.ensure_active_tool(internal_call_id);
            tool.name = name.clone();
            tool.args = args.clone();
            tool.preserve_timed_out_output();
            tool.state = ActiveToolState::Finished {
                result: result.clone(),
                outcome: outcome.clone(),
            };
            tool.bash_report.clone()
        };
        if tty {
            self.redraw_active_transcript()?;
        } else {
            writeln!(
                self.stderr,
                "{}",
                plain_summary(&name, &args, &result, &outcome, report_for_summary.as_ref())
            )?;
            self.stderr.flush()?;
        }
        self.start_spinner()
    }

    fn finish_invalid_tool(&mut self, name: String, args: Option<String>) -> io::Result<()> {
        self.stop_spinner()?;
        if !self.stderr_is_tty {
            self.commit_streamed_prose()?;
        }
        let args = args.unwrap_or_else(|| "<arguments unavailable>".to_owned());
        let result = "model requested an unknown or invalid tool";
        let outcome = Outcome::Failure {
            kind: "invalid_tool_call".to_owned(),
            message: result.to_owned(),
        };
        let found = if let Some(tool) = self.active_transcript.tools_mut().rev().find(|tool| {
            !matches!(tool.state, ActiveToolState::Finished { .. })
                && (tool.name == name || tool.name == "tool")
        }) {
            tool.name = name.clone();
            tool.args = args.clone();
            tool.state = ActiveToolState::Finished {
                result: result.into(),
                outcome: outcome.clone(),
            };
            true
        } else {
            false
        };
        if self.stderr_is_tty {
            if found {
                self.redraw_active_transcript()?;
            } else {
                self.render_tool(&name, &args, result, &outcome, None, None)?;
            }
        } else {
            writeln!(
                self.stderr,
                "{}",
                plain_summary(&name, &args, result, &outcome, None)
            )?;
            self.stderr.flush()?;
        }
        self.start_spinner()
    }

    fn finish_active_transcript(&mut self, unfinished: bool) -> io::Result<()> {
        if unfinished {
            for tool in self.active_transcript.tools_mut() {
                if !matches!(tool.state, ActiveToolState::Finished { .. }) {
                    tool.state = ActiveToolState::Unfinished;
                }
            }
            if self.stderr_is_tty {
                self.redraw_active_transcript()?;
            } else {
                self.commit_streamed_prose()?;
                for tool in self.active_transcript.tools() {
                    if matches!(tool.state, ActiveToolState::Unfinished) {
                        writeln!(
                            self.stderr,
                            "{}: unfinished",
                            plain_tool_label(&tool.name, &tool.args)
                        )?;
                    }
                }
                self.stderr.flush()?;
            }
        }
        self.active_transcript = ActiveTranscript::default();
        Ok(())
    }

    fn interrupt_streamed_attempt(&mut self) -> io::Result<()> {
        self.stop_spinner()?;
        self.finish_active_transcript(true)?;
        self.commit_streamed_prose()
    }

    fn write_final_response(&mut self, output: &str) -> io::Result<()> {
        if self.final_response_written {
            return Ok(());
        }

        let cleanup = (|| {
            self.stop_spinner()?;
            self.finish_active_transcript(false)?;
            self.commit_streamed_prose()
        })();
        let leave = self.leave_alternate_screen();
        cleanup.and(leave)?;

        self.write_complete_response(output.trim_end_matches('\n'))?;
        self.final_response_written = true;
        Ok(())
    }

    fn render_retry(&mut self, message: &str) -> io::Result<()> {
        self.commit_streamed_prose()?;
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

    fn start_spinner(&mut self) -> io::Result<()> {
        // Progress rendering may share a terminal with stdout, so never draw a
        // spinner on the same row as streamed assistant text.
        if self.active_transcript.is_empty() {
            self.commit_streamed_prose()?;
        }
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
            if self.event_row_ready {
                self.event_row_ready = false;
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
            self.event_row_ready = true;
        }
        self.spinner_visible = false;
        Ok(())
    }

    #[cfg(test)]
    fn replace_card(
        &mut self,
        old_rows: usize,
        card: &[Line],
        background: Color,
        foreground: Color,
    ) -> io::Result<()> {
        self.replace_rows(old_rows, card.len(), 0, |ui, index| {
            ui.write_card_line(&card[index], background, foreground)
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
        let _ = self.leave_alternate_screen();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn strip_ansi(value: &[u8]) -> String {
        sanitize(&String::from_utf8_lossy(value))
    }

    fn is_event_separator(row: &RenderedRow) -> bool {
        matches!(row, RenderedRow::Plain(line) if line.is_empty())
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
            },
            UiEvent::ToolExecutionStarted {
                name: "bash".into(),
                internal_call_id: "bash-1".into(),
                args: r#"{"command":"echo hello"}"#.into(),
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
                    if ui.stderr.bytes.is_empty() {
                        assert_eq!(ui.stderr.flushes, 0, "{event:?}");
                    } else {
                        assert_synchronized_frame(&ui.stderr.bytes);
                        assert_eq!(ui.stderr.flushes, 1, "{event:?}");
                    }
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
    fn terminal_prose_redraws_only_the_changed_suffix() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.handle(UiEvent::TextDelta("stable line\npartial".into()))
            .unwrap();
        let update_start = ui.stderr.len();

        ui.handle(UiEvent::TextDelta(" tail".into())).unwrap();

        let update = String::from_utf8_lossy(&ui.stderr[update_start..]);
        assert!(update.contains("\x1b[1A"), "{update:?}");
        assert!(!update.contains("stable line"), "{update:?}");
        assert!(update.contains("partial tail"), "{update:?}");
    }

    #[test]
    fn tool_name_updates_replace_the_previous_name() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        for name in ["provisional", "read"] {
            ui.handle(UiEvent::ToolCallDelta {
                internal_call_id: "call-1".into(),
                update: ToolCallUpdate::Name(name.into()),
            })
            .unwrap();
        }

        let tool = ui.active_transcript.tools().next().unwrap();
        assert_eq!(tool.name, "read");
    }

    #[test]
    fn interleaved_tool_calls_and_prose_keep_arrival_order() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-1".into(),
            update: ToolCallUpdate::Name("read".into()),
        })
        .unwrap();
        ui.handle(UiEvent::TextDelta("between calls".into()))
            .unwrap();
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-2".into(),
            update: ToolCallUpdate::Name("bash".into()),
        })
        .unwrap();

        let [
            ActiveItem::Tool(read),
            ActiveItem::Prose(prose),
            ActiveItem::Tool(bash),
        ] = ui.active_transcript.items.as_slice()
        else {
            panic!("expected tool, prose, tool")
        };
        assert_eq!(read.name, "read");
        assert_eq!(prose, "between calls");
        assert_eq!(bash.name, "bash");
    }

    #[test]
    fn streamed_events_have_exactly_one_modeled_separator() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-1".into(),
            update: ToolCallUpdate::Name("read".into()),
        })
        .unwrap();
        ui.handle(UiEvent::TextDelta("\n\nbetween calls\n\n".into()))
            .unwrap();
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-2".into(),
            update: ToolCallUpdate::Name("bash".into()),
        })
        .unwrap();

        let rows = ui.render_active_transcript();
        assert_eq!(rows.iter().filter(|row| is_event_separator(row)).count(), 3);
        assert!(
            rows.windows(2)
                .all(|rows| !(is_event_separator(&rows[0]) && is_event_separator(&rows[1])))
        );
        assert!(rows.last().is_some_and(is_event_separator));
    }

    #[test]
    fn prose_line_endings_do_not_change_the_gap_before_a_tool_card() {
        for prose in ["before", "before\n", "before\n\n"] {
            let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
            ui.handle(UiEvent::TextDelta(prose.into())).unwrap();
            let update_start = ui.stderr.len();

            ui.handle(UiEvent::ToolCallDelta {
                internal_call_id: "call-1".into(),
                update: ToolCallUpdate::Name("read".into()),
            })
            .unwrap();

            let update = String::from_utf8_lossy(&ui.stderr[update_start..]);
            assert_eq!(update.matches("\r\n").count(), 1, "{prose:?}: {update:?}");
        }
    }

    #[test]
    fn cleared_spinner_gap_is_reused_by_the_next_tool_card() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-1".into(),
            update: ToolCallUpdate::Name("read".into()),
        })
        .unwrap();
        ui.handle(UiEvent::ToolResult {
            name: "read".into(),
            internal_call_id: "call-1".into(),
            args: r#"{"path":"one"}"#.into(),
            result: "contents".into(),
            outcome: Outcome::Success,
        })
        .unwrap();
        assert!(ui.spinner_visible);

        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-2".into(),
            update: ToolCallUpdate::Name("read".into()),
        })
        .unwrap();

        let rows = ui.render_active_transcript();
        assert_eq!(rows.iter().filter(|row| is_event_separator(row)).count(), 2);
        assert!(
            rows.windows(2)
                .all(|rows| !(is_event_separator(&rows[0]) && is_event_separator(&rows[1])))
        );
        assert!(ui.event_row_ready);
    }

    #[test]
    fn active_transcript_redraw_skips_unchanged_cards() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-1".into(),
            update: ToolCallUpdate::Name("read".into()),
        })
        .unwrap();
        ui.handle(UiEvent::TextDelta("partial".into())).unwrap();
        let update_start = ui.stderr.len();

        ui.handle(UiEvent::TextDelta(" tail".into())).unwrap();

        let update = strip_ansi(&ui.stderr[update_start..]);
        assert!(!update.contains("read"), "{update:?}");
        assert!(update.contains("partial tail"), "{update:?}");
    }

    #[test]
    fn terminal_markdown_is_streamed_to_stderr_and_rendered_once_on_stdout() {
        let mut ui = Ui::with_markdown(Vec::new(), Vec::new(), false, true, 80);
        ui.handle(UiEvent::CompletionCall).unwrap();
        ui.handle(UiEvent::TextDelta("# Ti".into())).unwrap();
        ui.handle(UiEvent::TextDelta("tle".into())).unwrap();
        assert!(ui.stdout.is_empty());
        assert_eq!(ui.stderr, b"# Title");

        ui.handle(UiEvent::FinalResponse("# Title".into())).unwrap();
        assert_eq!(strip_ansi(&ui.stdout), "Title\n");
        let rendered_len = ui.stdout.len();

        ui.finish(Some("# Title")).unwrap();
        assert_eq!(ui.stdout.len(), rendered_len);
    }

    #[test]
    fn non_tty_streams_provisional_text_to_stderr_and_final_text_to_stdout() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::TextDelta("hello".into())).unwrap();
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
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "hello\nread a.txt: success\n"
        );
    }

    #[test]
    fn redirected_interleaved_prose_and_tools_start_on_new_lines() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), false, 80);
        ui.handle(UiEvent::ToolCall {
            name: "read".into(),
            internal_call_id: "1".into(),
            args: r#"{"path":"one"}"#.into(),
        })
        .unwrap();
        ui.handle(UiEvent::TextDelta("between calls".into()))
            .unwrap();
        ui.handle(UiEvent::ToolCall {
            name: "read".into(),
            internal_call_id: "2".into(),
            args: r#"{"path":"two"}"#.into(),
        })
        .unwrap();

        assert_eq!(
            ui.stderr,
            b"read one: in progress\nbetween calls\nread two: in progress\n"
        );
    }

    #[test]
    fn streams_intermediate_and_final_turns_to_stderr() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut ui = Ui::new(&mut stdout, &mut stderr, false, 80);
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::TextDelta("before the tool".into()))
                .unwrap();
            ui.handle(UiEvent::ToolCall {
                name: "read".into(),
                internal_call_id: "1".into(),
                args: r#"{"path":"a.txt"}"#.into(),
            })
            .unwrap();
            ui.handle(UiEvent::CompletionCall).unwrap();
            ui.handle(UiEvent::TextDelta("after the tool".into()))
                .unwrap();
            ui.finish(Some("after the tool")).unwrap();
        }
        assert_eq!(String::from_utf8(stdout).unwrap(), "after the tool\n");
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "before the tool\nread a.txt: in progress\nafter the tool\n"
        );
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
            let _ = sender.send(UiEvent::FinalResponse("streamed final\n\n".into()));
            Ok("streamed final\n\n".to_owned())
        };
        let ui = Ui::new(&mut stdout, &mut stderr, false, 80);

        drive_with_ui(future, events, ui).await.unwrap();

        assert_eq!(String::from_utf8(stdout).unwrap(), "streamed final\n");
        assert_eq!(String::from_utf8(stderr).unwrap(), "streamed final\n");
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
        assert!(stdout.is_empty());
        assert_eq!(String::from_utf8(stderr).unwrap(), "partial response\n");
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
        })
        .unwrap();
        ui.finish(None).unwrap();
        drop(ui);
        assert!(stdout.is_empty());
        let rendered = String::from_utf8(stderr).unwrap();
        assert!(strip_ansi(rendered.as_bytes()).contains("prose"));
        assert!(strip_ansi(rendered.as_bytes()).contains("unfinished"));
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

        assert!(stdout.is_empty());
        let rendered = String::from_utf8(stderr).unwrap();
        assert!(strip_ansi(rendered.as_bytes()).contains("answer"));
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
            })
            .unwrap();
            ui.handle(UiEvent::ToolExecutionStarted {
                name: "bash".into(),
                internal_call_id: "1".into(),
                args: r#"{"command":"printf hello","timeout_seconds":5}"#.into(),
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
        })
        .unwrap();
        ui.handle(UiEvent::ToolExecutionStarted {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: r#"{"command":"printf hello"}"#.into(),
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
            "bash $ printf hello: in progress\nbash $ printf hello: success\n"
        );
    }

    #[test]
    fn timed_out_bash_keeps_output_that_was_streamed_live() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        let args = r#"{"command":"printf partial","timeout_seconds":1}"#;
        ui.handle(UiEvent::ToolCall {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: args.into(),
        })
        .unwrap();
        ui.handle(UiEvent::ToolExecutionStarted {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: args.into(),
        })
        .unwrap();
        ui.handle(UiEvent::BashOutput {
            stream: BashStream::Stdout,
            bytes: b"partial output".to_vec(),
        })
        .unwrap();
        ui.handle(UiEvent::BashFinished(BashReport {
            status: BashStatus::TimedOut { seconds: 1 },
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        }))
        .unwrap();

        let update_start = ui.stderr.len();
        ui.handle(UiEvent::ToolResult {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: args.into(),
            result: "status: timed out after 1s\nstdout:\n[discarded after timeout]\nstderr:\n[discarded after timeout]".into(),
            outcome: Outcome::Failure {
                kind: "other".into(),
                message: "timed out".into(),
            },
        })
        .unwrap();

        let update = strip_ansi(&ui.stderr[update_start..]);
        assert!(update.contains("partial output"), "{update:?}");
        assert!(update.contains("Command timed out after 1s"), "{update:?}");
    }

    #[test]
    fn unfinished_bash_keeps_output_that_was_streamed_live() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        let args = r#"{"command":"printf partial"}"#;
        ui.handle(UiEvent::ToolCall {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: args.into(),
        })
        .unwrap();
        ui.handle(UiEvent::ToolExecutionStarted {
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: args.into(),
        })
        .unwrap();
        ui.handle(UiEvent::BashOutput {
            stream: BashStream::Stderr,
            bytes: b"partial error".to_vec(),
        })
        .unwrap();

        let update_start = ui.stderr.len();
        ui.finish(None).unwrap();

        let update = strip_ansi(&ui.stderr[update_start..]);
        assert!(update.contains("partial error"), "{update:?}");
        assert!(update.contains("unfinished"), "{update:?}");
    }

    #[test]
    fn empty_final_response_keeps_stdout_empty() {
        for markdown in [false, true] {
            let mut ui = Ui::with_markdown(Vec::new(), Vec::new(), false, markdown, 80);
            ui.handle(UiEvent::FinalResponse(String::new())).unwrap();
            ui.finish(Some("")).unwrap();
            assert!(ui.stdout.is_empty());
        }
    }

    #[test]
    fn interrupted_attempt_is_frozen_before_the_retry_response() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), false, 80);
        ui.handle(UiEvent::TextDelta("partial prose".into()))
            .unwrap();
        ui.handle(UiEvent::ToolCall {
            name: "read".into(),
            internal_call_id: "failed-read".into(),
            args: r#"{"path":"old.txt"}"#.into(),
        })
        .unwrap();
        ui.handle(UiEvent::LlmRequestRetry {
            attempt: 1,
            delay: std::time::Duration::from_secs(1),
            reason: "invalid or incomplete response".into(),
        })
        .unwrap();
        ui.handle(UiEvent::TextDelta("replacement".into())).unwrap();
        ui.handle(UiEvent::FinalResponse("replacement".into()))
            .unwrap();

        assert_eq!(ui.stdout, b"replacement\n");
        let stderr = String::from_utf8(ui.stderr.clone()).unwrap();
        assert!(
            stderr.starts_with(
                "partial prose\nread old.txt: in progress\nread old.txt: unfinished\n"
            )
        );
        assert!(stderr.contains("Retrying in 1s (retry #1)…\nreplacement\n"));
    }

    #[test]
    fn final_response_restores_primary_screen_before_writing_stdout() {
        let mut ui = Ui::with_markdown(Vec::new(), Vec::new(), true, true, 40);
        ui.start().unwrap();
        ui.handle(UiEvent::TextDelta("# Final".into())).unwrap();
        ui.handle(UiEvent::FinalResponse("# Final".into())).unwrap();

        assert_eq!(strip_ansi(&ui.stdout), "Final\n");
        let rendered = String::from_utf8(ui.stderr.clone()).unwrap();
        assert!(rendered.starts_with("\x1b[?1049h\x1b[1;1H"), "{rendered:?}");
        assert!(rendered.contains("# Final"), "{rendered:?}");
        assert!(rendered.ends_with("\x1b[?25h\x1b[?1049l"), "{rendered:?}");
        assert!(!ui.alternate_screen_active);
    }

    #[test]
    fn final_response_and_finish_are_idempotent() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.start().unwrap();
        ui.handle(UiEvent::FinalResponse("answer".into())).unwrap();
        ui.handle(UiEvent::FinalResponse("duplicate".into()))
            .unwrap();
        ui.finish(Some("fallback")).unwrap();

        assert_eq!(ui.stdout, b"answer\n");
        let terminal = String::from_utf8(ui.stderr.clone()).unwrap();
        assert_eq!(terminal.matches("\x1b[?1049h").count(), 1);
        assert_eq!(terminal.matches("\x1b[?1049l").count(), 1);
    }

    #[test]
    fn post_final_warnings_are_written_on_the_restored_primary_screen() {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.start().unwrap();
        ui.handle(UiEvent::FinalResponse("answer".into())).unwrap();
        ui.handle(UiEvent::Warning("cleanup failed".into()))
            .unwrap();

        let terminal = String::from_utf8(ui.stderr.clone()).unwrap();
        let leave = terminal.find("\x1b[?1049l").unwrap();
        let warning = terminal.find("warning: cleanup failed").unwrap();
        assert!(leave < warning, "{terminal:?}");
        assert_eq!(terminal.matches("\x1b[?1049l").count(), 1);
    }

    #[test]
    fn failed_leave_suppresses_stdout_and_drop_retries_restoration() {
        let mut stderr = FaultWriter::default();
        {
            let mut ui = Ui::new(Vec::new(), &mut stderr, true, 80);
            ui.start().unwrap();
            ui.stderr.flush_failures = 1;

            let error = ui.finish(Some("must not be printed")).unwrap_err();
            assert_eq!(error.to_string(), "flush failed");
            assert!(ui.stdout.is_empty());
            assert!(ui.alternate_screen_active);
        }

        let terminal = String::from_utf8(stderr.bytes).unwrap();
        assert_eq!(terminal.matches("\x1b[?1049h").count(), 1);
        assert_eq!(terminal.matches("\x1b[?1049l").count(), 2);
        assert!(terminal.ends_with("\x1b[?25h\x1b[?1049l"));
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
        ui.handle(UiEvent::CompletionCall).unwrap();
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
