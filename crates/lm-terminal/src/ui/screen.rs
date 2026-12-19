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

enum ReflowAnchor {
    Markdown(ui_markdown::Position),
    Characters(usize),
    Separator,
}

impl ReflowAnchor {
    fn capture(rows: &[RenderedRow], offset: usize) -> Self {
        match rows.get(offset) {
            Some(RenderedRow::Markdown(row)) => Self::Markdown(row.position()),
            Some(_) => Self::Characters(rows[..offset].iter().map(row_characters).sum()),
            None => Self::Separator,
        }
    }

    fn resolve(&self, rows: &[RenderedRow]) -> usize {
        match self {
            Self::Markdown(position) => position.resolve(rows.iter().filter_map(|row| match row {
                RenderedRow::Markdown(row) => Some(row),
                _ => None,
            })),
            Self::Characters(characters) => {
                let mut consumed = 0;
                rows.iter()
                    .position(|row| {
                        consumed += row_characters(row);
                        consumed > *characters
                    })
                    .unwrap_or(rows.len())
            }
            Self::Separator => rows.len(),
        }
    }
}

fn row_characters(row: &RenderedRow) -> usize {
    let (RenderedRow::Plain(line) | RenderedRow::Card { line, .. }) = row else {
        unreachable!("Markdown entries have their own reflow coordinates");
    };
    line.iter()
        .map(|span| span.text.chars().count())
        .sum::<usize>()
        .max(1)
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
    // Keep the original cell even if a resize introduces earlier text above it
    // on the same display row. Explicit scrolling starts a new anchor.
    markdown_anchor: Option<ui_markdown::Position>,
    pub(super) following: bool,
    pub(super) awaiting_dismissal: bool,
    completed: bool,
    frame: usize,
    started_at: Instant,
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
            markdown_anchor: None,
            following: true,
            awaiting_dismissal: false,
            completed: false,
            frame: 0,
            started_at: Instant::now(),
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
                && tool.mark_unfinished()
            {
                entry.dirty = true;
            }
        }
        self.tools.clear();
        self.prose = None;
    }

    pub(super) fn handle(&mut self, event: UiEvent) {
        if !matches!(&event, UiEvent::LlmRequestRetry { .. }) {
            self.retry = None;
        }
        match event {
            UiEvent::InvocationHeading(heading) => {
                self.push(ActiveItem::Heading(heading::lines(&heading)));
            }
            UiEvent::CompletionCall => {
                self.tools.clear();
                self.prose = None;
            }
            UiEvent::TextDelta(delta) => {
                if delta.is_empty() {
                    return;
                }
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
            } => self.tool(internal_call_id).apply_delta(update),
            UiEvent::ToolCall {
                name,
                internal_call_id,
                args,
            } => self.tool(internal_call_id).set_call(name, args),
            UiEvent::ToolExecutionStarted {
                name,
                internal_call_id,
                args,
            } => self.tool(internal_call_id).start(name, args),
            UiEvent::ToolResult {
                name,
                internal_call_id,
                args,
                result,
                outcome,
            } => self
                .tool(internal_call_id)
                .finish(name, args, result, outcome),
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
                    tool.append_output(stream, &bytes);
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
        self.completed = true;
    }

    pub(super) fn resize(&mut self, width: u16, height: u16) {
        let width = usize::from(width).max(1);
        self.height = usize::from(height).max(1);
        let position = if self.width != width {
            let position = self.anchor.filter(|_| !self.following).map(|(index, row)| {
                let position = self.markdown_anchor.map_or_else(
                    || ReflowAnchor::capture(&self.entries[index].rows, row),
                    ReflowAnchor::Markdown,
                );
                (index, position)
            });
            self.width = width;
            for entry in &mut self.entries {
                entry.dirty = true;
            }
            position
        } else {
            // No reflow: retain the exact top row, including table decoration.
            None
        };
        self.layout_rows();
        if let Some((index, position)) = position {
            self.anchor = Some((index, position.resolve(&self.entries[index].rows)));
            self.markdown_anchor = match position {
                ReflowAnchor::Markdown(position) => Some(position),
                _ => None,
            };
        }
        // A height change alone may make the transcript fit.
        self.position_viewport(true);
    }

    fn layout_rows(&mut self) {
        self.offsets.clear();
        let mut count = 0;
        for entry in &mut self.entries {
            if entry.dirty {
                entry.rows = entry.item.render(self.width);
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

    fn display_bottom(&self) -> usize {
        self.row_count.saturating_sub(self.viewport_height())
    }

    fn layout(&mut self) {
        let previous_count = self.row_count;
        self.layout_rows();
        self.position_viewport(previous_count != self.row_count);
    }

    fn position_viewport(&mut self, clamp: bool) {
        let bottom = self.display_bottom();
        if self.following {
            self.top = bottom;
        } else {
            if let Some((entry, offset)) = self.anchor
                && let Some(start) = self.offsets.get(entry)
            {
                self.top = start + offset.min(self.entries[entry].rows.len());
            }
            if clamp {
                self.top = self.top.min(bottom);
                self.following = self.top == bottom;
            }
        }
        self.remember_anchor();
    }

    fn remember_anchor(&mut self) {
        let anchor = self
            .offsets
            .iter()
            .enumerate()
            .rev()
            .find(|(_, start)| **start <= self.top)
            .map(|(index, start)| (index, self.top - start));
        if self.following || anchor != self.anchor {
            self.markdown_anchor = None;
        }
        self.anchor = anchor;
    }

    pub(super) fn scroll(&mut self, amount: isize) {
        self.layout();
        self.markdown_anchor = None;
        let bottom = self.display_bottom();
        self.top = self.top.saturating_add_signed(amount).min(bottom);
        self.following = self.top == bottom;
        if self.following {
            self.top = bottom;
        }
        self.remember_anchor();
    }

    pub(super) fn tick(&mut self) -> bool {
        if !self.completed && self.following && self.height > 1 {
            self.frame = (self.frame + 1) % BRAILLE.len();
            true
        } else {
            false
        }
    }

    pub(super) fn visible_rows(&mut self) -> Vec<Option<RenderedRow>> {
        self.layout();
        (self.top..self.top + self.viewport_height())
            .map(|row| {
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
            Some(format!(
                "{} {}",
                BRAILLE[self.frame],
                format_elapsed(self.started_at.elapsed())
            ))
        }
    }

    /// Compose a complete frame before painting. The status row stays allocated
    /// so progress and hint transitions cannot resize the viewport, and every
    /// replaced status is explicitly cleared by the painter.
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
                Some(RenderedRow::Markdown(row)) => row.text().collect(),
                Some(RenderedRow::Plain(line) | RenderedRow::Card { line, .. }) => {
                    line.iter().map(|span| span.text.as_str()).collect()
                }
                None => String::new(),
            })
            .collect()
    }

    #[test]
    fn invocation_heading_scrolls_and_reflows_with_the_transcript() {
        let mut screen = Screen::new(80, 10);
        let heading = super::super::tests::invocation_heading();
        screen.handle(UiEvent::InvocationHeading(Box::new(heading)));
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        let tail = visible(&mut screen);
        assert!(tail.iter().any(|row| row == "line 19"));
        assert!(!tail.iter().any(|row| row.contains("Context:")));

        screen.scroll(isize::MIN);
        let wide = visible(&mut screen);
        assert_eq!(wide.first().unwrap(), "Context: /project");
        assert_eq!(wide[1], "Session: session-id (new)");
        assert!(wide.iter().any(|row| row == "Expanded prompt"));
        let wide_rows = screen.entries[0].rows.len();

        screen.resize(18, 8);
        assert_eq!(visible(&mut screen).first().unwrap(), "Context: /project");
        assert!(screen.entries[0].rows.len() > wide_rows);
        assert!(!screen.following);
    }

    #[test]
    fn resizing_a_prompt_table_keeps_the_same_data_row_in_view() {
        let mut screen = Screen::new(60, 6);
        let mut heading = super::super::tests::invocation_heading();
        heading.prompt = "\
| Name | Details | Status |
| --- | --- | --- |
| read | Read configuration from the workspace | OK |
| edit | Update configuration in the workspace | OK |
| test | Run tests | OK |"
            .into();
        screen.handle(UiEvent::InvocationHeading(Box::new(heading)));
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        scroll_to(&mut screen, "edit │");
        screen.resize(22, 6);
        assert_eq!(visible(&mut screen)[0], "edit │ Update │ OK");
        screen.resize(18, 6);
        assert_eq!(visible(&mut screen)[0], "edit │ Update");
        screen.resize(60, 6);
        assert!(visible(&mut screen)[0].starts_with("edit │ Update configuration"));
        assert!(!screen.following);
    }

    fn scroll_to(screen: &mut Screen, prefix: &str) {
        screen.scroll(isize::MIN);
        while !visible(screen)[0].starts_with(prefix) {
            assert!(!screen.following, "could not reach {prefix:?}");
            screen.scroll(1);
        }
    }

    #[test]
    fn resizing_a_wrapped_table_keeps_the_same_cell_content_in_view() {
        let mut screen = Screen::new(28, 6);
        let mut heading = super::super::tests::invocation_heading();
        let words: String = (0..100).map(|i| format!("p{i:03} ")).collect();
        // Extra columns force the compact layout at width 14. Both long cells
        // wrap in the grid, but the left one ends well before p080.
        heading.prompt = format!(
            "| Key | Details | OK |\n| --- | --- | --- |\n| abcdefghijklmnop | {words} | yes |"
        );
        screen.handle(UiEvent::InvocationHeading(Box::new(heading)));
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        screen.scroll(isize::MIN);
        while !visible(&mut screen)[0].contains("p080") {
            assert!(!screen.following, "could not reach p080");
            screen.scroll(1);
        }
        let original = visible(&mut screen)[0].clone();
        screen.resize(28, 7);
        assert_eq!(visible(&mut screen)[0], original);
        for width in [29, 14, 28] {
            screen.resize(width, 7);
            assert!(
                visible(&mut screen)[0].contains("p080"),
                "width {width}: {:?}",
                visible(&mut screen)[0]
            );
        }
        assert_eq!(visible(&mut screen)[0], original);
        assert!(!screen.following);
    }

    #[test]
    fn compact_reflow_keeps_the_cell_after_a_long_value_in_view() {
        let mut screen = Screen::new(18, 6);
        let mut heading = super::super::tests::invocation_heading();
        heading.prompt = format!(
            "| Name | Details | Status |\n|---|---|---|\n| read | {} | completed-test |",
            "x".repeat(150),
        );
        screen.handle(UiEvent::InvocationHeading(Box::new(heading)));
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        scroll_to(&mut screen, "┊│ completed-test");
        screen.resize(17, 6);
        assert_eq!(visible(&mut screen)[..2], ["┊│ completed-tes", "┊ t"]);
        screen.resize(100, 6);
        assert!(visible(&mut screen)[0].contains("completed-test"));
        screen.resize(18, 6);
        assert_eq!(visible(&mut screen)[0], "┊│ completed-test");
        assert!(!screen.following);
    }

    #[test]
    fn reflow_preserves_a_compact_table_row_and_text_after_the_table() {
        let mut screen = Screen::new(18, 6);
        let mut heading = super::super::tests::invocation_heading();
        heading.prompt = format!(
            "| {} | Name | Note |\n| --- | --- | --- |\n{}target | b | c\n\nAfter the table.\n",
            "X".repeat(400),
            "other\n".repeat(50),
        );
        screen.handle(UiEvent::InvocationHeading(Box::new(heading)));
        screen.handle(UiEvent::TextDelta(text_rows(20)));

        scroll_to(&mut screen, "target │ b │ c");
        screen.resize(60, 6);
        assert!(visible(&mut screen)[0].starts_with("target "));
        screen.resize(18, 6);
        assert_eq!(visible(&mut screen)[0], "target │ b │ c");
        scroll_to(&mut screen, "After the table.");
        screen.resize(60, 6);
        assert_eq!(visible(&mut screen)[0], "After the table.");
    }

    #[test]
    fn resizing_a_wrapped_quote_keeps_the_same_prompt_text_in_view() {
        let mut screen = Screen::new(28, 5);
        let mut heading = super::super::tests::invocation_heading();
        let words: String = (0..100).map(|i| format!("p{i:03} ")).collect();
        heading.prompt = format!("> {words}");
        screen.handle(UiEvent::InvocationHeading(Box::new(heading)));
        screen.handle(UiEvent::TextDelta(text_rows(20)));
        screen.scroll(isize::MIN);
        while !visible(&mut screen)[0].starts_with("│ p050 ") {
            assert!(
                !screen.following,
                "could not scroll to the middle of the quote"
            );
            screen.scroll(1);
        }

        screen.resize(18, 5);
        let rows = visible(&mut screen);
        assert!(rows[0].contains("p050"), "{rows:?}");
        assert!(!screen.following);
    }

    #[test]
    fn elapsed_time_is_compact() {
        assert_eq!(format_elapsed(Duration::ZERO), "0s");
        assert_eq!(format_elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1m0s");
        assert_eq!(format_elapsed(Duration::from_secs(97)), "1m37s");
        assert_eq!(format_elapsed(Duration::from_secs(3723)), "1h2m3s");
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
        let arguments = |fragment: &str| UiEvent::ToolCallDelta {
            internal_call_id: "broken".into(),
            update: ToolCallUpdate::Arguments(fragment.into()),
        };
        screen.handle(arguments("incomplete"));
        screen.handle(retry(1));
        screen.handle(retry(2));
        assert_eq!(screen.entries.len(), 3);
        assert!(
            matches!(&screen.entries[1].item, ActiveItem::Tool(tool) if matches!(tool.state, ActiveToolState::Unfinished))
        );
        screen.handle(UiEvent::Warning("warning".into()));
        screen.handle(retry(3));
        assert_eq!(screen.entries.len(), 5);
        screen.handle(arguments("fresh"));
        assert_eq!(screen.tool("broken".into()).args, "fresh");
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
    fn progress_is_in_the_footer_and_not_the_transcript() {
        let mut screen = screen(2);
        screen.started_at = Instant::now() - Duration::from_secs(97);
        screen.handle(UiEvent::CompletionCall);
        let rows = visible(&mut screen);
        assert_eq!(&rows[..2], &["line 0", "line 1"]);
        assert!(rows[2..].iter().all(String::is_empty));
        assert_eq!(screen.top, 0);
        assert_eq!(screen.entries.len(), 1);
        assert_eq!(screen.row_count, 2);
        let footer = screen.footer().unwrap();
        assert!(BRAILLE.contains(&footer.chars().next().unwrap()));
        assert!(footer.contains("1m37s"));
        assert!(footer.ends_with('s'));
        assert!(!footer.contains("Working"));
        assert!(screen.tick());
        assert_ne!(footer, screen.footer().unwrap());
        assert_eq!(visible(&mut screen), rows);
        screen.handle(UiEvent::TextDelta("next event".into()));
        assert_eq!(visible(&mut screen)[3], "next event");
        assert_eq!(screen.entries.len(), 2);
    }

    #[test]
    fn empty_and_single_row_terminals_keep_progress_out_of_content() {
        for height in [1, 10] {
            let mut screen = Screen::new(40, height);
            screen.handle(UiEvent::CompletionCall);
            assert!(visible(&mut screen).iter().all(String::is_empty));
            assert_eq!(screen.row_count, 0);
            assert_eq!(screen.top, 0);
            assert_eq!(screen.footer().is_some(), height > 1);
            assert_eq!(screen.tick(), height > 1);
            screen.scroll(-1);
            assert!(screen.following);
        }
    }

    #[test]
    fn footer_ticks_do_not_move_the_viewport_and_pause_while_reviewing() {
        let mut screen = screen(20);
        let top = screen.top;
        assert!(screen.following);
        assert!(screen.tick());
        assert_eq!(screen.top, top);
        screen.scroll(-1);
        assert_eq!(screen.top, top - 1);
        assert!(!screen.following);
        let before = visible(&mut screen);
        assert!(!screen.tick(), "hidden progress must not trigger a repaint");
        assert_eq!(visible(&mut screen), before);
        assert!(screen.footer().unwrap().contains("Reviewing output"));
        screen.scroll(1);
        assert!(screen.following);
        assert!(screen.tick());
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
                if padding + 1 < rows.len() {
                    assert!(
                        rows[padding + 1].is_none(),
                        "progress must not occupy transcript space"
                    );
                }
                screen.scroll(isize::MAX);
                assert!(screen.following);
            }
        }
    }

    #[test]
    fn status_row_stays_allocated_and_shows_progress_while_following() {
        let mut screen = screen(20);
        assert_eq!(screen.frame_rows().len(), 6);
        assert!(
            matches!(&screen.frame_rows()[5], Some(RenderedRow::Plain(line))
            if line.iter().any(|span| BRAILLE.iter().any(|frame| span.text.starts_with(*frame))))
        );
        screen.scroll(-5);
        assert!(
            matches!(&screen.frame_rows()[5], Some(RenderedRow::Plain(line))
            if line.iter().any(|span| span.text.contains("Reviewing output")))
        );
        screen.scroll(isize::MAX);
        assert!(screen.frame_rows()[5].is_some());
        screen.handle(UiEvent::CompletionCall);
        assert!(screen.frame_rows()[5].is_some());
        screen.complete(Some(&text_rows(20)), None);
        assert!(
            matches!(&screen.frame_rows()[5], Some(RenderedRow::Plain(line))
            if line.iter().any(|span| span.text.contains("Enter/q")))
        );
        assert_eq!(screen.viewport_height(), 5);
    }
}
