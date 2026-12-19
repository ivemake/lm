use std::{
    io::{self, Write},
    mem::DropGuard,
    time::{Duration, Instant},
};

mod heading;
mod screen;
use screen::Screen;
pub(crate) use screen::{InputAction, input_action};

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
        BashReport, BashStatus, BashStream, EditSnapshot, InvocationHeading, Outcome,
        ProgressEvent, ToolCallUpdate,
    },
    ui_layout::*,
    ui_markdown,
    ui_text::{clip_to_width, display_width},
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

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}h{minutes}m{seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds}s")
    } else {
        format!("{seconds}s")
    }
}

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

#[cfg(test)]
use crate::ui_driver::{ScreenMode, drive_with_ui};

#[derive(Debug)]
struct ActiveTool {
    internal_call_id: String,
    name: String,
    args: String,
    state: ActiveToolState,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    edit: Option<EditSnapshot>,
    bash_report: Option<BashReport>,
}

#[derive(Debug)]
enum ActiveToolState {
    Streaming,
    Discovered,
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
    Markdown(ui_markdown::Row),
    Card {
        line: Line,
        background: Color,
        foreground: Color,
    },
}

enum ActiveItem {
    Tool(Box<ActiveTool>),
    Prose(String),
    Heading(Vec<ui_markdown::Line>),
}

impl ActiveItem {
    fn render(&self, width: usize) -> Vec<RenderedRow> {
        match self {
            Self::Tool(tool) => {
                let card = tool.render(width);
                card.lines
                    .into_iter()
                    .map(|line| RenderedRow::Card {
                        line,
                        background: card.background,
                        foreground: card.foreground,
                    })
                    .collect()
            }
            Self::Prose(prose) => render_prose(prose, width)
                .into_iter()
                .map(RenderedRow::Plain)
                .collect(),
            Self::Heading(lines) => ui_markdown::rows(lines, width)
                .map(RenderedRow::Markdown)
                .collect(),
        }
    }
}

