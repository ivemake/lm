use std::{
    future::Future,
    io::{self, IsTerminal, Write},
    time::Duration,
};

use tokio::sync::mpsc::UnboundedReceiver;

use crate::{
    cancellation::Cancellation,
    error::{Error, Result},
    event::ProgressEvent,
    ui::Ui,
};

/// Drive application execution while rendering transient progress on stderr and
/// writing the completed final response to stdout after restoring the terminal.
pub async fn drive<F>(
    future: F,
    events: UnboundedReceiver<ProgressEvent>,
    cancellation: Cancellation,
) -> Result<()>
where
    F: Future<Output = Result<String>>,
{
    let stdout_is_tty = std::io::stdout().is_terminal();
    let stderr_is_tty = std::io::stderr().is_terminal();
    let width = if stdout_is_tty || stderr_is_tty {
        crossterm::terminal::size()
            .map(|(columns, _)| usize::from(columns))
            .unwrap_or(80)
    } else {
        80
    };
    let ui = Ui::with_markdown(
        std::io::stdout(),
        std::io::stderr(),
        stderr_is_tty,
        stdout_is_tty,
        width,
    );
    drive_with_ui_control(future, events, ui, cancellation).await
}

/// Injectable variant used by tests and alternate front ends.
pub async fn drive_with_ui<F, O, E>(
    future: F,
    events: UnboundedReceiver<ProgressEvent>,
    ui: Ui<O, E>,
) -> Result<()>
where
    F: Future<Output = Result<String>>,
    O: Write,
    E: Write,
{
    drive_with_ui_control(future, events, ui, Cancellation::new()).await
}

/// Drive a UI with cancellation wired to the invocation owner. A rendering
/// error requests cancellation and waits for application cleanup before the
/// rendering error is returned.
pub async fn drive_with_ui_control<F, O, E>(
    future: F,
    mut events: UnboundedReceiver<ProgressEvent>,
    mut ui: Ui<O, E>,
    cancellation: Cancellation,
) -> Result<()>
where
    F: Future<Output = Result<String>>,
    O: Write,
    E: Write,
{
    ui.start().map_err(render_error)?;
    tokio::pin!(future);
    let await_cleanup_on_cancel = cancellation.has_other_handles();
    let mut events_open = true;
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result = loop {
        let render = tokio::select! {
            biased;
            event = events.recv(), if events_open => match event {
                Some(event) => ui.handle(event),
                None => { events_open = false; Ok(()) },
            },
            result = &mut future => break result,
            signal = tokio::signal::ctrl_c() => {
                let interrupted = match signal {
                    Ok(()) => Error::Interrupted,
                    Err(error) => Error::Message(format!("listen for interrupt: {error}")),
                };
                cancellation.cancel();
                if await_cleanup_on_cancel {
                    let _ = (&mut future).await;
                }
                break Err(interrupted);
            },
            _ = ticker.tick() => ui.tick(),
        };
        if let Err(error) = render {
            let render = render_error(error);
            cancellation.cancel();
            if await_cleanup_on_cancel {
                let _ = (&mut future).await;
            }
            return Err(render);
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
    async fn rendering_failure_cancels_and_awaits_cleanup() {
        let cancellation = Cancellation::new();
        let application_cancellation = cancellation.clone();
        let cleaned = Arc::new(AtomicBool::new(false));
        let application_cleaned = cleaned.clone();
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let future = async move {
            sender
                .send(ProgressEvent::TextDelta("partial".into()))
                .unwrap();
            application_cancellation.cancelled().await;
            application_cleaned.store(true, Ordering::SeqCst);
            Err(Error::Interrupted)
        };
        let ui = Ui::new(Vec::new(), FailingWriter, false, 80);

        let error = drive_with_ui_control(future, events, ui, cancellation)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("render UI"));
        assert!(cleaned.load(Ordering::SeqCst));
    }
}
