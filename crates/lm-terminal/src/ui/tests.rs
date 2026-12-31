use super::*;
use crate::{error::Error, event::InvocationSession};

impl<O: Write, E: Write> Ui<O, E> {
    fn finish(&mut self, output: Option<&str>) -> io::Result<()> {
        self.finish_output(
            output
                .map(|text| crate::CommandOutput::Text(text.to_owned()))
                .as_ref(),
        )
    }
}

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
    ui.prompt_started = Instant::now() - Duration::from_secs(97);
    ui.start_spinner().unwrap();
    assert_synchronized_frame(&ui.stderr);
    let progress = strip_ansi(&ui.stderr);
    assert!(BRAILLE.iter().any(|frame| progress.contains(*frame)));
    assert!(progress.contains("1m37s"));
    assert!(progress.ends_with('s'));
    assert!(!progress.contains("Working"));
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
            name: "bash".into(),
            internal_call_id: "bash-1".into(),
            args: r#"{"command":"cat README.md"}"#.into(),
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
    for name in ["provisional", "bash"] {
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: "call-1".into(),
            update: ToolCallUpdate::Name(name.into()),
        })
        .unwrap();
    }

    let tool = ui.active_transcript.tools().next().unwrap();
    assert_eq!(tool.name, "bash");
}

