//! Stopping a read whose caller went away.
//!
//! A query runs on a blocking thread; the request's future only waits for it. When the
//! client closes the connection, the server drops that future, and a [`Guard`] in it marks
//! the query's [`Token`]. The read checks the token of its thread with [`check`] as it
//! goes (per row group and per file in the store, per row and per digest entry in the
//! query) and stops with an error nobody will see.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Error, Result};

/// Set once the client of a query is gone.
#[derive(Debug, Clone, Default)]
pub struct Token(Arc<AtomicBool>);

impl Token {
    /// A new, not cancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the query as cancelled.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether the query was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// A guard that cancels the token when dropped, unless it was disarmed.
    #[must_use]
    pub fn guard(&self) -> Guard {
        Guard(Some(self.clone()))
    }
}

/// Cancels its token when dropped (the request's future was dropped: the client went
/// away), unless [`Guard::disarm`] was called first.
#[derive(Debug)]
pub struct Guard(Option<Token>);

impl Guard {
    /// The query finished: dropping the guard no longer cancels.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            t.cancel();
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Token>> = const { RefCell::new(None) };
}

/// Runs `f` with `token` as the current thread's token, so [`check`] in it sees the
/// cancellation.
pub fn with<R>(token: &Token, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<Token>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let old = self.0.take();
            CURRENT.with(|c| *c.borrow_mut() = old);
        }
    }
    let old = CURRENT.with(|c| c.borrow_mut().replace(token.clone()));
    let _reset = Reset(old);
    f()
}

/// Message of the error a cancelled query stops with.
pub const CANCELLED: &str = "cancelled: the client went away";

/// Fails when the current thread's query was cancelled.
///
/// # Errors
///
/// [`Error::Invalid`] with [`CANCELLED`].
pub fn check() -> Result<()> {
    if CURRENT.with(|c| c.borrow().as_ref().is_some_and(Token::is_cancelled)) {
        return Err(Error::Invalid(CANCELLED.to_owned()));
    }
    Ok(())
}
