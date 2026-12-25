//! The call of an async function.
//!
//! In JS it runs at once up to its first wait, on the caller's stack, and then to its end whether or not anybody waits
//! for it. A future does neither: it starts when it is polled and stops when it is dropped. Where the sample relies on
//! one of the two (a mark set before anything is awaited, a write nobody awaits, a grant that must be saved), the work
//! goes through `start`.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};

/// A started call. Await it, once or by several waiters, or drop it: the work goes on.
#[derive(Clone)]
pub struct Promise<T: Clone>(Shared<LocalBoxFuture<'static, T>>);

impl<T: Clone + 'static> Promise<T> {
    /// `Promise.resolve(value)`.
    pub fn resolved(value: T) -> Self {
        let done = std::future::ready(value).boxed_local().shared();
        // A `Shared` tells its result only once it was polled.
        let _ = done.clone().now_or_never();
        Self(done)
    }

    /// The result, when the work ended before `start` returned, or somebody has already awaited it.
    pub fn result(&self) -> Option<&T> {
        self.0.peek()
    }
}

impl<T: Clone> Future for Promise<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        self.0.poll_unpin(cx)
    }
}

/// Run `work` up to its first wait now, and the rest in a task of its own.
pub fn start<T: Clone + 'static>(work: impl Future<Output = T> + 'static) -> Promise<T> {
    let mut work = Box::pin(work);
    // The task polls it again before anything else can happen, and that poll leaves the waker that counts.
    if let Poll::Ready(value) = work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        return Promise::resolved(value);
    }
    let task = tokio::task::spawn_local(work);
    let end = async move {
        match task.await {
            Ok(value) => value,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            // The runtime is shutting down, and its tasks with it.
            Err(_) => std::future::pending().await,
        }
    };
    Promise(end.boxed_local().shared())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[tokio::test(flavor = "local")]
    async fn the_first_part_runs_at_once_and_the_rest_without_a_waiter() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        drop(start(async move {
            log.borrow_mut().push("first");
            tokio::task::yield_now().await;
            log.borrow_mut().push("second");
        }));
        assert_eq!(*seen.borrow(), ["first"]);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(*seen.borrow(), ["first", "second"]);
    }

    #[tokio::test(flavor = "local")]
    async fn a_result_is_there_at_once_when_nothing_had_to_wait() {
        assert_eq!(start(async { 7 }).result(), Some(&7));
        let waiting = start(async {
            tokio::task::yield_now().await;
            8
        });
        assert_eq!(waiting.result(), None);
        assert_eq!((waiting.clone().await, waiting.await), (8, 8));
    }
}
