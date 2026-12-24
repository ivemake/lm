pub(crate) mod selector;

use std::{
    future::Future,
    io::{self, IsTerminal, Write},
    pin::Pin,
    time::Duration,
};

use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, poll, read,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::{Stream, StreamExt};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::{
    cancellation::Cancellation,
    error::{Error, Result},
    event::{EventSink, ProgressEvent},
    ui::{InputAction, StdoutFormat, Ui},
};

/// Selects where interactive progress is rendered for an invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScreenMode {
    /// Render on the primary screen without switching terminal buffers.
    Primary,
    /// Confine transient progress to the terminal's alternate screen.
    Alternate,
}

#[derive(Clone, Copy)]
enum InputMode {
    Mouse,
    Selector,
}

/// Input ownership is separate from rendering so raw mode can be released
/// before the completed response is written to stdout. Drop handles every error
/// path, including partial setup and unwinding.
struct TerminalInput {
    raw: bool,
    mode: Option<InputMode>,
}

impl TerminalInput {
    fn start(mode: InputMode) -> io::Result<Self> {
        let mut guard = Self {
            raw: false,
            mode: None,
        };
        enable_raw_mode()?;
        guard.raw = true;
        guard.mode = Some(mode);
        match mode {
            InputMode::Mouse => execute!(io::stderr(), EnableMouseCapture)?,
            InputMode::Selector => {
                execute!(io::stderr(), EnterAlternateScreen, EnableBracketedPaste)?
            }
        }
        Ok(guard)
    }

