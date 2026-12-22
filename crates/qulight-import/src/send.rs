//! Sending batches: units not yet in the ledger, in requests of bounded size, recording
//! each request's units once the server accepted it.

use std::io;

use qulight_hook::Config;
use qulight_hook::otlp::{logs_request_in, traces_request_in};
use qulight_hook::transport::{SendError, Sender};
use serde_json::Value;

use crate::build::{Batch, Unit};
use crate::ledger::{Ledger, Signal};

/// Instrumentation scope of imported data.
const SCOPE: &str = "qulight.import";

/// Most spans or records per request.
const MAX_ITEMS: usize = 500;

/// Requests are split below this size; the server's default body limit is 8 MiB.
const MAX_BODY: usize = 4 * 1024 * 1024;

/// Network budget per request.
const REQUEST_TIMEOUT_MS: u64 = 30_000;

/// Totals of one run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Totals {
    pub(crate) spans: usize,
    pub(crate) logs: usize,
    /// Units skipped because the ledger has them.
    pub(crate) already: usize,
    /// Units the server refused (4xx other than 408 and 429).
    pub(crate) refused: usize,
}

/// How a batch is delivered.
pub(crate) enum Mode<'a> {
    /// Count only.
    DryRun,
    Send(&'a Config),
}

/// Why sending stopped.
#[derive(Debug)]
pub(crate) enum Stop {
    /// The server cannot be reached or is busy; the rest stays unsent.
    Unreachable(String),
    /// The ledger could not be written.
    Ledger(io::Error),
}

/// Sends the units of `batch` that the ledger does not have.
pub(crate) fn send_batch(
    batch: &Batch,
    ledger: &mut Ledger,
    mode: &Mode<'_>,
    totals: &mut Totals,
    refusals: &mut Vec<String>,
) -> Result<(), Stop> {
    let signals = [Signal::Traces, Signal::Logs];
    totals.already += batch
        .units
        .iter()
        .filter(|u| {
            signals
                .iter()
                .all(|s| items(u, *s) == 0 || ledger.contains(&u.key, *s))
        })
        .count();
    for signal in signals {
        let pending: Vec<&Unit> = batch
            .units
            .iter()
            .filter(|u| items(u, signal) > 0 && !ledger.contains(&u.key, signal))
            .collect();
        for chunk in chunks(&pending, signal) {
            match mode {
                Mode::DryRun => add(totals, signal, count(&chunk, signal)),
                Mode::Send(config) => {
                    let mut out = Out {
                        config,
                        batch,
                        signal,
                        ledger: &mut *ledger,
                        totals: &mut *totals,
                        refusals: &mut *refusals,
                    };
                    out.deliver(&chunk)?;
                }
            }
        }
    }
    Ok(())
}

fn count(units: &[&Unit], signal: Signal) -> usize {
    units.iter().map(|u| items(u, signal)).sum()
}

struct Out<'a, 'b> {
    config: &'a Config,
    batch: &'a Batch,
    signal: Signal,
    ledger: &'b mut Ledger,
    totals: &'b mut Totals,
    refusals: &'b mut Vec<String>,
}

impl Out<'_, '_> {
    /// Posts one chunk and records it, halving it first while the body is too large.
    fn deliver(&mut self, units: &[&Unit]) -> Result<(), Stop> {
        let bytes = match serde_json::to_vec(&body(self.batch, units, self.signal)) {
            Ok(b) => b,
            Err(e) => {
                self.totals.refused += units.len();
                self.refusals.push(format!("cannot encode request: {e}"));
                return Ok(());
            }
        };
        if bytes.len() > MAX_BODY && units.len() > 1 {
            let (a, b) = units.split_at(units.len() / 2);
            self.deliver(a)?;
            return self.deliver(b);
        }
        let mut config = self.config.clone();
        config.timeout_ms = REQUEST_TIMEOUT_MS;
        match Sender::new(&config).post(self.signal.name(), &bytes) {
            Ok(()) => {
                self.ledger
                    .record(units.iter().map(|u| u.key.as_str()), self.signal)
                    .map_err(Stop::Ledger)?;
                add(self.totals, self.signal, count(units, self.signal));
                Ok(())
            }
            Err(SendError::Rejected(e)) => {
                self.totals.refused += units.len();
                self.refusals.push(e);
                Ok(())
            }
            Err(SendError::Retry(e)) => Err(Stop::Unreachable(e)),
        }
    }
}

fn add(totals: &mut Totals, signal: Signal, n: usize) {
    match signal {
        Signal::Traces => totals.spans += n,
        Signal::Logs => totals.logs += n,
    }
}

fn items(u: &Unit, signal: Signal) -> usize {
    match signal {
        Signal::Traces => u.spans.len(),
        Signal::Logs => u.logs.len(),
    }
}

/// Splits units into requests of at most `MAX_ITEMS` items. A unit is never split.
fn chunks<'a>(units: &[&'a Unit], signal: Signal) -> Vec<Vec<&'a Unit>> {
    let mut out = Vec::new();
    let mut current: Vec<&Unit> = Vec::new();
    let mut n = 0;
    for u in units {
        let k = items(u, signal);
        if n + k > MAX_ITEMS && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            n = 0;
        }
        current.push(u);
        n += k;
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn body(batch: &Batch, units: &[&Unit], signal: Signal) -> Value {
    match signal {
        Signal::Traces => {
            let spans: Vec<_> = units.iter().flat_map(|u| u.spans.iter().cloned()).collect();
            traces_request_in(SCOPE, &batch.resource, &spans)
        }
        Signal::Logs => {
            let logs: Vec<_> = units.iter().flat_map(|u| u.logs.iter().cloned()).collect();
            logs_request_in(SCOPE, &batch.resource, &logs)
        }
    }
}
