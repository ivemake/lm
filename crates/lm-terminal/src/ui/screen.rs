//! Retained alternate-screen transcript. Terminal scrollback is deliberately not
//! used: rows are laid out in memory and only the visible viewport is painted.
use super::*;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputAction {
    Scroll(isize),
    Resize(u16, u16),
    Dismiss,
    Interrupt,
    None,
}

pub(crate) fn input_action(event: Event, height: usize) -> InputAction {
    let page = height.max(1) as isize;
    match event {
        Event::Resize(width, height) => InputAction::Resize(width, height),
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollUp => InputAction::Scroll(-3),
            MouseEventKind::ScrollDown => InputAction::Scroll(3),
            _ => InputAction::None,
        },
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if key.modifiers == KeyModifiers::CONTROL {
                return match key.code {
                    KeyCode::Char('c') => InputAction::Interrupt,
                    KeyCode::Char('u') => InputAction::Scroll(-(page / 2).max(1)),
                    KeyCode::Char('d') => InputAction::Scroll((page / 2).max(1)),
                    KeyCode::Char('b') => InputAction::Scroll(-page),
                    KeyCode::Char('f') => InputAction::Scroll(page),
                    _ => InputAction::None,
                };
            }
            // Terminals may report uppercase characters either with or without
            // an explicit Shift modifier. Do not accept Alt/Ctrl combinations.
            if key.code == KeyCode::Char('G')
                && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
            {
                return InputAction::Scroll(isize::MAX);
            }
            if !key.modifiers.is_empty() {
                return InputAction::None;
            }
            match key.code {
                KeyCode::Char('g') => InputAction::Scroll(isize::MIN),
                KeyCode::Up | KeyCode::Char('k') => InputAction::Scroll(-1),
                KeyCode::Down | KeyCode::Char('j') => InputAction::Scroll(1),
                KeyCode::PageUp => InputAction::Scroll(-page),
                KeyCode::PageDown => InputAction::Scroll(page),
                KeyCode::Enter | KeyCode::Char('q') => InputAction::Dismiss,
                _ => InputAction::None,
            }
        }
        _ => InputAction::None,
    }
}

struct Entry {
    item: ActiveItem,
    rows: Vec<RenderedRow>,
    dirty: bool,
}

pub(super) struct Screen {
    entries: Vec<Entry>,
    prose: Option<usize>,
    retry: Option<usize>,
    /// Tools from the current model attempt, including completed calls.
    tools: Vec<usize>,
    pub(super) width: usize,
    height: usize,
    top: usize,
    /// Stable entry and wrapped-row offset, independent of rows in earlier entries.
    anchor: Option<(usize, usize)>,
    pub(super) following: bool,
    pub(super) awaiting_dismissal: bool,
    completed: bool,
    working: bool,
    frame: usize,
    pub(super) final_response: Option<String>,
    offsets: Vec<usize>,
    row_count: usize,
}

impl Screen {
    pub(super) fn new(width: u16, height: u16) -> Self {
        Self {
            entries: Vec::new(),
            prose: None,
            retry: None,
            tools: Vec::new(),
            width: usize::from(width).max(1),
            height: usize::from(height).max(1),
            top: 0,
            anchor: None,
            following: true,
            awaiting_dismissal: false,
            completed: false,
            working: false,
            frame: 0,
            final_response: None,
            offsets: Vec::new(),
            row_count: 0,
        }
    }

    pub(super) fn viewport_height(&self) -> usize {
        // On a one-row terminal prioritize content over the footer.
        self.height.saturating_sub(1).max(1)
    }

    fn push(&mut self, item: ActiveItem) -> usize {
        let index = self.entries.len();
        self.entries.push(Entry {
            item,
            rows: Vec::new(),
            dirty: true,
        });
        index
    }

    fn notice(&mut self, text: String) {
        self.prose = None;
        self.push(ActiveItem::Prose(text));
    }

