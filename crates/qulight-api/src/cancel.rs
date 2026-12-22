//! Stopping a query whose client went away: the token lives in the store, so its reads
//! stop too (see [`qulight_store::cancel`]).

pub use qulight_store::cancel::{CANCELLED, Guard, Token, check, with};
