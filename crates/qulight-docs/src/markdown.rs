//! Markdown to HTML for one page, with heading ids, link rewriting, code blocks marked as
//! tested or not, and the text of each section for the search index.
//!
//! Code blocks carry flags after the language in their info string, which GitHub ignores:
//!
//! - `test`: run by `qulight-docs test` against a built binary (shown as "Tested in CI");
//! - `hidden`: run but not shown (set-up and checks around a shown block); implies `test`;
//! - `background`: a one-line command started in the background, then the test waits for
//!   the server's `/health`;
//! - `file=NAME`: written to NAME in the test folder instead of run;
//! - `needs=TOOL`: the test needs TOOL (like `python`) on the PATH.
//!
//! A block without `test` is shown as "Not run in CI".

use std::fmt::Write as _;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd, html};

/// A fenced code block and its flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Language from the info string (`sh`, `python`, ...); empty when none.
    pub lang: String,
    /// Run by the snippet tests.
    pub test: bool,
    /// Run but not shown.
    pub hidden: bool,
    /// Started in the background.
    pub background: bool,
    /// Written to this file instead of run.
    pub file: Option<String>,
    /// Programs the test needs.
    pub needs: Vec<String>,
    /// The code.
    pub code: String,
}

impl Block {
    fn parse(info: &str, code: String) -> Result<Self, String> {
        let mut words = info.split_whitespace();
        let mut block = Self {
            lang: words.next().unwrap_or_default().to_owned(),
            test: false,
            hidden: false,
            background: false,
            file: None,
            needs: Vec::new(),
            code,
        };
        for word in words {
            match word {
                "test" => block.test = true,
                "hidden" => {
                    block.hidden = true;
                    block.test = true;
                }
                "background" => block.background = true,
                w => {
                    if let Some(name) = w.strip_prefix("file=") {
                        block.file = Some(name.to_owned());
                    } else if let Some(tool) = w.strip_prefix("needs=") {
                        block.needs.push(tool.to_owned());
                    } else {
                        return Err(format!("unknown code block flag '{w}' in '{info}'"));
                    }
                }
            }
        }
        if block.background && (block.code.trim().lines().count() != 1 || block.file.is_some()) {
            return Err(format!("a background block must be one command: '{info}'"));
        }
        if (block.background || block.file.is_some() || !block.needs.is_empty()) && !block.test {
            return Err(format!(
                "background, file= and needs= only make sense with test: '{info}'"
            ));
        }
        Ok(block)
    }
}

/// A heading of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    /// 1 to 6.
    pub level: u8,
    /// Its `id`.
    pub id: String,
    /// Its plain text.
    pub text: String,
}

/// A part of the page under one heading, for the search index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Heading id; empty for the text before the first heading.
    pub id: String,
    /// Heading text.
    pub heading: String,
    /// Plain text of the section, code included.
    pub text: String,
}

/// One rendered page.
#[derive(Debug, Clone, Default)]
pub struct Page {
    /// Text of the first level 1 heading.
    pub title: String,
    /// Start of the first paragraph, for `<meta name="description">`.
    pub description: String,
    /// The HTML of the body.
    pub html: String,
    /// Every heading.
    pub headings: Vec<Heading>,
    /// Every code block, shown or hidden.
    pub blocks: Vec<Block>,
    /// Sections for search.
    pub sections: Vec<Section>,
}

/// GitHub-style heading id: lower case, letters, digits, `-` and `_` kept, spaces to `-`.
#[must_use]
pub fn slug(text: &str) -> String {
    text.trim()
        .chars()
        .filter_map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                Some(c.to_ascii_lowercase())
            } else if c == ' ' {
                Some('-')
            } else {
                None
            }
        })
        .collect()
}

/// Escapes text for HTML.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn code_html(block: &Block) -> String {
    let mut caption = String::new();
    if let Some(file) = &block.file {
        let _ = write!(caption, "<span class=\"file\">{}</span>", escape(file));
    } else if !block.lang.is_empty() {
        let _ = write!(
            caption,
            "<span class=\"lang\">{}</span>",
            escape(&block.lang)
        );
    }
    if block.test {
        caption.push_str(
            "<span class=\"run ok\" title=\"Run by the docs test job against a built binary; model calls get recorded replies\">Tested in CI</span>",
        );
    } else {
        caption.push_str(
            "<span class=\"run no\" title=\"Not run by the docs tests: check it against your own setup\">Not run in CI</span>",
        );
    }
    format!(
        "<figure class=\"code\"><figcaption>{caption}</figcaption><pre><code>{}</code></pre></figure>\n",
        escape(block.code.trim_end_matches('\n'))
    )
}

