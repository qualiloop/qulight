//! Illustrative prices used to fill cost fields in synthetic data.
//!
//! These are made-up round numbers in three tiers. They are NOT vendor prices and must not be
//! used for billing or quoted as real; they only give cost attributes plausible magnitudes.

use crate::model::Usage;

/// USD per million tokens: uncached input, output, cache read, cache write.
#[derive(Debug, Clone, Copy)]
pub struct Tier {
    /// Uncached input.
    pub input: f64,
    /// Output.
    pub output: f64,
    /// Cache read.
    pub cache_read: f64,
    /// Cache write.
    pub cache_write: f64,
}

const LARGE: Tier = Tier {
    input: 3.0,
    output: 15.0,
    cache_read: 0.3,
    cache_write: 3.75,
};
const MID: Tier = Tier {
    input: 1.25,
    output: 10.0,
    cache_read: 0.125,
    cache_write: 1.5,
};
const SMALL: Tier = Tier {
    input: 0.25,
    output: 1.25,
    cache_read: 0.025,
    cache_write: 0.3,
};
const FREE: Tier = Tier {
    input: 0.0,
    output: 0.0,
    cache_read: 0.0,
    cache_write: 0.0,
};

/// Tier for a model name.
#[must_use]
pub fn tier(model: &str) -> Tier {
    if model.contains("llama") {
        FREE
    } else if model.contains("mini") || model.contains("haiku") || model.contains("flash") {
        SMALL
    } else if model.contains("gpt-5") || model.contains("gemini") || model.contains("gpt-4.1") {
        MID
    } else {
        LARGE
    }
}

/// Illustrative cost of a call, rounded to 1e-8 USD.
#[must_use]
pub fn cost(model: &str, u: &Usage) -> f64 {
    let t = tier(model);
    #[allow(
        clippy::cast_precision_loss,
        reason = "token counts are far below 2^53"
    )]
    let raw = (u.uncached_input() as f64 * t.input
        + u.cache_read as f64 * t.cache_read
        + u.cache_write as f64 * t.cache_write
        + u.output as f64 * t.output)
        / 1_000_000.0;
    (raw * 1e8).round() / 1e8
}
