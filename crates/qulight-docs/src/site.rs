//! Builds the static site: one HTML page per Markdown file in `docs/`, the API reference
//! from `docs/openapi.json`, a style sheet, a small search script and its prebuilt index.
//! Nothing is loaded from other hosts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::markdown::{self, Page, escape};
use crate::{REPO_URL, config_doc, openapi};

/// One page of the site: its source under `docs/` (`None` for generated ones) and its name
/// in the navigation.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Output path without `.html`, also the source path under `docs/` without `.md`.
    pub path: &'static str,
    /// Name in the navigation.
    pub nav: &'static str,
}

/// Every page, in navigation order. `api` is generated from `docs/openapi.json`.
pub const PAGES: &[Entry] = &[
    Entry {
        path: "index",
        nav: "Overview",
    },
    Entry {
        path: "quickstart",
        nav: "Quickstart",
    },
    Entry {
        path: "install",
        nav: "Install",
    },
    Entry {
        path: "send-data",
        nav: "Send data",
    },
    Entry {
        path: "agents",
        nav: "For agents",
    },
    Entry {
        path: "deployment",
        nav: "Deployment",
    },
    Entry {
        path: "configuration",
        nav: "Configuration",
    },
    Entry {
        path: "query-api",
        nav: "Query and export",
    },
    Entry {
        path: "api",
        nav: "API reference",
    },
    Entry {
        path: "delete",
        nav: "Deleting data",
    },
    Entry {
        path: "web-ui",
        nav: "Web UI",
    },
    Entry {
        path: "import",
        nav: "Import from other tools",
    },
    Entry {
        path: "storage",
        nav: "Storage design",
    },
    Entry {
        path: "security",
        nav: "Security",
    },
    Entry {
        path: "security/cryptography",
        nav: "Cryptography",
    },
    Entry {
        path: "benchmarks",
        nav: "Benchmarks",
    },
    Entry {
        path: "compare",
        nav: "Comparisons",
    },
    Entry {
        path: "compare/langfuse",
        nav: "vs Langfuse",
    },
    Entry {
        path: "compare/phoenix",
        nav: "vs Arize Phoenix",
    },
    Entry {
        path: "compare/llm-tools",
        nav: "vs Opik, Helicone, OpenLIT",
    },
    Entry {
        path: "compare/otel-backends",
        nav: "vs OpenTelemetry backends",
    },
];

const API_PAGE: &str = "api";

const STYLE: &str = include_str!("../assets/style.css");
const SEARCH_JS: &str = include_str!("../assets/search.js");
/// Where `search.js` gets [`STOP_WORDS`].
const STOP_WORDS_SLOT: &str = "[] /* STOP_WORDS */";
/// Common English words left out of the search index, and out of the terms of a search
/// (`search.js` gets this list): nearly every section has them, so they cannot narrow a
/// search, and they would take a large share of the index.
const STOP_WORDS: &[&str] = &[
    "a", "about", "after", "all", "also", "an", "and", "any", "are", "as", "at", "be", "because",
    "been", "but", "by", "can", "do", "does", "each", "for", "from", "has", "have", "how", "if",
    "in", "into", "is", "it", "its", "more", "no", "not", "of", "on", "one", "only", "or", "other",
    "so", "some", "than", "that", "the", "their", "them", "then", "there", "these", "they", "this",
    "those", "to", "up", "was", "we", "were", "what", "when", "where", "which", "while", "who",
    "will", "with", "you", "your",
];
const ICON: &str = include_str!("../../qulight-ui/assets/icon.svg");

/// A rendered page with where it goes.
#[derive(Debug, Clone)]
pub struct Built {
    /// The navigation entry.
    pub entry: Entry,
    /// The rendered Markdown.
    pub page: Page,
    /// Source path relative to the repository root.
    pub source: String,
}

/// Size of one output file.
#[derive(Debug, Clone)]
pub struct FileSize {
    /// Path in the site.
    pub path: String,
    /// Bytes as stored.
    pub bytes: usize,
    /// Bytes gzipped (level 9), about what a server sends.
    pub gzip: usize,
}

/// What a build wrote.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Every file.
    pub files: Vec<FileSize>,
}

impl Report {
    /// Bytes of every file together, and gzipped.
    #[must_use]
    pub fn total(&self) -> (usize, usize) {
        self.files
            .iter()
            .fold((0, 0), |(a, b), f| (a + f.bytes, b + f.gzip))
    }

    fn size(&self, path: &str) -> (usize, usize) {
        self.files
            .iter()
            .find(|f| f.path == path)
            .map_or((0, 0), |f| (f.bytes, f.gzip))
    }

