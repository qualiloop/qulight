//! The docs site: the generated configuration page is current, every link and anchor
//! resolves, every page is in the site, and the output loads nothing from other hosts.

use qulight_docs::{config_doc, generated, markdown, repo_root, site, snippets};

#[test]
fn configuration_page_is_current() {
    let path = repo_root().join(config_doc::PATH);
    let want = config_doc::render();
    if std::env::var_os("QULIGHT_WRITE_DOCS").is_some() {
        std::fs::write(&path, &want).unwrap();
    }
    let have = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(
        have == want,
        "{} is stale: run `cargo run -p qulight-docs -- config --write` \
         (or QULIGHT_WRITE_DOCS=1 cargo test -p qulight-docs)",
        config_doc::PATH
    );
}

#[test]
fn configuration_page_lists_every_setting() {
    let text = config_doc::render();
    for s in qulight_ingest::settings() {
        assert!(text.contains(&format!("`{}`", s.env)), "{}", s.env);
        assert!(text.contains(&format!("`{}`", s.flag)), "{}", s.flag);
    }
    for s in qulight_hook::SETTINGS {
        assert!(text.contains(&format!("`{}`", s.env)), "{}", s.env);
    }
}

#[test]
fn site_builds_and_stays_self_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("site");
    let report = site::build(&repo_root(), &out).unwrap();
    let mut pages = 0;
    for f in &report.files {
        if !std::path::Path::new(&f.path)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
        {
            continue;
        }
        pages += 1;
        let html = std::fs::read_to_string(out.join(&f.path)).unwrap();
        assert!(
            html.starts_with("<!doctype html>\n<html lang=\"en\""),
            "{}",
            f.path
        );
        assert!(html.contains("Content-Security-Policy"), "{}", f.path);
        assert!(!html.contains('\u{2014}'), "{} has an em dash", f.path);
        // Nothing is loaded from another host: every src, and every href of a <link>,
        // is relative.
        for attr in [
            "src=\"",
            "<link rel=\"icon\" href=\"",
            "<link rel=\"stylesheet\" href=\"",
        ] {
            for part in html.split(attr).skip(1) {
                assert!(
                    !part.starts_with("http") && !part.starts_with("//"),
                    "{}: {attr}{}",
                    f.path,
                    &part[..part.len().min(60)]
                );
            }
        }
        // Each shown code block says whether it is tested.
        let figures = html.matches("<figure class=\"code\">").count();
        let labels =
            html.matches("class=\"run ok\"").count() + html.matches("class=\"run no\"").count();
        assert_eq!(figures, labels, "{}", f.path);
    }
    assert_eq!(pages, site::PAGES.len() + 1, "pages plus 404.html");
    let index = std::fs::read_to_string(out.join("search-index.json")).unwrap();
    let entries: serde_json::Value = serde_json::from_str(&index).unwrap();
    assert!(entries.as_array().unwrap().len() > 50);
    // Common words stay out of the index, and search.js gets their list.
    assert!(
        entries.as_array().unwrap().iter().all(|e| !e["w"]
            .as_str()
            .unwrap()
            .split(' ')
            .any(|w| w == "the"))
    );
    let js = std::fs::read_to_string(out.join("search.js")).unwrap();
    assert!(!js.contains("STOP_WORDS") && js.contains("\"the\""));
    assert!(
        index.len() < 250_000,
        "search index is {} bytes",
        index.len()
    );
    let (page, weight, _) = report.largest_page();
    assert!(weight < 150_000, "{page} weighs {weight} bytes");
}

#[test]
fn quickstart_snippets_are_tested() {
    let built = site::render_all(&repo_root()).unwrap();
    let plans = snippets::plans(&built);
    let quick = plans.iter().find(|p| p.page == "quickstart").unwrap();
    assert!(quick.script.contains("qulight serve &"));
    assert!(
        quick
            .script
            .contains("opentelemetry-instrument python openai_app.py")
    );
    assert!(quick.script.contains("python anthropic_app.py"));
    assert!(quick.script.contains("qulight hook claude-code"));
    assert!(quick.needs.contains("python"));
    let files: Vec<&str> = quick.files.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(files, ["openai_app.py", "anthropic_app.py"]);
    for page in ["configuration", "deployment", "import", "security"] {
        assert!(
            plans.iter().any(|p| p.page == page),
            "{page} has no tested block"
        );
    }
}

