//! Idle timeout for one connection, the same for HTTP/1 and HTTP/2.
//!
//! hyper closes an HTTP/2 connection only when the client does: one that stays open and
//! sends nothing (or only pings) holds a connection slot forever, so `max_connections` idle
//! clients would lock everyone else out. Each connection counts its requests in flight; once
//! it has had none for the idle timeout it is shut down gracefully (GOAWAY on HTTP/2).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

/// Requests in flight on one connection.
#[derive(Debug, Default)]
pub(crate) struct Activity {
    inflight: AtomicUsize,
    changed: Notify,
}

/// Held while a request is handled; dropping it ends the request.
pub(crate) struct Busy<'a>(&'a Activity);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_waiters();
    }
}

impl Activity {
    /// Marks a request as started.
    pub(crate) fn begin(&self) -> Busy<'_> {
        self.inflight.fetch_add(1, Ordering::AcqRel);
        self.changed.notify_waiters();
        Busy(self)
    }

    /// Returns once the connection has had no request in flight for `timeout`.
    pub(crate) async fn idle_for(&self, timeout: Duration) {
        loop {
            // Created before the check, so a change between the two is not missed.
            let changed = self.changed.notified();
            if self.inflight.load(Ordering::Acquire) == 0 {
                if tokio::time::timeout(timeout, changed).await.is_err() {
                    return;
                }
            } else {
                changed.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn idle_only_after_the_last_request_ends() {
        let a = Activity::default();
        let t = Duration::from_secs(30);
        let start = tokio::time::Instant::now();
        a.idle_for(t).await;
        assert_eq!(start.elapsed(), t);

        // A long request keeps the connection busy; the timer starts when it ends.
        let start = tokio::time::Instant::now();
        let busy = a.begin();
        let idle = a.idle_for(t);
        let end = async {
            tokio::time::sleep(Duration::from_secs(100)).await;
            drop(busy);
        };
        tokio::join!(idle, end);
        assert_eq!(start.elapsed(), Duration::from_secs(130));
    }
}