    fn tool(&mut self, id: String) -> &mut ActiveTool {
        let index = self.tools.iter().copied().find(|&index| {
            matches!(&self.entries[index].item, ActiveItem::Tool(tool) if tool.internal_call_id == id)
        }).unwrap_or_else(|| {
            self.prose = None;
            let index = self.push(ActiveItem::Tool(Box::new(ActiveTool::new(id))));
            self.tools.push(index);
            index
        });
        self.entries[index].dirty = true;
        let ActiveItem::Tool(tool) = &mut self.entries[index].item else {
            unreachable!()
        };
        tool
    }

    fn executing(&mut self, name: &str) -> Option<&mut ActiveTool> {
        let index = self.tools.iter().copied().find(|&index| {
            matches!(&self.entries[index].item, ActiveItem::Tool(tool) if tool.is_executing(name))
        })?;
        self.entries[index].dirty = true;
        let ActiveItem::Tool(tool) = &mut self.entries[index].item else {
            unreachable!()
        };
        Some(tool)
    }

    fn interrupt_attempt(&mut self) {
        for &index in &self.tools {
            let entry = &mut self.entries[index];
            if let ActiveItem::Tool(tool) = &mut entry.item
                && !matches!(tool.state, ActiveToolState::Finished { .. })
            {
                tool.state = ActiveToolState::Unfinished;
                entry.dirty = true;
            }
        }
        self.tools.clear();
        self.prose = None;
        self.working = false;
    }

    pub(super) fn handle(&mut self, event: UiEvent) {
        if !matches!(&event, UiEvent::LlmRequestRetry { .. }) {
            self.retry = None;
        }
        match event {
            UiEvent::CompletionCall => {
                self.tools.clear();
                self.prose = None;
                self.working = true;
            }
            UiEvent::TextDelta(delta) => {
                if delta.is_empty() {
                    return;
                }
                self.working = false;
                let index = match self.prose {
                    Some(index) => index,
                    None => {
                        let index = self.push(ActiveItem::Prose(String::new()));
                        self.prose = Some(index);
                        index
                    }
                };
                let entry = &mut self.entries[index];
                let ActiveItem::Prose(text) = &mut entry.item else {
                    unreachable!()
                };
                text.push_str(&delta);
                entry.dirty = true;
            }
            UiEvent::ToolCallDelta {
                internal_call_id,
                update,
            } => {
                self.working = false;
                let tool = self.tool(internal_call_id);
                match update {
                    ToolCallUpdate::Name(name) if !name.is_empty() => tool.name = name,
                    ToolCallUpdate::Arguments(delta) => {
                        tool.arguments_buffer.push_str(&delta);
                        tool.args.clone_from(&tool.arguments_buffer);
                    }
                    _ => {}
                }
            }
            UiEvent::ToolCall {
                name,
                internal_call_id,
                args,
            } => {
                self.working = false;
                let tool = self.tool(internal_call_id);
                tool.name = name;
                tool.args = args;
            }
            UiEvent::ToolExecutionStarted {
                name,
                internal_call_id,
                args,
            } => {
                self.working = false;
                let tool = self.tool(internal_call_id);
                tool.name = name;
                tool.args = args;
                tool.state = ActiveToolState::Executing;
            }
            UiEvent::ToolResult {
                name,
                internal_call_id,
                args,
                result,
                outcome,
            } => {
                let tool = self.tool(internal_call_id);
                tool.name = name;
                tool.args = args;
                tool.preserve_timed_out_output();
                tool.state = ActiveToolState::Finished { result, outcome };
                self.working = true;
            }
            UiEvent::EditPreview(snapshot) => {
                if let Some(tool) = self.executing("edit") {
                    tool.edit = Some(snapshot);
                }
            }
            UiEvent::BashFinished(report) => {
                if let Some(tool) = self.executing("bash") {
                    tool.bash_report = Some(report);
                }
            }
            UiEvent::BashOutput { stream, bytes } => {
                if let Some(tool) = self.executing("bash") {
                    match stream {
                        BashStream::Stdout => tool.stdout.extend_from_slice(&bytes),
                        BashStream::Stderr => tool.stderr.extend_from_slice(&bytes),
                    }
                }
            }
            UiEvent::InvalidToolCall { name, args } => {
                let index = self
                    .tools
                    .iter()
                    .rev()
                    .copied()
                    .find(|&index| {
                        matches!(&self.entries[index].item, ActiveItem::Tool(tool)
                        if !matches!(tool.state, ActiveToolState::Finished { .. })
                        && (tool.name == name || tool.name == "tool"))
                    })
                    .unwrap_or_else(|| {
                        self.prose = None;
                        let index =
                            self.push(ActiveItem::Tool(Box::new(ActiveTool::new(String::new()))));
                        self.tools.push(index);
                        index
                    });
                let entry = &mut self.entries[index];
                let ActiveItem::Tool(tool) = &mut entry.item else {
                    unreachable!()
                };
                let message = "model requested an unknown or invalid tool".to_owned();
                tool.name = name;
                tool.args = args.unwrap_or_else(|| "<arguments unavailable>".into());
                tool.state = ActiveToolState::Finished {
                    result: message.clone(),
                    outcome: Outcome::Failure {
                        kind: "invalid_tool_call".into(),
                        message,
                    },
                };
                entry.dirty = true;
                self.working = true;
            }
            UiEvent::LlmRequestRetry {
                attempt,
                delay,
                reason,
            } => {
                self.interrupt_attempt();
                let text = format!(
                    "LLM request failed: {}. Retrying in {}s (retry #{attempt})…",
                    sanitize(&reason),
                    delay.as_secs()
                );
                if let Some(index) = self.retry {
                    self.entries[index].item = ActiveItem::Prose(text);
                    self.entries[index].dirty = true;
                } else {
                    self.retry = Some(self.push(ActiveItem::Prose(text)));
                }
            }
            UiEvent::Warning(message) => {
                self.interrupt_attempt();
                self.notice(format!("warning: {}", sanitize(&message)));
            }
            UiEvent::AuthDeviceCode { url, code } => {
                self.interrupt_attempt();
                self.notice(format!(
                    "Open {} and enter code: {}",
                    sanitize(&url),
                    sanitize(&code)
                ));
            }
            UiEvent::AuthWaiting => self.notice("Waiting for authorization...".into()),
            UiEvent::FinalResponse(output) => self.set_final_response(output),
        }
    }