fn level_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Renders a page. `link` turns each link target as written into the one to use, or an
/// error for a broken link.
///
/// # Errors
///
/// A message for a broken link or a code block with unknown flags.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over the events, easier to follow in one place"
)]
pub fn render(
    source: &str,
    link: &mut dyn FnMut(&str) -> Result<String, String>,
) -> Result<Page, String> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_HEADING_ATTRIBUTES;
    let mut page = Page::default();
    let mut out: Vec<Event<'_>> = Vec::new();
    let mut section = Section {
        id: String::new(),
        heading: String::new(),
        text: String::new(),
    };
    // Inside a heading: its level, explicit id and buffered events.
    let mut heading: Option<(HeadingLevel, Option<String>, Vec<Event<'_>>, String)> = None;
    // Inside a code block: its info string and text.
    let mut code: Option<(String, String)> = None;
    let mut first_paragraph: Option<String> = None;
    let mut in_paragraph = false;
    let mut in_table = false;
    let mut in_comment = false;

    for event in Parser::new_ext(source, options) {
        if let Some((_, text)) = &mut code {
            match event {
                Event::Text(t) => text.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let (info, text) = code.take().unwrap_or_default();
                    let block = Block::parse(&info, text)?;
                    if !block.hidden {
                        section.text.push(' ');
                        section.text.push_str(&block.code);
                        out.push(Event::Html(code_html(&block).into()));
                    }
                    page.blocks.push(block);
                }
                _ => {}
            }
            continue;
        }
        if let Some((level, id, events, text)) = &mut heading {
            match event {
                Event::End(TagEnd::Heading(_)) => {
                    let level = level_number(*level);
                    let mut id = id.take().unwrap_or_else(|| slug(text));
                    let base = id.clone();
                    let mut n = 0;
                    while page.headings.iter().any(|h| h.id == id) {
                        n += 1;
                        id = format!("{base}-{n}");
                    }
                    let mut inner = String::new();
                    html::push_html(&mut inner, std::mem::take(events).into_iter());
                    let text = text.trim().to_owned();
                    if level == 1 && page.title.is_empty() {
                        page.title.clone_from(&text);
                    }
                    let anchor = if level == 1 {
                        String::new()
                    } else {
                        format!(
                            " <a class=\"anchor\" href=\"#{id}\" aria-label=\"Link to this section\">#</a>"
                        )
                    };
                    out.push(Event::Html(
                        format!("<h{level} id=\"{id}\">{inner}{anchor}</h{level}>\n").into(),
                    ));
                    if level > 1 {
                        page.sections.push(std::mem::replace(
                            &mut section,
                            Section {
                                id: id.clone(),
                                heading: text.clone(),
                                text: String::new(),
                            },
                        ));
                    } else {
                        section.heading.clone_from(&text);
                    }
                    page.headings.push(Heading { level, id, text });
                    heading = None;
                }
                Event::Text(ref t) | Event::Code(ref t) => {
                    text.push_str(t);
                    events.push(event);
                }
                Event::Start(Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    id,
                }) => {
                    let dest = link(&dest_url)?;
                    events.push(Event::Start(Tag::Link {
                        link_type,
                        dest_url: dest.into(),
                        title,
                        id,
                    }));
                }
                e => events.push(e),
            }
            continue;
        }
        match event {
            Event::Start(Tag::Heading { level, id, .. }) => {
                heading = Some((level, id.map(|i| i.to_string()), Vec::new(), String::new()));
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let info = match kind {
                    CodeBlockKind::Fenced(info) => info.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                code = Some((info, String::new()));
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let dest = link(&dest_url)?;
                out.push(Event::Start(Tag::Link {
                    link_type,
                    dest_url: dest.into(),
                    title,
                    id,
                }));
            }
            Event::Start(Tag::Table(a)) => {
                in_table = true;
                out.push(Event::Html("<div class=\"table\">".into()));
                out.push(Event::Start(Tag::Table(a)));
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                out.push(Event::End(TagEnd::Table));
                out.push(Event::Html("</div>\n".into()));
            }
            Event::Start(Tag::Paragraph) => {
                in_paragraph = true;
                if first_paragraph.is_none() {
                    first_paragraph = Some(String::new());
                }
                out.push(Event::Start(Tag::Paragraph));
            }
            Event::End(TagEnd::Paragraph) => {
                in_paragraph = false;
                if let Some(p) = &first_paragraph
                    && !p.is_empty()
                    && page.description.is_empty()
                {
                    page.description.clone_from(p);
                }
                section.text.push(' ');
                out.push(Event::End(TagEnd::Paragraph));
            }
            Event::Html(h) | Event::InlineHtml(h)
                if in_comment || h.trim_start().starts_with("<!--") =>
            {
                // Comments are dropped, also when they span several lines.
                in_comment = !h.contains("-->");
            }
            Event::Text(ref t) | Event::Code(ref t) => {
                if in_table {
                    // Numbers in tables (benchmark results) stay out of the search index.
                    for w in t
                        .split_whitespace()
                        .filter(|w| w.chars().any(char::is_alphabetic))
                    {
                        section.text.push(' ');
                        section.text.push_str(w);
                    }
                    section.text.push(' ');
                } else {
                    section.text.push_str(t);
                }
                if in_paragraph
                    && page.description.is_empty()
                    && let Some(p) = &mut first_paragraph
                {
                    p.push_str(t);
                }
                out.push(event);
            }
            Event::SoftBreak => {
                section.text.push(' ');
                if in_paragraph
                    && page.description.is_empty()
                    && let Some(p) = &mut first_paragraph
                {
                    p.push(' ');
                }
                out.push(Event::SoftBreak);
            }
            e => out.push(e),
        }
    }
    page.sections.push(section);
    html::push_html(&mut page.html, out.into_iter());
    if page.title.is_empty() {
        return Err("page has no level 1 heading".to_owned());
    }
    Ok(page)
}
