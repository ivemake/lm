/// Cooperative cancellation shared by the UI driver and invocation owner.
pub use tokio_util::sync::CancellationToken as Cancellation;

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Wake, Waker},
    };

    use super::*;

    #[derive(Default)]
    struct Notified(AtomicBool);

    impl Wake for Notified {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn cancellation_wakes_existing_waiters_and_is_sticky() {
        let token = Cancellation::new();
        let clone = token.clone();
        let first = Arc::new(Notified::default());
        let second = Arc::new(Notified::default());
        let first_waker = Waker::from(first.clone());
        let second_waker = Waker::from(second.clone());
        let mut wait = pin!(token.cancelled());
        let mut other_wait = pin!(clone.cancelled());
        let mut cx = Context::from_waker(&first_waker);
        let mut other_cx = Context::from_waker(&second_waker);
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        assert!(other_wait.as_mut().poll(&mut other_cx).is_pending());
        assert!(!token.is_cancelled());

        clone.cancel();
        assert!(token.is_cancelled());
        assert!(first.0.load(Ordering::Relaxed));
        assert!(second.0.load(Ordering::Relaxed));
        assert!(wait.as_mut().poll(&mut cx).is_ready());
        assert!(other_wait.as_mut().poll(&mut other_cx).is_ready());
        assert!(pin!(token.cancelled()).poll(&mut cx).is_ready());
    }
}
