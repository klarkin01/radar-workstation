//! Blocking on one future, std only and without `unsafe`: poll it, and park
//! the calling thread until its waker unparks it. Used where a synchronous
//! caller has one async API to drive (wgpu's adapter and device requests in
//! `render`), so it needs no runtime.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake};
use std::thread::{self, Thread};

/// Wakes by unparking the thread blocked in [`block_on`].
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs `f` to completion on the calling thread. A spurious unpark only
/// costs one more poll; a wake that lands before the park is not lost, since
/// `unpark` leaves a token that the next `park` consumes.
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Arc::new(Unpark(thread::current())).into();
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = f.as_mut().poll(&mut cx) {
            return output;
        }
        thread::park();
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_ready_future_returns_its_value() {
        assert_eq!(block_on(async { 42 }), 42);
    }

    /// Ready once `done` is set; registers its waker for whoever sets it.
    struct Flag {
        state: Arc<Mutex<(bool, Option<std::task::Waker>)>>,
    }

    impl Future for Flag {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut state = self.state.lock().unwrap();
            if state.0 {
                Poll::Ready(())
            } else {
                state.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    #[test]
    fn a_future_woken_from_another_thread_completes() {
        let state = Arc::new(Mutex::new((false, None::<std::task::Waker>)));
        let setter = Arc::clone(&state);
        let start = Instant::now();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let waker = {
                let mut s = setter.lock().unwrap();
                s.0 = true;
                s.1.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        });
        block_on(Flag { state });
        assert!(start.elapsed() >= Duration::from_millis(20));
        handle.join().unwrap();
    }

    /// Pending `n` times, waking itself each time before it is ready.
    struct SpuriousThenReady(u32);

    impl Future for SpuriousThenReady {
        type Output = u32;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
            if self.0 == 0 {
                return Poll::Ready(7);
            }
            self.0 -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    #[test]
    fn a_future_that_wakes_itself_spuriously_still_completes() {
        assert_eq!(block_on(SpuriousThenReady(5)), 7);
    }
}
