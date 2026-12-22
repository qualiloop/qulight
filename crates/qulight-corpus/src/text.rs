//! Deterministic synthetic text: prose, user prompts, code, file paths and shell output.
//!
//! The text is word salad drawn from a fixed vocabulary with a skewed (Zipf-like) word
//! frequency, so it compresses roughly like English prose and code. It is not real text:
//! compression ratios measured on it are indicative only and should be confirmed on real
//! captures.

use std::fmt::Write as _;

use crate::rng::Rng;

const WORDS: &[&str] = &[
    "the", "of", "and", "to", "a", "in", "is", "it", "that", "for", "you", "with", "on", "as",
    "this", "be", "at", "by", "from", "or", "have", "an", "are", "not", "we", "can", "will", "if",
    "but", "all", "they", "which", "one", "there", "so", "what", "when", "your", "more", "use",
    "new", "time", "data", "file", "value", "user", "system", "order", "request", "should",
    "would", "then", "first", "also", "into", "only", "other", "about", "just", "after", "need",
    "each", "make", "like", "some", "how", "these", "same", "number", "list", "change", "check",
    "return", "result", "error", "test", "build", "function", "update", "service", "server",
    "client", "config", "message", "model", "token", "cache", "query", "table", "index", "field",
    "type", "string", "event", "state", "step", "agent", "tool", "call", "output", "input",
    "response", "payment", "account", "customer", "invoice", "shipping", "address", "weather",
    "forecast", "city", "price", "report", "summary", "document", "section", "page", "version",
    "release", "branch", "commit", "review", "issue", "deploy", "cluster", "region", "storage",
    "memory", "latency", "budget", "limit", "retry", "timeout", "header", "body", "schema",
    "record", "batch", "stream", "chunk", "window", "session", "thread", "history", "context",
    "prompt", "answer", "question", "reason", "plan", "task", "goal", "status", "pending", "done",
    "failed", "missing", "valid", "simple", "quick", "large", "small", "fast", "slow", "safe",
    "clear", "early", "late", "next", "previous", "current", "default", "public", "private",
    "local", "remote", "global", "because", "however", "instead", "usually", "often", "already",
    "still", "again", "here", "where", "while", "before", "until", "between", "without", "within",
    "across", "through", "under", "over", "around", "against", "during", "around", "please",
    "thanks", "sure", "great", "right", "wrong", "maybe", "likely", "exactly", "nearly", "parse",
    "render", "handle", "store", "load", "save", "read", "write", "delete", "create", "remove",
    "add", "fix", "run", "start", "stop", "open", "close", "send", "receive", "convert", "compare",
    "measure", "estimate", "explain", "describe", "suggest", "confirm", "verify", "ensure",
];

const NOUNS: &[&str] = &[
    "order",
    "invoice",
    "deployment",
    "test suite",
    "parser",
    "login page",
    "API client",
    "database migration",
    "cache layer",
    "search index",
    "billing job",
    "webhook handler",
    "config file",
    "release notes",
    "error message",
    "retry logic",
    "rate limiter",
    "monthly report",
    "user profile",
    "shopping cart",
    "weather widget",
    "travel plan",
    "support ticket",
    "refund request",
    "pull request",
    "CI pipeline",
    "Docker image",
    "log query",
    "metrics dashboard",
    "unit test",
];

const VERBS: &[&str] = &[
    "fix",
    "speed up",
    "refactor",
    "explain",
    "summarize",
    "debug",
    "rewrite",
    "review",
    "document",
    "test",
    "deploy",
    "migrate",
    "simplify",
    "check",
    "update",
    "clean up",
];

const IDENTS: &[&str] = &[
    "parse", "config", "request", "response", "handler", "value", "result", "items", "index",
    "count", "buffer", "reader", "writer", "client", "session", "token", "cache", "entry",
    "record", "payload", "error", "state", "options", "builder", "context", "user", "order",
    "total", "limit", "offset",
];

