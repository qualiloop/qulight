//! A gate one heavy reader at a time passes: a digest being built (in a seal or before
//! it), or a query that reads several days from their rows. Each holds tens of MB at 10M
//! spans a month; one at a time keeps the server under its memory target.
//!
//! The store goes first: a query does not pass while a digest build waits, nor while the
//! store has a backlog of days to digest (see [`HeavyGate::reserve`]). A query that reads
//! unsealed days from their rows is slow, and every day digested makes the next one faster.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct State {
    held: bool,
    /// Digest builds waiting in [`HeavyGate::enter`].
    waiting: usize,
    reserved: bool,
}

/// See the module notes.
#[derive(Debug, Default)]
pub struct HeavyGate {
    st: Mutex<State>,
    freed: Condvar,
}

/// Passage through a [`HeavyGate`]; the gate opens again when it is dropped.
#[derive(Debug)]
pub struct HeavyPass(Arc<HeavyGate>);

impl Drop for HeavyPass {
    fn drop(&mut self) {
        self.0.state().held = false;
        self.0.freed.notify_all();
    }
}

impl HeavyGate {
    fn state(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until the gate is free and passes, ahead of queries (the store's way in).
    pub fn enter(self: &Arc<Self>) -> HeavyPass {
        let mut st = self.state();
        st.waiting += 1;
        while st.held {
            st = self.freed.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        st.waiting -= 1;
        st.held = true;
        HeavyPass(Arc::clone(self))
    }

    /// Waits at most `wait` for the gate (a query's way in); `None` when it stayed held,
    /// a digest build waited, or the store kept it reserved.
    pub fn enter_within(self: &Arc<Self>, wait: Duration) -> Option<HeavyPass> {
        let end = Instant::now() + wait;
        let mut st = self.state();
        while st.held || st.waiting > 0 || st.reserved {
            let left = end.checked_duration_since(Instant::now())?;
            st = self
                .freed
                .wait_timeout(st, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        st.held = true;
        Some(HeavyPass(Arc::clone(self)))
    }

    /// Keeps queries out between digest builds while `on` (the store has days waiting
    /// for their digest).
    pub fn reserve(&self, on: bool) {
        let mut st = self.state();
        if st.reserved != on {
            st.reserved = on;
            drop(st);
            self.freed.notify_all();
        }
    }

    /// Whether the store keeps queries out (see [`HeavyGate::reserve`]).
    pub fn is_reserved(&self) -> bool {
        self.state().reserved
    }

    /// Whether someone holds the gate now.
    pub fn is_held(&self) -> bool {
        self.state().held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_at_a_time() {
        let g = Arc::new(HeavyGate::default());
        let p = g.enter();
        assert!(g.is_held());
        assert!(g.enter_within(Duration::from_millis(20)).is_none());
        let g2 = Arc::clone(&g);
        let t = std::thread::spawn(move || g2.enter_within(Duration::from_secs(10)).is_some());
        std::thread::sleep(Duration::from_millis(30));
        drop(p);
        assert!(t.join().unwrap());
        assert!(!g.is_held());
    }

    #[test]
    fn the_store_goes_first() {
        let g = Arc::new(HeavyGate::default());
        g.reserve(true);
        assert!(g.enter_within(Duration::from_millis(20)).is_none());
        // The store itself passes while it holds the reservation.
        drop(g.enter());
        g.reserve(false);
        drop(g.enter_within(Duration::from_millis(20)).unwrap());
        // A waiting digest build passes before a waiting query.
        let p = g.enter();
        let g2 = Arc::clone(&g);
        let build = std::thread::spawn(move || {
            let _p = g2.enter();
            std::thread::sleep(Duration::from_millis(100));
        });
        // The build waits in `enter` before the gate opens (not a fixed sleep: a busy
        // machine can start the thread late).
        while g.state().waiting == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(p);
        assert!(g.enter_within(Duration::from_millis(30)).is_none());
        build.join().unwrap();
        assert!(g.enter_within(Duration::from_millis(30)).is_some());
    }
}