    /// The heaviest page: its path and its weight with the files every page loads (style,
    /// script, icon), as stored and gzipped. The search index is fetched only when someone
    /// searches, so it is not counted.
    #[must_use]
    pub fn largest_page(&self) -> (String, usize, usize) {
        let shared = ["style.css", "search.js", "icon.svg"]
            .iter()
            .map(|p| self.size(p))
            .fold((0, 0), |(a, b), (c, d)| (a + c, b + d));
        self.files
            .iter()
            .filter(|f| has_ext(&f.path, "html"))
            .max_by_key(|f| f.bytes)
            .map_or((String::new(), 0, 0), |f| {
                (f.path.clone(), f.bytes + shared.0, f.gzip + shared.1)
            })
    }
}

fn has_ext(path: &str, ext: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn gzip_len(bytes: &[u8]) -> usize {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = enc.write_all(bytes);
    enc.finish().map_or(0, |v| v.len())
}

/// `../` repeated once per folder of `path`.
fn root_of(path: &str) -> String {
    "../".repeat(path.matches('/').count())
}

/// Normalises `a/b/../c` to `a/c`; `None` when it climbs above the root.
fn normalise(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Resolves a link on page `from` (an entry path). Records internal targets in `targets`.
fn resolve(
    repo: &Path,
    from: &str,
    href: &str,
    targets: &mut Vec<(String, String, String)>,
) -> Result<String, String> {
    if href.starts_with("http://")
        || href.starts_with("https://")
        || href.starts_with("mailto:")
        || href.starts_with('#')
    {
        if let Some(frag) = href.strip_prefix('#') {
            targets.push((from.to_owned(), from.to_owned(), frag.to_owned()));
        }
        return Ok(href.to_owned());
    }
    let (path, frag) = href.split_once('#').unwrap_or((href, ""));
    let dir = from.rsplit_once('/').map_or("", |(d, _)| d);
    let joined = if dir.is_empty() {
        format!("docs/{path}")
    } else {
        format!("docs/{dir}/{path}")
    };
    let repo_path =
        normalise(&joined).ok_or_else(|| format!("link '{href}' climbs out of the repository"))?;
    let root = root_of(from);
    if repo_path == "docs/openapi.json" {
        return Ok(if from == API_PAGE {
            "openapi.json".to_owned()
        } else {
            format!("{root}{API_PAGE}.html")
        });
    }
    if let Some(page) = repo_path
        .strip_prefix("docs/")
        .and_then(|p| p.strip_suffix(".md"))
        && let Some(entry) = PAGES.iter().find(|e| e.path == page)
    {
        if !frag.is_empty() {
            targets.push((from.to_owned(), entry.path.to_owned(), frag.to_owned()));
        }
        let frag = if frag.is_empty() {
            String::new()
        } else {
            format!("#{frag}")
        };
        return Ok(format!("{root}{}.html{frag}", entry.path));
    }
    let full = repo.join(&repo_path);
    if full.is_dir() {
        Ok(format!("{REPO_URL}/tree/main/{repo_path}"))
    } else if full.is_file() {
        let frag = if frag.is_empty() {
            String::new()
        } else {
            format!("#{frag}")
        };
        Ok(format!("{REPO_URL}/blob/main/{repo_path}{frag}"))
    } else {
        Err(format!("broken link '{href}' (no {repo_path})"))
    }
}

/// Reads and renders every page.
///
/// # Errors
///
/// A message naming the page for a missing source, a broken link or anchor, a bad code
/// block, a stale configuration page, or a Markdown file in `docs/` that no page lists.
pub fn render_all(repo: &Path) -> Result<Vec<Built>, String> {
    let docs = repo.join("docs");
    let mut built = Vec::new();
    let mut targets = Vec::new();
    for entry in PAGES {
        let (text, source) = if entry.path == API_PAGE {
            let json = std::fs::read_to_string(docs.join("openapi.json"))
                .map_err(|e| format!("docs/openapi.json: {e}"))?;
            (openapi::render(&json)?, "docs/openapi.json".to_owned())
        } else {
            let source = format!("docs/{}.md", entry.path);
            let text = std::fs::read_to_string(repo.join(&source))
                .map_err(|e| format!("{source}: {e}"))?;
            (text.replace("\r\n", "\n"), source)
        };
        if entry.path == "configuration" && text != config_doc::render() {
            return Err(format!(
                "{} is stale: run `cargo run -p qulight-docs -- config --write`",
                config_doc::PATH
            ));
        }
        let page = markdown::render(&text, &mut |href| {
            resolve(repo, entry.path, href, &mut targets)
        })
        .map_err(|e| format!("{source}: {e}"))?;
        built.push(Built {
            entry: *entry,
            page,
            source,
        });
    }
    if let Some(stale) = crate::generated::stale(repo).into_iter().next() {
        return Err(stale);
    }
    for (from, to, frag) in targets {
        let page = built
            .iter()
            .find(|b| b.entry.path == to)
            .ok_or_else(|| format!("{from}: no page {to}"))?;
        if !page.page.headings.iter().any(|h| h.id == frag) {
            return Err(format!("{from}: link to {to}#{frag}: no such heading"));
        }
    }
    // Every Markdown file in docs/ must be a page.
    let listed: BTreeSet<String> = PAGES.iter().map(|e| format!("{}.md", e.path)).collect();
    for file in markdown_files(&docs, "")? {
        if !listed.contains(&file) {
            return Err(format!(
                "docs/{file} is not in the site's page list (site.rs)"
            ));
        }
    }
    Ok(built)
}

fn markdown_files(dir: &Path, prefix: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            out.extend(markdown_files(&path, &format!("{prefix}{name}/"))?);
        } else if has_ext(&name, "md") {
            out.push(format!("{prefix}{name}"));
        }
    }
    Ok(out)
}