/// Cumulative Zipf-like weights for `WORDS`, computed once per call site (cheap).
fn zipf_pick(rng: &mut Rng, len: usize) -> usize {
    // Weight of rank r is 1/(r+8): a flatter head than pure Zipf, closer to real prose.
    // Sampled by rejection so no table or float pow is needed.
    loop {
        let r = rng.index(len);
        // Accept rank r with probability 8/(r+8).
        if rng.below(r as u64 + 8) < 8 {
            return r;
        }
    }
}

fn word(rng: &mut Rng) -> &'static str {
    WORDS[zipf_pick(rng, WORDS.len())]
}

fn capitalize(w: &str) -> String {
    let mut c = w.chars();
    c.next().map_or_else(String::new, |f| {
        f.to_uppercase().collect::<String>() + c.as_str()
    })
}

/// One sentence of 6 to 22 words.
pub fn sentence(rng: &mut Rng) -> String {
    let n = rng.range(6, 22);
    let mut out = capitalize(word(rng));
    for i in 1..n {
        out.push(' ');
        out.push_str(word(rng));
        if i + 2 < n && rng.percent(6) {
            out.push(',');
        }
    }
    out.push(if rng.percent(10) { '?' } else { '.' });
    out
}

/// Prose of about `chars` characters, in paragraphs.
pub fn prose(rng: &mut Rng, chars: usize) -> String {
    let mut out = String::with_capacity(chars + 64);
    while out.len() < chars {
        if !out.is_empty() {
            out.push_str(if rng.percent(20) { "\n\n" } else { " " });
        }
        out.push_str(&sentence(rng));
    }
    out
}

/// A user request like people type into a chat box.
pub fn user_prompt(rng: &mut Rng) -> String {
    let noun = rng.pick(NOUNS);
    let verb = rng.pick(VERBS);
    let base = match rng.below(6) {
        0 => format!("Can you {verb} the {noun}?"),
        1 => format!("Please {verb} the {noun} and tell me what changed."),
        2 => format!("Why does the {noun} fail after the last {}?", word(rng)),
        3 => format!("I need to {verb} our {noun} before Friday. Where do I start?"),
        4 => format!("What is the status of my {noun}?"),
        _ => format!("Help me {verb} the {noun}."),
    };
    if rng.percent(40) {
        let n = usize::try_from(rng.range(40, 400)).unwrap_or(100);
        format!("{base} {}", prose(rng, n))
    } else {
        base
    }
}

/// A short follow-up in a chat.
pub fn follow_up(rng: &mut Rng) -> String {
    match rng.below(5) {
        0 => "Thanks. Can you make it shorter?".to_owned(),
        1 => format!("What about the {}?", rng.pick(NOUNS)),
        2 => "That did not work, I still see the same error.".to_owned(),
        3 => format!("Ok, now {} it.", rng.pick(VERBS)),
        _ => format!("And how does that affect the {}?", rng.pick(NOUNS)),
    }
}

/// An assistant answer of about `chars` characters.
pub fn answer(rng: &mut Rng, chars: usize) -> String {
    prose(rng, chars)
}

/// A file path inside a project.
pub fn file_path(rng: &mut Rng) -> String {
    let dirs = [
        "src",
        "src/api",
        "src/core",
        "tests",
        "lib",
        "app",
        "pkg/server",
    ];
    let exts = ["rs", "ts", "py", "go", "tsx", "md", "toml", "json"];
    format!(
        "/work/app/{}/{}_{}.{}",
        rng.pick(&dirs),
        rng.pick(IDENTS),
        rng.pick(IDENTS),
        rng.pick(&exts)
    )
}

