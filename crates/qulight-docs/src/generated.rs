//! Parts of hand-written pages that are generated from tables in the code: the command
//! table in `docs/agents.md` (from `qulight_agent::COMMANDS`) and the setup recipes in
//! `docs/send-data.md` (from `qulight_agent::recipes::RECIPES`). Each part sits between
//! `<!-- generated:NAME start -->` and `<!-- generated:NAME end -->`; the site build fails
//! when one is stale, and `qulight-docs config --write` rewrites them.

use std::fmt::Write as _;
use std::path::Path;

use qulight_agent::Access;

/// A generated part: page, part name, generator.
pub type Part = (&'static str, &'static str, fn() -> String);

/// Every generated part.
pub const PARTS: &[Part] = &[
    ("docs/agents.md", "commands", commands_table),
    ("docs/send-data.md", "recipes", recipes_table),
];

/// The command table: every command, its MCP tool and who may run it.
#[must_use]
pub fn commands_table() -> String {
    let mut out =
        String::from("| Command | MCP tool | Access | What it does |\n|---|---|---|---|\n");
    for c in qulight_agent::COMMANDS {
        let (tool, access) = match c.access {
            Access::Read => (
                format!("`{}`", c.tool_name().unwrap_or_default()),
                "read".to_owned(),
            ),
            Access::Write => (
                format!("`{}`", c.tool_name().unwrap_or_default()),
                if c.destructive() {
                    "write, with `--allow-write --allow-delete`"
                } else {
                    "write, with `--allow-write`"
                }
                .to_owned(),
            ),
            Access::Cli => ("none".to_owned(), "command line only".to_owned()),
        };
        let mut what = c.summary.to_owned();
        if c.access == Access::Cli {
            let why = c.doc.strip_prefix("Command line only: ").unwrap_or(c.doc);
            let mut chars = why.chars();
            let why: String = chars
                .next()
                .map_or_else(String::new, |f| f.to_uppercase().chain(chars).collect());
            let _ = write!(what, ". {why}");
        }
        if c.params.iter().any(|p| p.writes) {
            what.push_str(" (`--write` and `--check` need `--allow-write` in MCP)");
        }
        let _ = writeln!(
            out,
            "| `qulight {}` | {tool} | {access} | {what} |",
            c.words
        );
    }
    out
}

/// The setup recipe table.
#[must_use]
pub fn recipes_table() -> String {
    qulight_agent::recipes::markdown_table()
}

fn markers(name: &str) -> (String, String) {
    (
        format!("<!-- generated:{name} start -->\n"),
        format!("<!-- generated:{name} end -->"),
    )
}

/// The page text with the part replaced, or `None` when the page has no such part.
#[must_use]
pub fn replace(text: &str, name: &str, content: &str) -> Option<String> {
    let (start, end) = markers(name);
    let a = text.find(&start)? + start.len();
    let b = a + text[a..].find(&end)?;
    Some(format!("{}{content}{}", &text[..a], &text[b..]))
}

/// Pages whose generated parts are stale, as messages.
#[must_use]
pub fn stale(repo: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for (page, name, make) in PARTS {
        let text = std::fs::read_to_string(repo.join(page))
            .unwrap_or_default()
            .replace("\r\n", "\n");
        match replace(&text, name, &make()) {
            Some(want) if want == text => {}
            Some(_) => out.push(format!(
                "{page}: the generated part '{name}' is stale: run `cargo run -p qulight-docs -- config --write`"
            )),
            None => out.push(format!("{page}: no generated part '{name}'")),
        }
    }
    out
}

/// Rewrites every generated part.
///
/// # Errors
/// A message for a page that cannot be read or written, or has no such part.
pub fn write_all(repo: &Path) -> Result<(), String> {
    for (page, name, make) in PARTS {
        let path = repo.join(page);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("{page}: {e}"))?
            .replace("\r\n", "\n");
        let new = replace(&text, name, &make())
            .ok_or_else(|| format!("{page}: no generated part '{name}'"))?;
        std::fs::write(&path, new).map_err(|e| format!("{page}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_between_markers() {
        let text = "a\n<!-- generated:x start -->\nold\n<!-- generated:x end -->\nb\n";
        assert_eq!(
            replace(text, "x", "new\n").unwrap(),
            "a\n<!-- generated:x start -->\nnew\n<!-- generated:x end -->\nb\n"
        );
        assert!(replace(text, "y", "z").is_none());
    }
}