    fn set_final_response(&mut self, output: String) {
        if self.final_response.is_some() {
            return;
        }
        self.working = false;
        // Replace the provisional final prose rather than displaying it twice.
        if let Some(index) = self.prose {
            self.entries[index].item = ActiveItem::Prose(output.clone());
            self.entries[index].dirty = true;
        } else if !output.is_empty() {
            self.notice(output.clone());
        }
        self.final_response = Some(output);
    }

    pub(super) fn complete(&mut self, output: Option<&str>, error: Option<&str>) {
        // Latch before finalization/reflow; reaching the bottom later must not exit.
        self.awaiting_dismissal = !self.following;
        if let Some(output) = output {
            self.set_final_response(output.to_owned());
        } else {
            self.interrupt_attempt();
        }
        if let Some(error) = error {
            self.notice(format!("Session ended: {}", sanitize(error)));
        }
        self.working = false;
        self.completed = true;
    }

    pub(super) fn resize(&mut self, width: u16, height: u16) {
        // Preserve the content at the top, not its old wrapped row number.
        // Empty rows count as a position so separators can also be anchored.
        let position = self.anchor.filter(|_| !self.following).map(|(index, row)| {
            let characters: usize = self.entries[index]
                .rows
                .iter()
                .take(row)
                .map(Self::row_characters)
                .sum();
            (index, characters)
        });
        self.width = usize::from(width).max(1);
        self.height = usize::from(height).max(1);
        for entry in &mut self.entries {
            entry.dirty = true;
        }
        self.layout_rows();
        if let Some((index, characters)) = position {
            let mut consumed = 0;
            let rows = &self.entries[index].rows;
            let row = rows
                .iter()
                .position(|row| {
                    consumed += Self::row_characters(row);
                    consumed > characters
                })
                .unwrap_or(rows.len());
            self.anchor = Some((index, row));
        }
        self.layout();
        // Resizing may make the whole transcript fit, even without changing
        // its row count (for example, when only terminal height changes).
        let bottom = self.display_bottom();
        self.top = self.top.min(bottom);
        self.following = self.top == bottom;
        self.remember_anchor();
    }