#[test]
fn code_block_flags() {
    let mut keep = |h: &str| Ok(h.to_owned());
    let page = markdown::render(
        "# T\n\n```sh test background\nqulight serve\n```\n\n```sh hidden\ntrue\n```\n\n```toml\na = 1\n```\n",
        &mut keep,
    )
    .unwrap();
    assert_eq!(page.blocks.len(), 3);
    assert!(page.blocks[0].background && page.blocks[0].test);
    assert!(page.blocks[1].hidden && page.blocks[1].test);
    assert!(!page.blocks[2].test);
    assert!(!page.html.contains("true\n"), "hidden block shown");
    assert!(page.html.contains("Not run in CI"));
    assert!(page.html.contains("Tested in CI"));

    for bad in [
        "# T\n\n```sh tested\nx\n```\n",
        "# T\n\n```sh test background\na\nb\n```\n",
        "# T\n\n```sh file=x\nx\n```\n",
    ] {
        assert!(markdown::render(bad, &mut keep).is_err(), "{bad}");
    }
}

#[test]
fn headings_get_github_ids() {
    assert_eq!(
        markdown::slug("5. Coding agents, through `qulight hook`"),
        "5-coding-agents-through-qulight-hook"
    );
    assert_eq!(
        markdown::slug("Retention, sealing and remote storage"),
        "retention-sealing-and-remote-storage"
    );
}

#[test]
fn numbers_in_tables_stay_out_of_the_search_text() {
    let page = markdown::render(
        "# T\n\nPort 4318 in prose.\n\n| Measure | Base |\n|---|---|\n| peak KiB | 14,192 / 14,566 |\n",
        &mut |l| Ok(l.to_owned()),
    )
    .unwrap();
    let text: String = page.sections.iter().map(|s| s.text.as_str()).collect();
    assert!(text.contains("4318"), "{text}");
    assert!(text.contains("peak") && text.contains("KiB"), "{text}");
    assert!(!text.contains("14,192") && !text.contains("566"), "{text}");
}

#[test]
fn generated_parts_are_current() {
    if std::env::var_os("QULIGHT_WRITE_DOCS").is_some() {
        generated::write_all(&repo_root()).unwrap();
    }
    let stale = generated::stale(&repo_root());
    assert!(
        stale.is_empty(),
        "{stale:?} (or QULIGHT_WRITE_DOCS=1 cargo test -p qulight-docs)"
    );
}

#[test]
fn llms_txt_links_resolve() {
    let text = std::fs::read_to_string(repo_root().join("docs/llms.txt")).unwrap();
    let prefix = "https://github.com/qualiloop/qulight/blob/main/";
    let mut links = 0;
    for part in text.split("](").skip(1) {
        let url = &part[..part.find(')').unwrap()];
        let file = url.strip_prefix(prefix).expect(url);
        assert!(repo_root().join(file).is_file(), "{url}");
        links += 1;
    }
    assert!(links >= 5, "only {links} links");
}

#[test]
fn setup_skill_follows_the_agent_skills_format() {
    let text = std::fs::read_to_string(repo_root().join("skills/qulight-setup/SKILL.md"))
        .unwrap()
        .replace("\r\n", "\n");
    let front = text
        .strip_prefix("---\n")
        .and_then(|t| t.split_once("\n---\n"))
        .map(|(f, _)| f)
        .expect("frontmatter");
    let field = |name: &str| {
        front
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}: ")))
            .expect(name)
    };
    assert_eq!(field("name"), "qulight-setup");
    let description = field("description");
    assert!(!description.is_empty() && description.len() <= 1024);
    assert!(field("compatibility").len() <= 500);
    assert!(text.lines().count() < 500);
    assert!(text.contains("qulight init --json"));
}
