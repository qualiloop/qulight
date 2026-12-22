//! Model calls stored in the last minute, by provider response id, so one call recorded by
//! two instrumentations that send it in separate requests (the Anthropic SDK's own span
//! and an `OpenLLMetry` span, with batching off) is counted once. The normaliser does the
//! same within one request (see `qulight_normalise::tree::resolve_trace`).
//!
//! Memory: at most [`MAX_CALLS`] entries of a few words each; entries older than
//! [`WINDOW_NS`] (by time received) are dropped, and the maps shrink back when idle.

use qulight_normalise::model::CallScope;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

/// Most calls remembered.
pub(crate) const MAX_CALLS: usize = 2048;
/// How long a call is remembered: the two records of one call are sent within the export
/// delay of their processors (5 s by default).
pub(crate) const WINDOW_NS: u64 = 60_000_000_000;

/// Calls stored lately: a hash of project and response id, to a hash of the span's ids
/// and the time received.
#[derive(Debug, Default)]
pub(crate) struct RecentCalls {
    by_id: HashMap<u64, (u64, CallScope)>,
    order: VecDeque<(u64, u64)>,
}

fn key(project: i64, response_id: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    project.hash(&mut h);
    response_id.hash(&mut h);
    h.finish()
}

fn ids(trace_id: &[u8; 16], span_id: [u8; 8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    trace_id.hash(&mut h);
    span_id.hash(&mut h);
    h.finish()
}

impl RecentCalls {
    /// Whether another span with the same response id was stored in the last minute (the
    /// same span sent again is not another span). Remembers this one when it is the first.
    pub(crate) fn seen_other(
        &mut self,
        project: i64,
        response_id: &str,
        scope: CallScope,
        trace_id: &[u8; 16],
        span_id: [u8; 8],
        received: u64,
    ) -> bool {
        self.expire(received);
        let k = key(project, response_id);
        let me = ids(trace_id, span_id);
        if let Some((first, seen)) = self.by_id.get_mut(&k) {
            if seen.matches(scope) {
                return *first != me;
            }
            *first = me;
            *seen = scope;
            return false;
        }
        if self.order.len() >= MAX_CALLS
            && let Some((old, _)) = self.order.pop_front()
        {
            self.by_id.remove(&old);
        }
        self.by_id.insert(k, (me, scope));
        self.order.push_back((k, received));
        false
    }

    /// Drops calls received more than [`WINDOW_NS`] before `now`; gives memory back when
    /// few are left.
    pub(crate) fn expire(&mut self, now: u64) {
        while let Some(&(k, at)) = self.order.front() {
            if at.saturating_add(WINDOW_NS) >= now {
                break;
            }
            self.order.pop_front();
            self.by_id.remove(&k);
        }
        if self.by_id.capacity() > 64 && self.by_id.len() * 4 < self.by_id.capacity() {
            self.by_id.shrink_to_fit();
            self.order.shrink_to_fit();
        }
    }

    /// Calls remembered.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_id.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_seen_twice_is_a_duplicate_within_the_window() {
        let mut r = RecentCalls::default();
        let (t, a, b) = ([1; 16], [1; 8], [2; 8]);
        assert!(!r.seen_other(1, "msg_1", CallScope::default(), &t, a, 10));
        // Sent again: the same span, not a duplicate.
        assert!(!r.seen_other(1, "msg_1", CallScope::default(), &t, a, 20));
        assert!(r.seen_other(1, "msg_1", CallScope::default(), &t, b, 30));
        // Another project, another id: not the same call.
        assert!(!r.seen_other(2, "msg_1", CallScope::default(), &t, b, 30));
        assert!(!r.seen_other(1, "msg_2", CallScope::default(), &t, b, 30));
        // After the window it is forgotten.
        assert!(!r.seen_other(1, "msg_1", CallScope::default(), &t, b, 40 + WINDOW_NS));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn the_map_is_bounded() {
        let mut r = RecentCalls::default();
        for i in 0..(MAX_CALLS as u64 * 3) {
            r.seen_other(1, &i.to_string(), CallScope::default(), &[1; 16], [1; 8], 5);
        }
        assert_eq!(r.len(), MAX_CALLS);
        r.expire(10 + WINDOW_NS);
        assert_eq!(r.len(), 0);
        assert!(r.by_id.capacity() <= 64);
    }
}