const MARK: &str = "<svg class=\"mark\" viewBox=\"0 0 32 32\" aria-hidden=\"true\"><path class=\"beam\" d=\"M13 13 29 6v20l-16-7z\"/><rect class=\"body\" x=\"3\" y=\"13\" width=\"11\" height=\"6\" rx=\"2\"/><circle class=\"lens\" cx=\"13.5\" cy=\"16\" r=\"1.6\"/></svg>";

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'";

fn nav_html(current: &str, built: &[Built]) -> String {
    let root = root_of(current);
    let mut out = String::from("<nav class=\"side\" aria-label=\"Pages\"><ul>");
    for b in built {
        let here = b.entry.path == current;
        let _ = write!(
            out,
            "<li><a href=\"{root}{}.html\"{}>{}</a>",
            b.entry.path,
            if here { " aria-current=\"page\"" } else { "" },
            escape(b.entry.nav)
        );
        if here {
            let subs: Vec<_> = b.page.headings.iter().filter(|h| h.level == 2).collect();
            if !subs.is_empty() {
                out.push_str("<ul>");
                for h in subs {
                    let _ = write!(
                        out,
                        "<li><a href=\"#{}\">{}</a></li>",
                        h.id,
                        escape(&h.text)
                    );
                }
                out.push_str("</ul>");
            }
        }
        out.push_str("</li>");
    }
    out.push_str("</ul></nav>");
    out
}

fn description(page: &Page) -> String {
    let d: String = page
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if d.chars().count() > 160 {
        let cut: String = d.chars().take(157).collect();
        format!("{}...", cut.trim_end())
    } else {
        d
    }
}

fn layout(path: &str, title: &str, desc: &str, nav: &str, body: &str, source: &str) -> String {
    let root = root_of(path);
    let full_title = if path == "index" {
        "Qulight Observability documentation".to_owned()
    } else {
        format!("{} | Qulight Observability docs", escape(title))
    };
    format!(
        "<!doctype html>
<html lang=\"en\" data-root=\"{root}\">
<head>
<meta charset=\"utf-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<meta name=\"color-scheme\" content=\"light dark\">
<meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\">
<meta name=\"referrer\" content=\"no-referrer\">
<title>{full_title}</title>
<meta name=\"description\" content=\"{desc}\">
<link rel=\"icon\" href=\"{root}icon.svg\" type=\"image/svg+xml\">
<link rel=\"stylesheet\" href=\"{root}style.css\">
<script src=\"{root}search.js\" defer></script>
</head>
<body>
<a class=\"skip\" href=\"#main\">Skip to content</a>
<header class=\"top\">
<a class=\"brand\" href=\"{root}index.html\">{MARK}<span>Qulight</span> <span class=\"dim\">docs</span></a>
<div class=\"search\" role=\"search\" hidden>
<label class=\"sr\" for=\"q\">Search the docs</label>
<input id=\"q\" type=\"search\" placeholder=\"Search\" autocomplete=\"off\" spellcheck=\"false\" aria-controls=\"results\" aria-describedby=\"search-status\"><kbd aria-hidden=\"true\">/</kbd>
<p id=\"search-status\" class=\"sr\" aria-live=\"polite\"></p>
<ul id=\"results\" class=\"results\" hidden></ul>
</div>
<a class=\"gh\" href=\"{REPO_URL}\">GitHub</a>
</header>
<div class=\"layout\">
{nav}
<main id=\"main\" tabindex=\"-1\">
<article>
{body}</article>
<footer class=\"foot\"><a href=\"{REPO_URL}/blob/main/{source}\">Source of this page</a> <span class=\"dim\">Apache-2.0</span></footer>
</main>
</div>
</body>
</html>
",
        desc = escape(desc),
    )
}