/// Source code of about `chars` characters.
pub fn code(rng: &mut Rng, chars: usize) -> String {
    let mut out = String::with_capacity(chars + 80);
    let mut depth = 0usize;
    while out.len() < chars {
        let a = rng.pick(IDENTS);
        let b = rng.pick(IDENTS);
        let indent = "    ".repeat(depth);
        let line = match rng.below(9) {
            0 if depth < 3 => {
                depth += 1;
                format!(
                    "{indent}fn {a}_{b}(&self, {b}: &{}) -> Result<{}> {{",
                    cap(b),
                    cap(a)
                )
            }
            1 if depth < 3 => {
                depth += 1;
                format!("{indent}if {a}.{b}.is_empty() {{")
            }
            2 if depth > 0 => {
                depth -= 1;
                format!("{}}}", "    ".repeat(depth))
            }
            3 => format!("{indent}let {a} = self.{b}.get(&{a}_{b})?;"),
            4 => format!("{indent}// {}", sentence(rng)),
            5 => format!("{indent}{a}.push({b}.clone());"),
            6 => format!("{indent}return Ok({a}_{b}({b}));"),
            7 => format!(
                "{indent}let {a}_{b} = {}::new({}, \"{a}\");",
                cap(b),
                rng.below(4096)
            ),
            _ => format!("{indent}self.{a} += {b}.len();"),
        };
        out.push_str(&line);
        out.push('\n');
    }
    while depth > 0 {
        depth -= 1;
        out.push_str(&"    ".repeat(depth));
        out.push_str("}\n");
    }
    out
}

fn cap(w: &str) -> String {
    capitalize(w)
}

/// A shell command a coding agent might run.
pub fn shell_command(rng: &mut Rng) -> String {
    match rng.below(7) {
        0 => "cargo test --workspace".to_owned(),
        1 => "npm test".to_owned(),
        2 => format!("rg -n \"{}\" src", rng.pick(IDENTS)),
        3 => "git status --short".to_owned(),
        4 => format!("git diff -- {}", file_path(rng)),
        5 => "pytest -q".to_owned(),
        _ => format!("ls {}", rng.pick(&["src", "tests", "lib"])),
    }
}

/// Output of a shell command, about `chars` characters.
pub fn shell_output(rng: &mut Rng, chars: usize) -> String {
    let mut out = String::with_capacity(chars + 80);
    let mut n = 0u64;
    while out.len() < chars {
        n += 1;
        let line = match rng.below(5) {
            0 => format!(
                "test {}::{}_{} ... ok",
                rng.pick(IDENTS),
                rng.pick(IDENTS),
                n
            ),
            1 => format!(
                "   Compiling {}-{} v0.{}.{}",
                rng.pick(IDENTS),
                rng.pick(IDENTS),
                rng.below(9),
                rng.below(30)
            ),
            2 => format!(
                "{}:{}: {}",
                file_path(rng),
                rng.range(1, 900),
                sentence(rng)
            ),
            3 => format!("warning: unused variable `{}`", rng.pick(IDENTS)),
            _ => format!("[{:>3}%] {}", (n * 7) % 101, sentence(rng)),
        };
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// A system prompt for an app. The same `(app, variant)` always gives the same text, so
/// many sessions share a few system prompts, as in real deployments.
#[must_use]
pub fn system_prompt(app: &str, variant: u64, chars: usize) -> String {
    let mut rng = Rng::new(crate::rng::fnv1a(app) ^ variant.wrapping_mul(0x9E37_79B9));
    let mut out =
        format!("You are {app}, a helpful assistant. Follow the rules below.\n\n# Rules\n");
    let mut i = 1;
    while out.len() < chars {
        let _ = writeln!(out, "{i}. {}", sentence(&mut rng));
        i += 1;
        if i % 12 == 0 {
            let _ = write!(out, "\n# {}\n", capitalize(word(&mut rng)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic() {
        let a = prose(&mut Rng::new(5), 500);
        let b = prose(&mut Rng::new(5), 500);
        assert_eq!(a, b);
        assert!(a.len() >= 500);
    }

    #[test]
    fn system_prompt_is_stable_per_app() {
        assert_eq!(system_prompt("x", 1, 800), system_prompt("x", 1, 800));
        assert_ne!(system_prompt("x", 1, 800), system_prompt("x", 2, 800));
    }

    #[test]
    fn code_is_balanced() {
        let c = code(&mut Rng::new(8), 3000);
        assert_eq!(c.matches('{').count(), c.matches('}').count());
    }
}