    fn row_characters(row: &RenderedRow) -> usize {
        let line = match row {
            RenderedRow::Plain(line) | RenderedRow::Card { line, .. } => line,
        };
        line.iter()
            .map(|span| span.text.chars().count())
            .sum::<usize>()
            .max(1)
    }

    fn layout_rows(&mut self) {
        self.offsets.clear();
        let mut count = 0;
        for entry in &mut self.entries {
            if entry.dirty {
                entry.rows = match &entry.item {
                    ActiveItem::Prose(text) => render_prose(text, self.width)
                        .into_iter()
                        .map(RenderedRow::Plain)
                        .collect(),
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
                };
                entry.dirty = false;
            }
            self.offsets.push(count);
            if !entry.rows.is_empty() {
                count += entry.rows.len() + 1;
            }
        }
        // Card padding is part of the event, including its final blank styled
        // row. Only the extra separator after the last entry is excluded.
        self.row_count = count.saturating_sub(1);
    }

    /// The spinner occupies transient document space, not a fixed screen row.
    /// It is separated from the latest event just like the next event would be.
    fn spinner_row(&self) -> Option<usize> {
        (self.working && !self.completed)
            .then_some(self.row_count + usize::from(self.row_count > 0))
    }

    fn display_bottom(&self) -> usize {
        self.spinner_row()
            .map_or(self.row_count, |row| row + 1)
            .saturating_sub(self.viewport_height())
    }

    fn layout(&mut self) {
        let previous_count = self.row_count;
        self.layout_rows();
        let bottom = self.display_bottom();
        if self.following {
            self.top = bottom;
        } else {
            if let Some((entry, offset)) = self.anchor
                && let Some(start) = self.offsets.get(entry)
            {
                self.top = start + offset.min(self.entries[entry].rows.len());
            }
            // A transient spinner appearing/disappearing must not move a
            // detached viewport or reattach it. Clamp only on content changes.
            if previous_count != self.row_count {
                self.top = self.top.min(bottom);
                self.following = self.top == bottom;
            }
        }
        self.remember_anchor();
    }

    fn remember_anchor(&mut self) {
        self.anchor = self
            .offsets
            .iter()
            .enumerate()
            .rev()
            .find(|(_, start)| **start <= self.top)
            .map(|(index, start)| (index, self.top - start));
    }

    pub(super) fn scroll(&mut self, amount: isize) {
        self.layout();
        let bottom = self.display_bottom();
        self.top = self.top.saturating_add_signed(amount).min(bottom);
        // Downward navigation to the end of the actual event reattaches; the
        // user need not scroll through transient separator/spinner rows first.
        let transcript_bottom = self.row_count.saturating_sub(self.viewport_height());
        self.following = self.top == bottom || (amount > 0 && self.top >= transcript_bottom);
        if self.following {
            self.top = bottom;
        }
        self.remember_anchor();
    }

    pub(super) fn tick(&mut self) -> bool {
        if let Some(row) = self.spinner_row() {
            self.frame = (self.frame + 1) % BRAILLE.len();
            // There is nothing to repaint when the inline spinner is offscreen.
            (self.top..self.top + self.viewport_height()).contains(&row)
        } else {
            false
        }
    }

    pub(super) fn visible_rows(&mut self) -> Vec<Option<RenderedRow>> {
        self.layout();
        (self.top..self.top + self.viewport_height())
            .map(|row| {
                if self.spinner_row() == Some(row) {
                    return Some(RenderedRow::Plain(line(format!(
                        "{} Working...",
                        BRAILLE[self.frame]
                    ))));
                }
                if row >= self.row_count {
                    return None;
                }
                let index = self
                    .offsets
                    .partition_point(|start| *start <= row)
                    .saturating_sub(1);
                self.entries
                    .get(index)
                    .and_then(|entry| entry.rows.get(row - self.offsets[index]))
                    .cloned()
            })
            .collect()
    }

    fn footer(&self) -> Option<String> {
        if self.height == 1 {
            return None;
        }
        if self.completed {
            Some("Session finished — scroll to review · Enter/q to exit".into())
        } else if !self.following {
            Some("Reviewing output — scroll to bottom to follow · Ctrl-C to cancel".into())
        } else {
            None
        }
    }