/// One entry of the search index.
fn index_json(built: &[Built]) -> String {
    let mut entries = Vec::new();
    for b in built {
        for s in &b.page.sections {
            let heading = if s.heading.is_empty() {
                b.page.title.clone()
            } else {
                s.heading.clone()
            };
            let url = if s.id.is_empty() {
                format!("{}.html", b.entry.path)
            } else {
                format!("{}.html#{}", b.entry.path, s.id)
            };
            // Distinct lower-case words, in order: small, and enough for prefix matching.
            let mut seen = BTreeSet::new();
            let mut words = Vec::new();
            for w in s
                .text
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|w| w.len() > 1)
            {
                let w = w.to_lowercase();
                if !STOP_WORDS.contains(&w.as_str()) && seen.insert(w.clone()) {
                    words.push(w);
                }
            }
            let snippet: String = s
                .text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(110)
                .collect();
            entries.push(serde_json::json!({
                "p": b.page.title,
                "h": heading,
                "u": url,
                "s": snippet,
                "w": words.join(" "),
            }));
        }
    }
    serde_json::Value::Array(entries).to_string()
}

/// Builds the site into `out` (emptied first) and reports the files written.
///
/// # Errors
///
/// A message for a page that does not render or a file that cannot be written.
pub fn build(repo: &Path, out: &Path) -> Result<Report, String> {
    let built = render_all(repo)?;
    if out.exists() {
        std::fs::remove_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    }
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for b in &built {
        let nav = nav_html(b.entry.path, &built);
        let html = layout(
            b.entry.path,
            &b.page.title,
            &description(&b.page),
            &nav,
            &b.page.html,
            &b.source,
        );
        files.insert(format!("{}.html", b.entry.path), html.into_bytes());
    }
    let not_found = layout(
        "404",
        "Page not found",
        "",
        &nav_html("404", &built),
        "<h1>Page not found</h1>\n<p>No page at this address. Try the search, or start at the <a href=\"index.html\">overview</a>.</p>\n",
        "docs",
    );
    files.insert("404.html".to_owned(), not_found.into_bytes());
    files.insert("style.css".to_owned(), STYLE.as_bytes().to_vec());
    if !SEARCH_JS.contains(STOP_WORDS_SLOT) {
        return Err(format!("search.js has no {STOP_WORDS_SLOT}"));
    }
    let stop = serde_json::to_string(STOP_WORDS).map_err(|e| e.to_string())?;
    files.insert(
        "search.js".to_owned(),
        SEARCH_JS.replace(STOP_WORDS_SLOT, &stop).into_bytes(),
    );
    files.insert("icon.svg".to_owned(), ICON.as_bytes().to_vec());
    files.insert(
        "search-index.json".to_owned(),
        index_json(&built).into_bytes(),
    );
    let openapi = std::fs::read(repo.join("docs/openapi.json"))
        .map_err(|e| format!("docs/openapi.json: {e}"))?;
    files.insert("openapi.json".to_owned(), openapi);
    // For agents: llms.txt at the root of the site, and the setup skill it points to.
    for (from, to) in [
        ("docs/llms.txt", "llms.txt"),
        (
            "skills/qulight-setup/SKILL.md",
            "skills/qulight-setup/SKILL.md",
        ),
        (
            "skills/qulight-setup/references/install.md",
            "skills/qulight-setup/references/install.md",
        ),
        (
            "skills/qulight-setup/references/exporters.md",
            "skills/qulight-setup/references/exporters.md",
        ),
        (
            "skills/qulight-setup/references/remove.md",
            "skills/qulight-setup/references/remove.md",
        ),
    ] {
        let bytes = std::fs::read(repo.join(from)).map_err(|e| format!("{from}: {e}"))?;
        files.insert(to.to_owned(), bytes);
    }

    let mut report = Report::default();
    for (path, bytes) in &files {
        let full: PathBuf = out.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&full, bytes).map_err(|e| format!("{}: {e}", full.display()))?;
        report.files.push(FileSize {
            path: path.clone(),
            bytes: bytes.len(),
            gzip: gzip_len(bytes),
        });
    }
    Ok(report)
}