    fn restore(&mut self) -> io::Result<()> {
        let mode = match self.mode {
            Some(InputMode::Mouse) => execute!(io::stderr(), DisableMouseCapture),
            Some(InputMode::Selector) => {
                execute!(io::stderr(), DisableBracketedPaste, LeaveAlternateScreen)
            }
            None => Ok(()),
        }
        .map(|()| self.mode = None);
        let raw = if self.raw {
            disable_raw_mode().map(|()| self.raw = false)
        } else {
            Ok(())
        };
        mode.and(raw)
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

type InputStream = Pin<Box<dyn Stream<Item = io::Result<Event>> + Send>>;

fn terminal_events() -> InputStream {
    let mut timer = tokio::time::interval(Duration::from_millis(16));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Box::pin(futures::stream::unfold(
        (timer, 0),
        |(mut timer, mut budget)| async move {
            loop {
                if budget == 0 {
                    timer.tick().await;
                    budget = 32;
                }
                // A zero-timeout poll never blocks the runtime. Crossterm guarantees
                // that read is nonblocking after a successful poll. No reader thread
                // can outlive the UI and consume input intended for the shell. Drain
                // short bursts promptly, but yield even under continuous mouse input.
                match poll(Duration::ZERO) {
                    Ok(true) => return Some((read(), (timer, budget - 1))),
                    Ok(false) => budget = 0,
                    Err(error) => return Some((Err(error), (timer, 0))),
                }
            }
        },
    ))
}

/// Own application cancellation, input and progress rendering for one invocation.
pub async fn drive<Start, F>(
    screen_mode: ScreenMode,
    cancellation: Cancellation,
    start: Start,
) -> Result<()>
where
    Start: FnOnce(EventSink, Cancellation) -> F,
    F: Future<Output = Result<crate::CommandOutput>>,
{
    if cancellation.is_cancelled() {
        return Err(Error::Interrupted);
    }
    let stdout_is_tty = io::stdout().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    let (width, height) = if stdout_is_tty || stderr_is_tty {
        crossterm::terminal::size().unwrap_or((80, 24))
    } else {
        (80, 24)
    };
    let stdout_format = match (stdout_is_tty, screen_mode) {
        (false, _) => StdoutFormat::Raw,
        (true, ScreenMode::Primary) => StdoutFormat::PlainTerminal,
        (true, ScreenMode::Alternate) => StdoutFormat::Markdown,
    };
    let mut ui = Ui::with_output_format(
        io::stdout(),
        io::stderr(),
        stderr_is_tty,
        stdout_format,
        usize::from(width),
    );
    let interactive =
        screen_mode == ScreenMode::Alternate && stderr_is_tty && io::stdin().is_terminal();
    let (input, guard): (InputStream, _) = if interactive {
        let guard = TerminalInput::start(InputMode::Mouse).map_err(input_error)?;
        ui.enable_scrollback(width, height);
        (terminal_events(), Some(guard))
    } else {
        (Box::pin(futures::stream::pending()), None)
    };
    drive_with_input(screen_mode, cancellation, start, ui, input, guard).await
}

/// Injectable variant used by existing renderer tests and noninteractive front ends.
#[cfg(test)]
pub(crate) async fn drive_with_ui<Start, F, O, E>(
    screen_mode: ScreenMode,
    start: Start,
    ui: Ui<O, E>,
) -> Result<()>
where
    Start: FnOnce(EventSink, Cancellation) -> F,
    F: Future<Output = Result<crate::CommandOutput>>,
    O: Write,
    E: Write,
{
    drive_with_input(
        screen_mode,
        Cancellation::new(),
        start,
        ui,
        futures::stream::pending(),
        None,
    )
    .await
}

async fn drive_with_input<Start, F, O, E, S>(
    screen_mode: ScreenMode,
    cancellation: Cancellation,
    start: Start,
    ui: Ui<O, E>,
    input: S,
    guard: Option<TerminalInput>,
) -> Result<()>
where
    Start: FnOnce(EventSink, Cancellation) -> F,
    F: Future<Output = Result<crate::CommandOutput>>,
    O: Write,
    E: Write,
    S: Stream<Item = io::Result<Event>>,
{
    let (sender, events) = tokio::sync::mpsc::unbounded_channel();
    let future = start(EventSink::new(sender), cancellation.clone());
    drive_future(future, events, ui, cancellation, screen_mode, input, guard).await
}

/// Input/rendering failures cancel and await application cleanup. Normal
/// completion may transition to review-only mode, with no agent resources held.
async fn drive_future<F, O, E, S>(
    future: F,
    mut events: UnboundedReceiver<ProgressEvent>,
    mut ui: Ui<O, E>,
    cancellation: Cancellation,
    screen_mode: ScreenMode,
    input: S,
    mut guard: Option<TerminalInput>,
) -> Result<()>
where
    F: Future<Output = Result<crate::CommandOutput>>,
    O: Write,
    E: Write,
    S: Stream<Item = io::Result<Event>>,
{
    if screen_mode == ScreenMode::Alternate {
        ui.start().map_err(render_error)?;
    }
    tokio::pin!(future);
    let mut input = Box::pin(input);
    let mut events_open = true;
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result = loop {
        // Fair selection prevents a hot progress stream from starving input.
        let update = tokio::select! {
            event = events.recv(), if events_open => match event {
                Some(event) => ui.handle(event).map_err(render_error),
                None => { events_open = false; Ok(()) },
            },
            result = &mut future => break result,
            event = input.next() => match event {
                Some(Ok(event)) => match ui.input(event).map_err(render_error) {
                    Ok(InputAction::Interrupt) => {
                        cancellation.cancel();
                        let _ = (&mut future).await;
                        break Err(Error::Interrupted);
                    }
                    Ok(_) => Ok(()),
                    Err(error) => Err(error),
                },
                Some(Err(error)) => Err(input_error(error)),
                None => Err(input_error(io::Error::new(io::ErrorKind::UnexpectedEof, "terminal input closed"))),
            },
            _ = cancellation.cancelled() => {
                let _ = (&mut future).await;
                break Err(Error::Interrupted);
            },
            _ = ticker.tick() => ui.tick().map_err(render_error),
        };
        if let Err(error) = update {
            cancellation.cancel();
            let _ = (&mut future).await;
            return Err(error);
        }
    };

    events.close();
    while let Ok(event) = events.try_recv() {
        ui.handle(event).map_err(render_error)?;
    }
    let output = result.as_ref().ok().and_then(crate::CommandOutput::text);
    let error = result.as_ref().err().map(ToString::to_string);
    let wait = ui
        .complete(output, error.as_deref())
        .map_err(render_error)?;
    // Ctrl-C remains an emergency exit, including when cancellation happened
    // while detached. Ordinary completion/errors require Enter/q when detached.
    if wait && !matches!(&result, Err(Error::Interrupted)) {
        loop {
            tokio::select! {
                event = input.next() => {
                    let event = event.ok_or_else(|| input_error(io::Error::new(
                        io::ErrorKind::UnexpectedEof, "terminal input closed")))?.map_err(input_error)?;
                    match ui.input(event).map_err(render_error)? {
                        InputAction::Dismiss | InputAction::Interrupt => break,
                        _ => {}
                    }
                }
                _ = cancellation.cancelled() => break,
            }
        }
    }
    // Drop the reader before changing terminal modes. In particular, do not
    // leave a blocked input thread consuming the shell's next keystrokes.
    drop(input);
    if let Some(guard) = &mut guard {
        guard.restore().map_err(input_error)?;
    }
    ui.finish_output(result.as_ref().ok())
        .map_err(render_error)?;
    result.map(|_| ())
}

fn render_error(error: io::Error) -> Error {
    Error::Message(format!("render UI: {error}"))
}
fn input_error(error: io::Error) -> Error {
    Error::Message(format!("terminal input: {error}"))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn primary_mode_does_not_switch_terminal_buffers() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let ui = Ui::new(&mut stdout, &mut stderr, true, 80);

        drive_with_ui(
            ScreenMode::Primary,
            |_events, _cancellation| async { Ok("status\n".to_owned().into()) },
            ui,
        )
        .await
        .unwrap();

        assert_eq!(stdout, b"status\n");
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn alternate_mode_switches_and_restores_terminal_buffers() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let ui = Ui::new(&mut stdout, &mut stderr, true, 80);

        drive_with_ui(
            ScreenMode::Alternate,
            |_events, _cancellation| async { Ok("answer\n".to_owned().into()) },
            ui,
        )
        .await
        .unwrap();

        assert_eq!(stdout, b"answer\n");
        assert_eq!(stderr, b"\x1b[?1049h\x1b[1;1H\x1b[?25h\x1b[?1049l");
    }

    #[tokio::test]
    async fn rendering_failure_cancels_and_awaits_cleanup() {
        let cleaned = Arc::new(AtomicBool::new(false));
        let application_cleaned = cleaned.clone();
        let ui = Ui::new(Vec::new(), FailingWriter, false, 80);

        let error = drive_with_ui(
            ScreenMode::Alternate,
            move |events, cancellation| async move {
                events.emit(ProgressEvent::TextDelta("partial".into()));
                cancellation.cancelled().await;
                application_cleaned.store(true, Ordering::SeqCst);
                Err(Error::Interrupted)
            },
            ui,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("render UI"));
        assert!(cleaned.load(Ordering::SeqCst));
    }

    fn keyboard(code: crossterm::event::KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    }

    fn input_channel() -> (
        tokio::sync::mpsc::UnboundedSender<io::Result<Event>>,
        InputStream,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let input = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|event| (event, receiver))
        });
        (sender, Box::pin(input))
    }

    fn review_ui<'a>(
        stdout: &'a mut Vec<u8>,
        stderr: &'a mut Vec<u8>,
    ) -> Ui<&'a mut Vec<u8>, &'a mut Vec<u8>> {
        let mut ui = Ui::new(stdout, stderr, true, 80);
        ui.enable_scrollback(80, 6);
        ui.handle(ProgressEvent::TextDelta(
            (0..20).map(|i| format!("line {i}\n")).collect(),
        ))
        .unwrap();
        ui.input(keyboard(crossterm::event::KeyCode::PageUp))
            .unwrap();
        ui
    }

    #[tokio::test]
    async fn detached_completion_waits_for_enter_or_q_even_after_scrolling_to_bottom() {
        use crossterm::event::KeyCode;
        for dismiss in [KeyCode::Enter, KeyCode::Char('q')] {
            let (sender, input) = input_channel();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let ui = review_ui(&mut stdout, &mut stderr);
            let output: String = (0..20).map(|i| format!("line {i}\n")).collect();
            {
                let response = output.clone();
                let driver = drive_with_input(
                    ScreenMode::Alternate,
                    Cancellation::new(),
                    move |events, _| async move {
                        events.emit(ProgressEvent::FinalResponse(response.clone()));
                        Ok(response.into())
                    },
                    ui,
                    input,
                    None,
                );
                tokio::pin!(driver);
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), &mut driver)
                        .await
                        .is_err()
                );
                sender.send(Ok(keyboard(KeyCode::PageDown))).unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), &mut driver)
                        .await
                        .is_err()
                );
                sender.send(Ok(keyboard(dismiss))).unwrap();
                tokio::time::timeout(Duration::from_secs(1), &mut driver)
                    .await
                    .unwrap()
                    .unwrap();
            }
            assert_eq!(stdout, output.as_bytes());
            let rendered = String::from_utf8_lossy(&stderr);
            assert!(rendered.contains("Session finished"));
            assert_eq!(rendered.matches("\x1b[?1049l").count(), 1);
        }
    }

    #[tokio::test]
    async fn final_response_and_dismissal_keys_do_not_end_a_running_application() {
        use crossterm::event::KeyCode;
        let (sender, input) = input_channel();
        let (complete, completion) = tokio::sync::oneshot::channel();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ui = Ui::new(&mut stdout, &mut stderr, true, 80);
        ui.enable_scrollback(80, 6);
        {
            let driver = drive_with_input(
                ScreenMode::Alternate,
                Cancellation::new(),
                |events, _| async move {
                    events.emit(ProgressEvent::FinalResponse("answer".into()));
                    completion.await.unwrap();
                    Ok("answer".to_owned().into())
                },
                ui,
                input,
                None,
            );
            tokio::pin!(driver);
            sender.send(Ok(keyboard(KeyCode::Enter))).unwrap();
            sender.send(Ok(keyboard(KeyCode::Char('q')))).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut driver)
                    .await
                    .is_err()
            );
            complete.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), &mut driver)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(stdout, b"answer\n");
        assert_eq!(
            String::from_utf8_lossy(&stderr)
                .matches("\x1b[?1049l")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn detached_error_preserves_the_error_after_dismissal() {
        let (sender, input) = input_channel();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let ui = review_ui(&mut stdout, &mut stderr);
        let driver = drive_with_input(
            ScreenMode::Alternate,
            Cancellation::new(),
            |_, _| async { Err(Error::Message("application failed".into())) },
            ui,
            input,
            None,
        );
        tokio::pin!(driver);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut driver)
                .await
                .is_err()
        );
        sender
            .send(Ok(keyboard(crossterm::event::KeyCode::Enter)))
            .unwrap();
        assert_eq!(driver.await.unwrap_err().to_string(), "application failed");
    }

    #[tokio::test]
    async fn terminal_input_failure_cancels_and_awaits_cleanup() {
        let cleaned = Arc::new(AtomicBool::new(false));
        let application_cleaned = cleaned.clone();
        let mut ui = Ui::new(Vec::new(), Vec::new(), true, 80);
        ui.enable_scrollback(80, 6);
        let input = futures::stream::iter([Err(io::Error::other("input failed"))]);
        let error = drive_with_input(
            ScreenMode::Alternate,
            Cancellation::new(),
            move |_, cancellation| async move {
                cancellation.cancelled().await;
                application_cleaned.store(true, Ordering::SeqCst);
                Err(Error::Interrupted)
            },
            ui,
            input,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("terminal input: input failed"));
        assert!(cleaned.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn raw_ctrl_c_cancels_without_waiting_for_dismissal() {
        let cleaned = Arc::new(AtomicBool::new(false));
        let application_cleaned = cleaned.clone();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let ui = review_ui(&mut stdout, &mut stderr);
        let input = futures::stream::iter([Ok(Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        )))]);
        let error = drive_with_input(
            ScreenMode::Alternate,
            Cancellation::new(),
            move |_, cancellation| async move {
                cancellation.cancelled().await;
                application_cleaned.store(true, Ordering::SeqCst);
                Err(Error::Interrupted)
            },
            ui,
            input,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Interrupted));
        assert!(cleaned.load(Ordering::SeqCst));
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("\x1b[?1049l"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod pty_tests;