    /// Compose a complete frame before painting. The status row stays allocated
    /// but blank while following, so hint transitions cannot resize the viewport
    /// and every removed hint is explicitly cleared by the painter.
    pub(super) fn frame_rows(&mut self) -> Vec<Option<RenderedRow>> {
        let mut rows = self.visible_rows();
        if self.height > 1 {
            rows.push(self.footer().map(|text| RenderedRow::Plain(line(text))));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, MouseEvent};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn text_rows(count: usize) -> String {
        (0..count).map(|index| format!("line {index}\n")).collect()
    }

    fn screen(count: usize) -> Screen {
        let mut screen = Screen::new(40, 6);
        screen.handle(UiEvent::TextDelta(text_rows(count)));
        screen.layout();
        screen
    }

    fn visible(screen: &mut Screen) -> Vec<String> {
        screen
            .visible_rows()
            .iter()
            .map(|row| match row {
                Some(RenderedRow::Plain(line) | RenderedRow::Card { line, .. }) => {
                    line.iter().map(|span| span.text.as_str()).collect()
                }
                None => String::new(),
            })
            .collect()
    }

    #[test]
    fn requested_keyboard_and_mouse_bindings() {
        for (code, modifiers, amount) in [
            (KeyCode::Up, KeyModifiers::NONE, -1),
            (KeyCode::Down, KeyModifiers::NONE, 1),
            (KeyCode::Char('k'), KeyModifiers::NONE, -1),
            (KeyCode::Char('j'), KeyModifiers::NONE, 1),
            (KeyCode::Char('u'), KeyModifiers::CONTROL, -5),
            (KeyCode::Char('d'), KeyModifiers::CONTROL, 5),
            (KeyCode::Char('b'), KeyModifiers::CONTROL, -10),
            (KeyCode::Char('f'), KeyModifiers::CONTROL, 10),
            (KeyCode::PageUp, KeyModifiers::NONE, -10),
            (KeyCode::PageDown, KeyModifiers::NONE, 10),
            (KeyCode::Char('g'), KeyModifiers::NONE, isize::MIN),
            (KeyCode::Char('G'), KeyModifiers::NONE, isize::MAX),
            (KeyCode::Char('G'), KeyModifiers::SHIFT, isize::MAX),
        ] {
            assert_eq!(
                input_action(key(code, modifiers), 10),
                InputAction::Scroll(amount)
            );
            let mut repeat = KeyEvent::new(code, modifiers);
            repeat.kind = KeyEventKind::Repeat;
            assert_eq!(
                input_action(Event::Key(repeat), 10),
                InputAction::Scroll(amount)
            );
            repeat.kind = KeyEventKind::Release;
            assert_eq!(input_action(Event::Key(repeat), 10), InputAction::None);
        }
        for (kind, amount) in [
            (MouseEventKind::ScrollUp, -3),
            (MouseEventKind::ScrollDown, 3),
        ] {
            assert_eq!(
                input_action(
                    Event::Mouse(MouseEvent {
                        kind,
                        column: 0,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    }),
                    10
                ),
                InputAction::Scroll(amount)
            );
        }
        for code in [KeyCode::Enter, KeyCode::Char('q')] {
            assert_eq!(
                input_action(key(code, KeyModifiers::NONE), 10),
                InputAction::Dismiss
            );
        }
        assert_eq!(
            input_action(key(KeyCode::Char('c'), KeyModifiers::CONTROL), 10),
            InputAction::Interrupt
        );
        assert_eq!(
            input_action(key(KeyCode::Char('j'), KeyModifiers::ALT), 10),
            InputAction::None
        );
        assert_eq!(
            input_action(key(KeyCode::Char('u'), KeyModifiers::CONTROL), 1),
            InputAction::Scroll(-1)
        );
    }

    #[test]
    fn jump_bindings_preserve_following_and_completion_behavior() {
        let jump = |screen: &mut Screen, code, modifiers| {
            let InputAction::Scroll(amount) =
                input_action(key(code, modifiers), screen.viewport_height())
            else {
                panic!("expected a scroll action");
            };
            screen.scroll(amount);
        };
        let mut screen = screen(20);
        jump(&mut screen, KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(screen.top, 0);
        assert!(!screen.following);
        screen.handle(UiEvent::TextDelta("new output\n".into()));
        assert_eq!(visible(&mut screen)[0], "line 0");
        jump(&mut screen, KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert!(screen.following);
        assert_eq!(visible(&mut screen).last().unwrap(), "new output");
        jump(&mut screen, KeyCode::Char('g'), KeyModifiers::NONE);
        screen.complete(None, None);
        jump(&mut screen, KeyCode::Char('G'), KeyModifiers::NONE);
        assert!(screen.following);
        assert!(
            screen.awaiting_dismissal,
            "G must not dismiss completed review"
        );

        for code in [KeyCode::Char('g'), KeyCode::Char('G')] {
            for modifiers in [
                KeyModifiers::ALT,
                KeyModifiers::CONTROL,
                KeyModifiers::SHIFT | KeyModifiers::ALT,
            ] {
                assert_eq!(input_action(key(code, modifiers), 5), InputAction::None);
            }
        }
    }

    #[test]
    fn scrolling_detaches_clamps_and_reattaches_at_the_actual_tail() {
        let mut screen = screen(20);
        assert_eq!(screen.top, 15);
        screen.scroll(-3);
        assert!(!screen.following);
        let before = visible(&mut screen);
        screen.handle(UiEvent::TextDelta("new output\n\n\n".into()));
        assert_eq!(visible(&mut screen), before);
        assert_eq!(screen.top, 12);
        screen.scroll(isize::MIN);
        assert_eq!(screen.top, 0);
        screen.scroll(isize::MAX);
        assert!(screen.following);
        assert_eq!(screen.top, 16);
        screen.handle(UiEvent::TextDelta("last line\n".into()));
        let rows = visible(&mut screen);
        assert_eq!(rows.last().unwrap(), "last line");
        assert!(screen.following);
    }

    #[test]
    fn empty_short_and_tiny_screens_do_not_detach_or_panic() {
        for count in [0, 1, 5] {
            let mut screen = screen(count);
            screen.scroll(-100);
            assert!(screen.following);
            screen.complete(None, None);
            assert!(!screen.awaiting_dismissal);
            screen.resize(0, 0);
            assert_eq!(visible(&mut screen).len(), 1);
            assert!(screen.footer().is_none());
        }
    }

    #[test]
    fn completed_detached_screen_requires_explicit_dismissal_even_after_reattaching() {
        let mut screen = screen(20);
        screen.scroll(-5);
        screen.handle(UiEvent::FinalResponse(text_rows(20)));
        assert!(!screen.completed);
        assert_eq!(screen.entries.len(), 1, "do not duplicate final prose");
        screen.complete(Some(&text_rows(20)), None);
        assert!(screen.awaiting_dismissal);
        screen.scroll(isize::MAX);
        assert!(screen.following);
        assert!(screen.awaiting_dismissal);
        assert!(!screen.tick());
        assert!(screen.footer().unwrap().contains("Enter/q"));
    }

    #[test]
    fn completion_while_following_does_not_require_dismissal() {
        let mut screen = screen(20);
        screen.complete(Some(&text_rows(20)), None);
        assert!(!screen.awaiting_dismissal);
    }

    #[test]
    fn earlier_entry_growth_does_not_move_the_reading_anchor() {
        let mut screen = Screen::new(40, 6);
        screen.handle(UiEvent::ToolExecutionStarted {
            name: "bash".into(),
            internal_call_id: "call".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        });
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        screen.layout();
        screen.scroll(-5);
        let before = visible(&mut screen);
        screen.handle(UiEvent::BashOutput {
            stream: BashStream::Stdout,
            bytes: text_rows(10).into_bytes(),
        });
        assert_eq!(visible(&mut screen), before);
        screen.resize(60, 6);
        assert_eq!(visible(&mut screen), before);
        screen.handle(UiEvent::ToolResult {
            name: "bash".into(),
            internal_call_id: "call".into(),
            args: r#"{"command":"echo hi"}"#.into(),
            result: "done".into(),
            outcome: Outcome::Success,
        });
        assert_eq!(visible(&mut screen), before);
    }

    #[test]
    fn retries_preserve_interrupted_output_and_replace_only_the_current_notice() {
        let mut screen = screen(20);
        screen.handle(UiEvent::ToolCallDelta {
            internal_call_id: "broken".into(),
            update: ToolCallUpdate::Name("bash".into()),
        });
        let retry = |attempt| UiEvent::LlmRequestRetry {
            attempt,
            delay: std::time::Duration::from_secs(1),
            reason: "offline".into(),
        };
        screen.handle(retry(1));
        screen.handle(retry(2));
        assert_eq!(screen.entries.len(), 3);
        assert!(
            matches!(&screen.entries[1].item, ActiveItem::Tool(tool) if matches!(tool.state, ActiveToolState::Unfinished))
        );
        screen.handle(UiEvent::Warning("warning".into()));
        screen.handle(retry(3));
        assert_eq!(screen.entries.len(), 5);
        screen.scroll(-100);
        screen.complete(None, Some("failed"));
        assert!(screen.awaiting_dismissal);
        assert!(
            matches!(&screen.entries.last().unwrap().item, ActiveItem::Prose(text) if text.contains("failed"))
        );
    }

    #[test]
    fn separator_rows_are_scrollable_without_jumping_back() {
        let mut screen = screen(8);
        screen.handle(UiEvent::CompletionCall);
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        screen.layout();
        screen.scroll(isize::MIN);
        screen.scroll(8);
        assert_eq!(screen.top, 8);
        assert_eq!(visible(&mut screen)[0], "");
        assert_eq!(screen.top, 8);
        screen.scroll(1);
        assert_eq!(visible(&mut screen)[0], "line 0");
    }

    #[test]
    fn resize_preserves_the_top_content_when_prose_rewraps() {
        let mut screen = Screen::new(11, 5);
        screen.handle(UiEvent::TextDelta(
            "0123456789abcdefghijABCDEFGHIJ".repeat(10),
        ));
        screen.layout();
        screen.scroll(isize::MIN);
        screen.scroll(6);
        let before = visible(&mut screen)[0].clone();
        screen.resize(21, 5);
        assert!(visible(&mut screen)[0].starts_with(&before));
        assert!(!screen.following);
        screen.scroll(isize::MAX);
        screen.resize(11, 8);
        assert!(screen.following);
        assert_eq!(screen.top, screen.row_count - screen.viewport_height());
    }

    #[test]
    fn short_transcript_spinner_is_inline_and_not_retained() {
        let mut screen = screen(2);
        screen.handle(UiEvent::CompletionCall);
        let rows = visible(&mut screen);
        assert_eq!(&rows[..3], &["line 0", "line 1", ""]);
        assert!(rows[3].ends_with("Working..."));
        assert_eq!(rows[4], "");
        assert_eq!(screen.top, 0);
        assert_eq!(screen.entries.len(), 1);
        assert_eq!(screen.row_count, 2);
        assert!(screen.frame_rows().last().unwrap().is_none());
        assert!(screen.tick());
        let next = visible(&mut screen);
        assert_ne!(rows[3], next[3]);
        for index in [0, 1, 2, 4] {
            assert_eq!(rows[index], next[index]);
        }
        assert_eq!(screen.top, 0);
        screen.handle(UiEvent::TextDelta("next event".into()));
        let rows = visible(&mut screen);
        assert_eq!(rows[3], "next event");
        assert!(!rows.iter().any(|row| row.contains("Working...")));
        assert_eq!(screen.entries.len(), 2);
    }

    #[test]
    fn initial_spinner_and_single_row_terminal_render_at_the_document_start() {
        for height in [1, 10] {
            let mut screen = Screen::new(40, height);
            screen.handle(UiEvent::CompletionCall);
            let rows = visible(&mut screen);
            assert!(rows[0].ends_with("Working..."));
            assert!(rows[1..].iter().all(String::is_empty));
            assert_eq!(screen.row_count, 0);
            assert_eq!(screen.top, 0);
            screen.scroll(-1);
            assert!(screen.following);
        }
    }

    #[test]
    fn overflowing_spinner_scrolls_with_content_and_ticks_do_not_move_the_viewport() {
        let mut screen = screen(20);
        screen.handle(UiEvent::CompletionCall);
        let rows = visible(&mut screen);
        assert!(rows.last().unwrap().ends_with("Working..."));
        assert!(screen.top > 0);
        assert!(screen.following);
        let top = screen.top;
        screen.scroll(-1);
        assert_eq!(screen.top, top - 1);
        assert!(!screen.following);
        let before = visible(&mut screen);
        assert!(!before.iter().any(|row| row.contains("Working...")));
        assert!(
            !screen.tick(),
            "offscreen spinner must not trigger a repaint"
        );
        assert_eq!(visible(&mut screen), before);
        assert_eq!(screen.top, top - 1);
        screen.scroll(1);
        assert!(screen.following);
        assert!(visible(&mut screen).last().unwrap().ends_with("Working..."));
        // Reattach at the actual transcript end, without having to navigate
        // through the transient separator and spinner below it.
        screen.scroll(-3);
        assert!(!screen.following);
        screen.scroll(1);
        assert!(screen.following);
    }

    #[test]
    fn spinner_transitions_do_not_move_or_reattach_a_detached_viewport() {
        let mut screen = screen(20);
        screen.handle(UiEvent::CompletionCall);
        screen.layout();
        // This position becomes the ordinary bottom when the spinner disappears.
        screen.scroll(-2);
        let top = screen.top;
        let before = visible(&mut screen);
        screen.handle(UiEvent::FinalResponse(text_rows(20)));
        assert_eq!(visible(&mut screen), before);
        assert_eq!(screen.top, top);
        assert!(!screen.following);
        screen.handle(UiEvent::CompletionCall);
        assert_eq!(visible(&mut screen), before);
        assert_eq!(screen.top, top);
        assert!(!screen.following);
        screen.complete(Some(&text_rows(20)), None);
        assert!(screen.awaiting_dismissal);
        screen.scroll(isize::MAX);
        assert!(screen.following);
        assert!(screen.awaiting_dismissal);
    }

    #[test]
    fn last_card_keeps_its_styled_bottom_padding_in_running_and_completed_frames() {
        for height in [6, 30] {
            let mut screen = Screen::new(40, height);
            screen.handle(UiEvent::ToolResult {
                name: "bash".into(),
                internal_call_id: "call".into(),
                args: r#"{"command":"echo hi"}"#.into(),
                result: "hi".into(),
                outcome: Outcome::Success,
            });
            for completed in [false, true] {
                if completed {
                    screen.complete(None, None);
                }
                let rows = screen.visible_rows();
                assert_eq!(screen.row_count, screen.entries[0].rows.len());
                let padding = screen.row_count - 1 - screen.top;
                assert!(matches!(&rows[padding], Some(RenderedRow::Card {
                    line, background: SUCCESS_BACKGROUND, ..
                }) if line.iter().all(|span| span.text.trim().is_empty())));
                if !completed {
                    assert!(
                        rows[padding + 1].is_none(),
                        "normal separator after styled padding"
                    );
                    assert!(matches!(&rows[padding + 2], Some(RenderedRow::Plain(line))
                        if line.iter().any(|span| span.text.contains("Working..."))));
                }
                screen.scroll(isize::MAX);
                assert!(screen.following);
            }
        }
    }

    #[test]
    fn status_row_stays_allocated_but_blank_while_following() {
        let mut screen = screen(20);
        assert_eq!(screen.frame_rows().len(), 6);
        assert!(screen.frame_rows()[5].is_none());
        screen.scroll(-5);
        assert!(
            matches!(&screen.frame_rows()[5], Some(RenderedRow::Plain(line))
            if line.iter().any(|span| span.text.contains("Reviewing output")))
        );
        screen.scroll(isize::MAX);
        assert!(screen.frame_rows()[5].is_none());
        screen.handle(UiEvent::CompletionCall);
        assert!(screen.frame_rows()[5].is_none());
        screen.complete(Some(&text_rows(20)), None);
        assert!(
            matches!(&screen.frame_rows()[5], Some(RenderedRow::Plain(line))
            if line.iter().any(|span| span.text.contains("Enter/q")))
        );
        assert_eq!(screen.viewport_height(), 5);
    }
}
