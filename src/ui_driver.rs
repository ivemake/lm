use std::{
    future::Future,
    io::{self, IsTerminal, Write},
    time::Duration,
};

use tokio::sync::mpsc::UnboundedReceiver;

use crate::{
    cancellation::Cancellation,
    error::{Error, Result},
    event::{EventSink, ProgressEvent},
    ui::Ui,
};

/// Own application cancellation and progress rendering for one invocation.
/// The application receives the only progress sink it needs and a cancellation
/// token; this driver is the sole owner of process signal handling.
pub(crate) async fn drive<Start, F>(start: Start) -> Result<()>
where
    Start: FnOnce(EventSink, Cancellation) -> F,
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
    drive_with_ui(start, ui).await
}

/// Injectable variant used by tests and alternate front ends.
pub(crate) async fn drive_with_ui<Start, F, O, E>(start: Start, ui: Ui<O, E>) -> Result<()>
where
    Start: FnOnce(EventSink, Cancellation) -> F,
    F: Future<Output = Result<String>>,
    O: Write,
    E: Write,
{
    let (sender, events) = tokio::sync::mpsc::unbounded_channel();
    let cancellation = Cancellation::new();
    let future = start(EventSink::new(sender), cancellation.clone());
    drive_future(future, events, ui, cancellation).await
}

/// A rendering error requests cancellation and waits for application cleanup
/// before the rendering error is returned.
async fn drive_future<F, O, E>(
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
                let _ = (&mut future).await;
                break Err(interrupted);
            },
            _ = ticker.tick() => ui.tick(),
        };
        if let Err(error) = render {
            let render = render_error(error);
            cancellation.cancel();
            let _ = (&mut future).await;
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
        let cleaned = Arc::new(AtomicBool::new(false));
        let application_cleaned = cleaned.clone();
        let ui = Ui::new(Vec::new(), FailingWriter, false, 80);

        let error = drive_with_ui(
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
}