#[test]
fn tool_argument_deltas_accumulate_until_the_complete_call() {
    let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
    for (id, fragment) in [
        ("first", r#"{"command":"#),
        ("second", r#"{"command":"b"}"#),
        ("first", r#""a"}"#),
    ] {
        ui.handle(UiEvent::ToolCallDelta {
            internal_call_id: id.into(),
            update: ToolCallUpdate::Arguments(fragment.into()),
        })
        .unwrap();
    }
    let arguments = |ui: &Ui<Vec<u8>, Vec<u8>>| {
        ui.active_transcript
            .tools()
            .map(|tool| tool.args.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(arguments(&ui), [r#"{"command":"a"}"#, r#"{"command":"b"}"#]);

    let canonical = r#"{"command":"./a"}"#;
    ui.handle(UiEvent::ToolCall {
        name: "bash".into(),
        internal_call_id: "first".into(),
        args: canonical.into(),
    })
    .unwrap();
    ui.handle(UiEvent::ToolCallDelta {
        internal_call_id: "first".into(),
        update: ToolCallUpdate::Arguments("late fragment".into()),
    })
    .unwrap();
    assert_eq!(arguments(&ui), [canonical, r#"{"command":"b"}"#]);
}

#[test]
fn interleaved_tool_calls_and_prose_keep_arrival_order() {
    let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
    ui.handle(UiEvent::ToolCallDelta {
        internal_call_id: "call-1".into(),
        update: ToolCallUpdate::Name("bash".into()),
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
        ActiveItem::Tool(first),
        ActiveItem::Prose(prose),
        ActiveItem::Tool(second),
    ] = ui.active_transcript.items.as_slice()
    else {
        panic!("expected tool, prose, tool")
    };
    assert_eq!(first.internal_call_id, "call-1");
    assert_eq!(prose, "between calls");
    assert_eq!(second.internal_call_id, "call-2");
}

#[test]
fn streamed_events_have_exactly_one_modeled_separator() {
    let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
    ui.handle(UiEvent::ToolCallDelta {
        internal_call_id: "call-1".into(),
        update: ToolCallUpdate::Name("bash".into()),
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
            update: ToolCallUpdate::Name("bash".into()),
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
        update: ToolCallUpdate::Name("bash".into()),
    })
    .unwrap();
    ui.handle(UiEvent::ToolResult {
        name: "bash".into(),
        internal_call_id: "call-1".into(),
        args: r#"{"command":"cat one"}"#.into(),
        result: "contents".into(),
        outcome: Outcome::Success,
    })
    .unwrap();
    assert!(ui.spinner_visible);

    ui.handle(UiEvent::ToolCallDelta {
        internal_call_id: "call-2".into(),
        update: ToolCallUpdate::Name("bash".into()),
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
    ui.handle(UiEvent::ToolCall {
        name: "bash".into(),
        internal_call_id: "call-1".into(),
        args: r#"{"command":"cat README.md"}"#.into(),
    })
    .unwrap();
    ui.handle(UiEvent::TextDelta("partial".into())).unwrap();
    assert!(strip_ansi(&ui.stderr).contains("cat README.md"));
    let update_start = ui.stderr.len();

    ui.handle(UiEvent::TextDelta(" tail".into())).unwrap();

    let update = strip_ansi(&ui.stderr[update_start..]);
    assert!(!update.contains("cat README.md"), "{update:?}");
    assert!(update.contains("partial tail"), "{update:?}");
}

#[test]
fn plain_terminal_output_preserves_table_spacing_and_literal_text() {
    let mut ui = Ui::with_output_format(
        Vec::new(),
        Vec::new(),
        false,
        StdoutFormat::PlainTerminal,
        80,
    );
    ui.finish(Some(
        "NAME   DESCRIPTION\ncheck  Inspect \x1b[31m<title>\x1b[0m tags\n",
    ))
    .unwrap();
    assert_eq!(
        ui.stdout,
        b"NAME   DESCRIPTION\ncheck  Inspect <title> tags\n"
    );
}

#[test]
fn final_response_renders_tables_only_in_markdown_mode() {
    let source = "| Tool | Status |\n| --- | --- |\n| read | OK |";
    for format in [
        StdoutFormat::Markdown,
        StdoutFormat::Raw,
        StdoutFormat::PlainTerminal,
    ] {
        let mut ui = Ui::with_output_format(Vec::new(), Vec::new(), false, format, 80);
        ui.handle(UiEvent::TextDelta(source.into())).unwrap();
        assert_eq!(strip_ansi(&ui.stderr), source);
        ui.handle(UiEvent::FinalResponse(source.into())).unwrap();
        let expected = match format {
            StdoutFormat::Markdown => "Tool │ Status\n─────┼───────\nread │ OK\n".to_owned(),
            _ => format!("{source}\n"),
        };
        assert_eq!(strip_ansi(&ui.stdout), expected);
    }
}

#[test]
fn terminal_markdown_is_streamed_to_stderr_and_rendered_once_on_stdout() {
    let mut ui = Ui::with_output_format(Vec::new(), Vec::new(), false, StdoutFormat::Markdown, 80);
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
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: r#"{"command":"cat a.txt"}"#.into(),
            result: "contents".into(),
            outcome: Outcome::Success,
        })
        .unwrap();
        ui.finish(Some("hello")).unwrap();
    }
    assert_eq!(String::from_utf8(stdout).unwrap(), "hello\n");
    assert_eq!(
        String::from_utf8(stderr).unwrap(),
        "hello\nbash $ cat a.txt: success\n"
    );
}

#[test]
fn redirected_interleaved_prose_and_tools_start_on_new_lines() {
    let mut ui = Ui::new(Vec::new(), Vec::new(), false, 80);
    ui.handle(UiEvent::ToolCall {
        name: "bash".into(),
        internal_call_id: "1".into(),
        args: r#"{"command":"cat one"}"#.into(),
    })
    .unwrap();
    ui.handle(UiEvent::TextDelta("between calls".into()))
        .unwrap();
    ui.handle(UiEvent::ToolCall {
        name: "bash".into(),
        internal_call_id: "2".into(),
        args: r#"{"command":"cat two"}"#.into(),
    })
    .unwrap();

    assert_eq!(
        ui.stderr,
        b"bash $ cat one: in progress\nbetween calls\nbash $ cat two: in progress\n"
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
            name: "bash".into(),
            internal_call_id: "1".into(),
            args: r#"{"command":"cat a.txt"}"#.into(),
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
        "before the tool\nbash $ cat a.txt: in progress\nafter the tool\n"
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

pub(super) fn invocation_heading() -> InvocationHeading {
    InvocationHeading {
        workspace_root: "/project".into(),
        session: Some(InvocationSession {
            id: "session-id".into(),
            created: true,
        }),
        model: "codex/test".into(),
        effort: Some(lm_core::ReasoningEffort::High),
        allow_writes: true,
        ports: vec!["8080:3000".parse().unwrap()],
        remote_ports: vec!["1234".parse().unwrap(), "15432:5432".parse().unwrap()],
        prompt: "# Expanded prompt\n\nReview **API stability**.\x1b[31m\n".into(),
        attachment_paths: vec!["/project/input.pdf".into(), "/project/a\n\x1b.pdf".into()],
        mounts: Vec::new(),
    }
}

#[tokio::test]
async fn redirected_stderr_omits_heading_but_keeps_progress() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let ui = Ui::new(&mut stdout, &mut stderr, false, 80);
    drive_with_ui(
        ScreenMode::Alternate,
        |events, _| async move {
            events.emit(UiEvent::InvocationHeading(Box::new(invocation_heading())));
            events.emit(UiEvent::TextDelta("Answer".into()));
            events.emit(UiEvent::FinalResponse("Answer".into()));
            Ok("Answer".to_owned().into())
        },
        ui,
    )
    .await
    .unwrap();
    assert_eq!(stdout, b"Answer\n");
    assert_eq!(stderr, b"Answer\n");
}

#[test]
fn attachment_only_heading_omits_empty_sections() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ui = Ui::new(&mut stdout, &mut stderr, true, 80);
    ui.handle(UiEvent::InvocationHeading(Box::new(InvocationHeading {
        session: None,
        effort: None,
        allow_writes: false,
        ports: Vec::new(),
        remote_ports: Vec::new(),
        prompt: " \n".into(),
        attachment_paths: vec!["/project/input.pdf".into()],
        ..invocation_heading()
    })))
    .unwrap();
    ui.finish(None).unwrap();
    drop(ui);
    assert!(stdout.is_empty());
    assert_eq!(
        strip_ansi(&stderr),
        "Context: /project\nSession: none\nModel: codex/test\n\nAttachments:\n- \"/project/input.pdf\"\n"
    );
}

#[test]
fn terminal_without_input_renders_heading_markdown_and_dim_labels() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ui = Ui::new(&mut stdout, &mut stderr, true, 80);
    ui.handle(UiEvent::InvocationHeading(Box::new(invocation_heading())))
        .unwrap();
    ui.handle(UiEvent::TextDelta("Answer".into())).unwrap();
    ui.finish(Some("Answer")).unwrap();
    drop(ui);
    let raw = String::from_utf8_lossy(&stderr);
    assert!(raw.contains("\x1b[2mContext:"));
    assert!(raw.contains("\x1b[1mAPI stability"));
    let plain = strip_ansi(&stderr);
    assert!(
        plain.contains("Expanded prompt\n\nReview API stability."),
        "{plain}"
    );
    assert!(plain.contains("Host ports forwarded: 1234, guest 15432 → host 5432\n"));
    assert!(plain.contains("Guest ports forwarded: host 8080 → guest 3000\n"));
    assert!(plain.contains("Session: session-id (new)\n"));
    assert!(plain.contains("Workspace writes allowed\n"));
    assert!(plain.find("Attachments:").unwrap() < plain.find("Answer").unwrap());
    assert_eq!(stdout, b"Answer\n");
}

#[tokio::test]
async fn driver_emits_the_final_response_once() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let ui = Ui::new(&mut stdout, &mut stderr, false, 80);

    drive_with_ui(
        ScreenMode::Alternate,
        |events, _cancellation| async move {
            events.emit(UiEvent::TextDelta("streamed final".into()));
            events.emit(UiEvent::FinalResponse("streamed final\n\n".into()));
            Ok("streamed final\n\n".to_owned().into())
        },
        ui,
    )
    .await
    .unwrap();

    assert_eq!(String::from_utf8(stdout).unwrap(), "streamed final\n");
    assert_eq!(String::from_utf8(stderr).unwrap(), "streamed final\n");
}

#[tokio::test]
async fn driver_keeps_partial_stream_on_failure() {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let ui = Ui::new(&mut stdout, &mut stderr, false, 80);

    let result = drive_with_ui(
        ScreenMode::Alternate,
        |events, _cancellation| async move {
            events.emit(UiEvent::TextDelta("partial response".into()));
            Err(Error::Message("persistence failed".into()))
        },
        ui,
    )
    .await;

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
        name: "bash".into(),
        internal_call_id: "1".into(),
        args: r#"{"command":"cat a.txt"}"#.into(),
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
        name: "bash".into(),
        internal_call_id: "1".into(),
        args: r#"{"command":"cat a.txt"}"#.into(),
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
fn timed_out_and_interrupted_bash_keep_live_output_in_both_terminal_modes() {
    let args = r#"{"command":"printf partial","timeout_seconds":1}"#;
    let start = || UiEvent::ToolExecutionStarted {
        name: "bash".into(),
        internal_call_id: "1".into(),
        args: args.into(),
    };
    let output = |stream, bytes: &[u8]| UiEvent::BashOutput {
        stream,
        bytes: bytes.to_vec(),
    };
    for scrollback in [false, true] {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        if scrollback {
            ui.enable_scrollback(80, 24);
        }
        ui.handle(start()).unwrap();
        ui.handle(output(BashStream::Stdout, b"partial output"))
            .unwrap();
        ui.handle(output(BashStream::Stderr, b"partial error"))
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
            result: "status: timed out after 1s\noutput:\npartial outputpartial error".into(),
            outcome: Outcome::Failure {
                kind: "other".into(),
                message: "timed out".into(),
            },
        })
        .unwrap();
        let update = strip_ansi(&ui.stderr[update_start..]);
        for text in [
            "partial output",
            "partial error",
            "Command timed out after 1s",
        ] {
            assert!(update.contains(text), "scrollback={scrollback}: {update:?}");
        }

        ui.handle(UiEvent::CompletionCall).unwrap();
        ui.handle(start()).unwrap();
        ui.handle(output(BashStream::Stdout, b"interrupted output"))
            .unwrap();
        let update_start = ui.stderr.len();
        ui.handle(UiEvent::LlmRequestRetry {
            attempt: 1,
            delay: Duration::from_secs(1),
            reason: "offline".into(),
        })
        .unwrap();
        let update = strip_ansi(&ui.stderr[update_start..]);
        for text in ["interrupted output", "unfinished", "retry #1"] {
            assert!(update.contains(text), "scrollback={scrollback}: {update:?}");
        }
    }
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
    for format in [
        StdoutFormat::Raw,
        StdoutFormat::PlainTerminal,
        StdoutFormat::Markdown,
    ] {
        let mut ui = Ui::with_output_format(Vec::new(), Vec::new(), false, format, 80);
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
        name: "bash".into(),
        internal_call_id: "failed-bash".into(),
        args: r#"{"command":"cat old.txt"}"#.into(),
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
    assert!(stderr.starts_with(
        "partial prose\nbash $ cat old.txt: in progress\nbash $ cat old.txt: unfinished\n"
    ));
    assert!(stderr.contains("Retrying in 1s (retry #1)…\nreplacement\n"));
}

#[test]
fn final_response_restores_primary_screen_before_writing_stdout() {
    let mut ui = Ui::with_output_format(Vec::new(), Vec::new(), true, StdoutFormat::Markdown, 40);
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
            stderr.contains("LLM request failed: HTTP request failed. Retrying in 4s (retry #3)…")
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

#[test]
fn scrollback_frames_use_absolute_rows_and_clear_unused_space() {
    let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
    ui.enable_scrollback(20, 6);
    ui.start().unwrap();
    ui.stderr.clear();
    ui.handle(UiEvent::TextDelta("one\ntwo\nthree".into()))
        .unwrap();
    assert_synchronized_frame(&ui.stderr);
    assert!(!ui.stderr.contains(&b'\n'));
    let rendered = String::from_utf8_lossy(&ui.stderr);
    assert_eq!(rendered.matches("\x1b[2K").count(), 6);
    assert!(rendered.contains("\x1b[6;1H"));
    assert!(ui.stdout.is_empty());
    ui.handle(UiEvent::FinalResponse("final".into())).unwrap();
    assert!(
        ui.stdout.is_empty(),
        "FinalResponse must not close interactive UI"
    );
    assert!(ui.alternate_screen_active);
    ui.complete(Some("final"), None).unwrap();
    ui.finish(Some("final")).unwrap();
    ui.finish(Some("final")).unwrap();
    assert_eq!(ui.stdout, b"final\n");
}

#[test]
fn scrollback_clips_wide_styled_rows_to_tiny_terminal_widths() {
    for width in 1..12 {
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, width);
        ui.write_screen_row(
            &RenderedRow::Card {
                line: line("界界界界界界"),
                background: RUNNING_BACKGROUND,
                foreground: CARD_FOREGROUND,
            },
            width,
        )
        .unwrap();
        assert_eq!(display_width(&strip_ansi(&ui.stderr)), width);
    }
}

#[test]
fn scrollback_following_frames_replace_previous_hints_with_progress() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
    ui.enable_scrollback(80, 6);
    ui.handle(UiEvent::TextDelta(
        (0..20).map(|i| format!("line {i}\n")).collect(),
    ))
    .unwrap();
    ui.input(Event::Key(KeyEvent::new(
        KeyCode::PageUp,
        KeyModifiers::NONE,
    )))
    .unwrap();
    assert!(String::from_utf8_lossy(&ui.stderr).contains("Reviewing output"));
    ui.stderr.clear();
    ui.input(Event::Key(KeyEvent::new(
        KeyCode::PageDown,
        KeyModifiers::NONE,
    )))
    .unwrap();
    assert_synchronized_frame(&ui.stderr);
    let output = String::from_utf8_lossy(&ui.stderr);
    assert!(!output.contains("Following output"));
    assert!(!output.contains("Reviewing output"));
    let status = output.split("\x1b[6;1H").nth(1).unwrap();
    assert!(
        status.contains("\x1b[2K"),
        "old hint must be explicitly cleared"
    );
    let status = strip_ansi(status.as_bytes());
    assert!(BRAILLE.iter().any(|frame| status.starts_with(*frame)));
    assert!(status.ends_with('s'));
    assert!(!status.contains("Working"));
    ui.stderr.clear();
    ui.handle(UiEvent::CompletionCall).unwrap();
    ui.tick().unwrap();
    ui.handle(UiEvent::TextDelta("new event".into())).unwrap();
    assert!(!String::from_utf8_lossy(&ui.stderr).contains("Following output"));
}

#[test]
fn scrollback_progress_remains_in_the_footer_when_the_next_event_arrives() {
    let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
    ui.enable_scrollback(80, 10);
    ui.handle(UiEvent::TextDelta("first event".into())).unwrap();
    ui.stderr.clear();
    ui.handle(UiEvent::CompletionCall).unwrap();
    assert_synchronized_frame(&ui.stderr);
    let output = String::from_utf8_lossy(&ui.stderr);
    let transcript_row = output
        .split("\x1b[3;1H")
        .nth(1)
        .unwrap()
        .split("\x1b[4;1H")
        .next()
        .unwrap();
    assert!(!BRAILLE.iter().any(|frame| transcript_row.contains(*frame)));
    let footer = output.split("\x1b[10;1H").nth(1).unwrap();
    assert!(BRAILLE.iter().any(|frame| footer.contains(*frame)));
    assert!(!output.contains("Working..."));

    ui.stderr.clear();
    ui.handle(UiEvent::TextDelta("next event".into())).unwrap();
    assert_synchronized_frame(&ui.stderr);
    let output = String::from_utf8_lossy(&ui.stderr);
    let replacement = output
        .split("\x1b[3;1H")
        .nth(1)
        .unwrap()
        .split("\x1b[4;1H")
        .next()
        .unwrap();
    assert!(replacement.contains("\x1b[2K"));
    assert!(replacement.contains("next event"));
    assert!(!output.contains("Working..."));
}

#[test]
fn saved_transcript_respects_roles_and_stdout_format() {
    let output = crate::CommandOutput::Transcript {
        metadata: "Model: **model**\x07\r".into(),
        turns: vec![crate::SavedTurn {
            id: 12,
            prompt: "```\n**literal**".into(),
            reply: crate::SavedReply::Response("\x1b]0;unsafe\x07**styled**\n\n".into()),
        }],
    };
    let prefix = "Model: **model**\n\n12  User:\n```\n**literal**\n\n    Assistant:\n";
    for (format, stderr_tty, expected) in [
        (StdoutFormat::PlainTerminal, false, "styled"),
        (StdoutFormat::Raw, true, "**styled**"),
    ] {
        let mut ui = Ui::with_output_format(Vec::new(), Vec::new(), stderr_tty, format, 80);
        ui.finish_output(Some(&output)).unwrap();
        let text = String::from_utf8_lossy(&ui.stdout);
        assert!(text.starts_with(prefix));
        assert_eq!(strip_ansi(&ui.stdout), format!("{prefix}{expected}\n"));
        assert!(!text.contains("unsafe"));
        assert_eq!(
            text.contains('\x1b'),
            matches!(format, StdoutFormat::PlainTerminal)
        );
        assert!(ui.stderr.is_empty());
    }
}