impl ActiveTool {
    fn new(internal_call_id: String) -> Self {
        Self {
            internal_call_id,
            name: "tool".into(),
            args: String::new(),
            state: ActiveToolState::Streaming,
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
            ActiveToolState::Streaming
            | ActiveToolState::Discovered
            | ActiveToolState::Executing => {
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

    fn apply_delta(&mut self, update: ToolCallUpdate) {
        // A complete call replaces the streamed arguments. Late fragments
        // must not be appended to the canonical JSON.
        if !matches!(self.state, ActiveToolState::Streaming) {
            return;
        }
        match update {
            // Rig sends the latest complete name rather than a fragment.
            ToolCallUpdate::Name(name) if !name.is_empty() => self.name = name,
            ToolCallUpdate::Name(_) => {}
            ToolCallUpdate::Arguments(delta) => self.args.push_str(&delta),
        }
    }

    fn set_call(&mut self, name: String, args: String) {
        self.name = name;
        self.args = args;
        if matches!(self.state, ActiveToolState::Streaming) {
            self.state = ActiveToolState::Discovered;
        }
    }

    fn start(&mut self, name: String, args: String) {
        self.set_call(name, args);
        self.state = ActiveToolState::Executing;
    }

    fn append_output(&mut self, stream: BashStream, bytes: &[u8]) {
        match stream {
            BashStream::Stdout => self.stdout.extend_from_slice(bytes),
            BashStream::Stderr => self.stderr.extend_from_slice(bytes),
        }
    }

    fn finish(&mut self, name: String, args: String, result: String, outcome: Outcome) {
        self.set_call(name, args);
        self.preserve_timed_out_output();
        self.state = ActiveToolState::Finished { result, outcome };
    }

    fn mark_unfinished(&mut self) -> bool {
        if matches!(self.state, ActiveToolState::Finished { .. }) {
            return false;
        }
        self.state = ActiveToolState::Unfinished;
        true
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
            ActiveItem::Prose(_) | ActiveItem::Heading(_) => None,
        })
    }

    fn tools_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut ActiveTool> {
        self.items.iter_mut().filter_map(|item| match item {
            ActiveItem::Tool(tool) => Some(tool.as_mut()),
            ActiveItem::Prose(_) | ActiveItem::Heading(_) => None,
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

#[derive(Clone, Copy)]
pub(crate) enum StdoutFormat {
    Raw,
    PlainTerminal,
    Markdown,
}

/// Stateful renderer. Interactive progress is confined to an alternate screen;
/// completed responses are written to stdout after the primary screen returns.
pub struct Ui<O: Write, E: Write> {
    stdout: O,
    stderr: E,
    stderr_is_tty: bool,
    alternate_screen_active: bool,
    screen: Option<Screen>,
    stdout_format: StdoutFormat,
    width: usize,
    spinner_visible: bool,
    spinner_frame: usize,
    prompt_started: Instant,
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

impl<O: Write, E: Write> Ui<O, E> {
    #[cfg(test)]
    pub fn new(stdout: O, stderr: E, stderr_is_tty: bool, width: usize) -> Self {
        Self::with_output_format(stdout, stderr, stderr_is_tty, StdoutFormat::Raw, width)
    }

    pub(crate) fn with_output_format(
        stdout: O,
        stderr: E,
        stderr_is_tty: bool,
        stdout_format: StdoutFormat,
        width: usize,
    ) -> Self {
        Self {
            stdout,
            stderr,
            stderr_is_tty,
            alternate_screen_active: false,
            screen: None,
            stdout_format,
            width: width.max(12),
            spinner_visible: false,
            spinner_frame: 0,
            prompt_started: Instant::now(),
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

    /// Enable retained scrollback only when the driver also owns terminal input.
    pub(crate) fn enable_scrollback(&mut self, width: u16, height: u16) {
        self.width = usize::from(width).max(1);
        self.screen = Some(Screen::new(width, height));
    }

    pub(crate) fn input(&mut self, event: crossterm::event::Event) -> io::Result<InputAction> {
        let Some(screen) = &mut self.screen else {
            return Ok(InputAction::None);
        };
        let action = input_action(event, screen.viewport_height());
        match action {
            InputAction::Scroll(amount) => screen.scroll(amount),
            InputAction::Resize(width, height) => {
                screen.resize(width, height);
                self.width = usize::from(width).max(1);
            }
            _ => return Ok(action),
        }
        self.paint_screen()?;
        Ok(action)
    }

    /// Finalize the transcript without releasing the terminal. The returned
    /// dismissal requirement is latched even if subsequent scrolling reattaches.
    pub(crate) fn complete(
        &mut self,
        output: Option<&str>,
        error: Option<&str>,
    ) -> io::Result<bool> {
        let Some(screen) = &mut self.screen else {
            return Ok(false);
        };
        screen.complete(output, error);
        let wait = screen.awaiting_dismissal;
        self.paint_screen()?;
        Ok(wait)
    }

    fn paint_screen(&mut self) -> io::Result<()> {
        let Some(screen) = &mut self.screen else {
            return Ok(());
        };
        let rows = screen.frame_rows();
        let width = screen.width;
        self.redraw(|ui| {
            for (index, row) in rows.iter().enumerate() {
                queue!(
                    ui.stderr,
                    MoveTo(0, index as u16),
                    ResetColor,
                    SetAttribute(Attribute::Reset),
                    crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine)
                )?;
                if let Some(row) = row {
                    ui.write_screen_row(row, width)?;
                }
            }
            queue!(ui.stderr, ResetColor, SetAttribute(Attribute::Reset))
        })
    }

    /// Clip by terminal cells, including on terminals narrower than a tool card.
    /// Absolute positioning and no newlines avoid scrolling at the lower edge.
    fn write_screen_row(&mut self, row: &RenderedRow, width: usize) -> io::Result<()> {
        let (spans, foreground, card) = match row {
            RenderedRow::Markdown(row) => return row.write(&mut self.stderr, width),
            RenderedRow::Plain(line) => (line.clone(), None, false),
            RenderedRow::Card {
                line,
                background,
                foreground,
            } => {
                queue!(
                    self.stderr,
                    SetBackgroundColor(*background),
                    SetForegroundColor(*foreground)
                )?;
                let mut spans = vec![span("  ", SpanStyle::Normal)];
                spans.extend(line.clone());
                (spans, Some(*foreground), true)
            }
        };
        let mut remaining = width;
        for span in spans {
            if let Some(foreground) = foreground {
                apply_style(&mut self.stderr, span.style, foreground)?;
            }
            let text = clip_to_width(&span.text, &mut remaining);
            self.stderr.write_all(text.as_bytes())?;
            if text.len() < span.text.len() {
                break;
            }
        }
        if card {
            self.stderr.write_all(" ".repeat(remaining).as_bytes())?;
        }
        Ok(())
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

        let reset = if self.screen.is_some() {
            queue!(self.stderr, ResetColor, SetAttribute(Attribute::Reset))
        } else {
            Ok(())
        };
        let show = queue!(self.stderr, Show);
        let leave = queue!(self.stderr, LeaveAlternateScreen);
        let flush = self.stderr.flush();
        let screen = reset.and(show).and(leave).and(flush);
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
        let mut guard = DropGuard::new(self, |ui| {
            ui.redraw_active = false;
            let _ = ui.restore_terminal();
        });
        let result =
            queue!(guard.stderr, BeginSynchronizedUpdate, Hide).and_then(|()| draw(&mut guard));
        let restored = guard.restore_terminal();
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
        if !self.stderr_is_tty && matches!(&event, UiEvent::InvocationHeading(_)) {
            return Ok(());
        }
        if let Some(screen) = &mut self.screen {
            screen.handle(event);
            return self.paint_screen();
        }
        // Once other output arrives, leave the last retry notice in the transcript.
        // A later retry sequence must never overwrite intervening output.
        if !matches!(&event, UiEvent::LlmRequestRetry { .. }) {
            self.retry_rows = None;
        }
        match event {
            UiEvent::InvocationHeading(heading) => self.write_heading(&heading)?,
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

    fn write_heading(&mut self, heading: &InvocationHeading) -> io::Result<()> {
        let lines = heading::lines(heading);
        self.redraw(|ui| {
            ui.begin_visible_event()?;
            for row in ui_markdown::rows(&lines, ui.width) {
                row.write(&mut ui.stderr, ui.width.saturating_sub(1))?;
                writeln!(ui.stderr)?;
            }
            Ok(())
        })
    }

    pub fn tick(&mut self) -> io::Result<()> {
        if let Some(screen) = &mut self.screen {
            return if screen.tick() {
                self.paint_screen()
            } else {
                Ok(())
            };
        }
        if self.spinner_visible && self.stderr_is_tty {
            self.spinner_frame = (self.spinner_frame + 1) % BRAILLE.len();
            self.draw_spinner()?;
        }
        Ok(())
    }

    /// Clear transient UI, restore the primary screen, and emit a fallback
    /// result for commands that do not produce a `FinalResponse` event.
    pub(crate) fn finish_output(
        &mut self,
        output: Option<&crate::CommandOutput>,
    ) -> io::Result<()> {
        if let Some(screen) = self.screen.take() {
            self.leave_alternate_screen()?;
            if let Some(text) = screen.final_response.as_deref() {
                self.write_complete_response(text.trim_end_matches('\n'))?;
                self.final_response_written = true;
            }
        } else {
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
        }

        if !self.final_response_written
            && let Some(output) = output
        {
            match output {
                crate::CommandOutput::Text(text) => {
                    self.write_complete_response(text.trim_end_matches('\n'))?
                }
                crate::CommandOutput::Transcript { metadata, turns } => {
                    crate::output::write_transcript(
                        &mut self.stdout,
                        metadata,
                        turns,
                        (!matches!(self.stdout_format, StdoutFormat::Raw)).then_some(self.width),
                    )?
                }
            }
            self.final_response_written = true;
        }
        self.finished = true;
        Ok(())
    }

    fn write_complete_response(&mut self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        match self.stdout_format {
            StdoutFormat::Raw => writeln!(self.stdout, "{text}")?,
            StdoutFormat::PlainTerminal => writeln!(self.stdout, "{}", sanitize(text))?,
            StdoutFormat::Markdown => {
                crate::ui_markdown::write(&mut self.stdout, text, self.width)?
            }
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
        self.ensure_active_tool(internal_call_id)
            .apply_delta(update);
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
                ui.ensure_active_tool(internal_call_id).set_call(name, args);
                ui.redraw_active_transcript()
            });
        }
        self.stop_spinner()?;
        self.commit_streamed_prose()?;
        self.ensure_active_tool(internal_call_id)
            .set_call(name.clone(), args.clone());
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
        self.ensure_active_tool(internal_call_id).start(name, args);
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
            let item_rows = item.render(self.width);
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
            RenderedRow::Markdown(row) => row.write(&mut self.stderr, self.width),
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
            tool.append_output(stream, bytes);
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
        let tool = self.active_transcript.ensure_tool(internal_call_id);
        tool.finish(name, args, result, outcome);
        if tty {
            self.redraw_active_transcript()?;
        } else if let ActiveToolState::Finished { result, outcome } = &tool.state {
            let summary = plain_summary(
                &tool.name,
                &tool.args,
                result,
                outcome,
                tool.bash_report.as_ref(),
            );
            writeln!(self.stderr, "{summary}")?;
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
                tool.mark_unfinished();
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
                "\r\x1b[2K{} {}",
                BRAILLE[ui.spinner_frame],
                format_elapsed(ui.prompt_started.elapsed())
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
mod tests;
