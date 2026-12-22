//! Fault injection for crash tests: every step that changes files asks [`Faults`]
//! first, and a plan can make the n-th step fail. After the first failure every later
//! step fails too, as if the process had died there; the test then drops the engine and
//! opens the folder again to check recovery.

use std::fmt;
use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

#[derive(Debug, Default)]
struct Plan {
    /// 1-based number of the step that fails; 0 never fails.
    fail_at: u64,
    seen: u64,
    fired: bool,
    steps: Vec<&'static str>,
}

/// Called with the name of each step as it is reached, before the plan is asked (tests
/// use it to hold a step while another thread acts).
pub type StepHook = Arc<dyn Fn(&'static str) + Send + Sync>;

/// A fault plan. [`Faults::none`] (the default) never fails and costs one branch.
#[derive(Default)]
pub struct Faults(Option<Mutex<Plan>>, Option<StepHook>);

impl fmt::Debug for Faults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Faults")
            .field("plan", &self.0)
            .field("hook", &self.1.is_some())
            .finish()
    }
}

impl Faults {
    /// Never fails.
    #[must_use]
    pub fn none() -> Self {
        Self(None, None)
    }

    /// Counts steps without failing (to learn how many steps a scenario has).
    #[must_use]
    pub fn count() -> Self {
        Self(Some(Mutex::new(Plan::default())), None)
    }

    /// The `n`-th step (1-based) and every step after it fail.
    #[must_use]
    pub fn fail_at(n: u64) -> Self {
        Self(
            Some(Mutex::new(Plan {
                fail_at: n,
                ..Plan::default()
            })),
            None,
        )
    }

    /// Never fails; calls `hook` at every step, on the thread that reached it, with no
    /// lock of the engine's held by this plan.
    #[must_use]
    pub fn hook(hook: StepHook) -> Self {
        Self(None, Some(hook))
    }

    fn hit(&self, step: &'static str) -> bool {
        if let Some(h) = &self.1 {
            h(step);
        }
        let Some(m) = &self.0 else { return false };
        let mut p = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        p.seen += 1;
        p.steps.push(step);
        if p.fired || (p.fail_at > 0 && p.seen >= p.fail_at) {
            p.fired = true;
            return true;
        }
        false
    }

    /// Fails when the plan says this step fails.
    ///
    /// # Errors
    ///
    /// [`Error::Fault`] naming the step.
    pub fn check(&self, step: &'static str) -> Result<()> {
        if self.hit(step) {
            Err(Error::Fault(step))
        } else {
            Ok(())
        }
    }

    /// Before the last write of a file: when this step fails, half of `tail` is written
    /// and flushed first, leaving a torn file behind.
    pub(crate) fn torn(&self, step: &'static str, w: &mut impl Write, tail: &[u8]) -> Result<()> {
        if self.hit(step) {
            let _ = w.write_all(&tail[..tail.len() / 2]);
            let _ = w.flush();
            return Err(Error::Fault(step));
        }
        Ok(())
    }

    /// Before the writes of a file of `len` bytes: when this step fails, how many bytes to
    /// write and flush before failing with [`Error::Fault`], leaving a torn file behind
    /// (as [`Self::torn`] does for a file written in one piece).
    pub(crate) fn tear(&self, step: &'static str, len: u64) -> Option<u64> {
        self.hit(step).then_some(len / 2)
    }

    /// Steps seen so far, in order.
    #[must_use]
    pub fn steps(&self) -> Vec<&'static str> {
        self.0.as_ref().map_or_else(Vec::new, |m| {
            m.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .steps
                .clone()
        })
    }

    /// True once a fault has fired.
    #[must_use]
    pub fn fired(&self) -> bool {
        self.0.as_ref().is_some_and(|m| {
            m.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fired
        })
    }
}
