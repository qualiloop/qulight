//! The command table: one list for the command line, the MCP tools and the docs.

use qulight_agent::commands::{self, Access, COMMANDS};
use qulight_agent::{Surface, cli, mcp};

#[test]
fn names_are_unique_and_valid_tool_names() {
    let mut words: Vec<&str> = COMMANDS.iter().map(|c| c.words).collect();
    words.sort_unstable();
    words.dedup();
    assert_eq!(words.len(), COMMANDS.len());
    for c in COMMANDS {
        if let Some(t) = c.tool_name() {
            assert!(
                !t.is_empty()
                    && t.len() <= 64
                    && t.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'),
                "{t}"
            );
            // The tool name is the command's words: they cannot drift apart.
            assert_eq!(t.replace('_', " "), c.words);
            assert_eq!(commands::by_tool(&t).unwrap().words, c.words);
        }
    }
}

#[test]
fn keys_are_never_tools_and_deletes_need_explicit_opt_in() {
    for c in COMMANDS {
        if c.words.starts_with("key") || c.words == "serve" || c.words == "mcp" {
            assert_eq!(c.access, Access::Cli, "{}", c.words);
            assert!(c.tool_name().is_none());
        }
        if c.words == "delete" || c.words == "purge" {
            assert_eq!(c.access, Access::Write, "{}", c.words);
        }
    }
    let read_only: Vec<String> = mcp::tools(false)
        .iter()
        .filter_map(|c| c.tool_name())
        .collect();
    let all: Vec<String> = mcp::tools(true)
        .iter()
        .filter_map(|c| c.tool_name())
        .collect();
    assert!(!read_only.contains(&"settings_set".to_owned()));
    assert!(!read_only.contains(&"hook_install".to_owned()));
    assert!(!read_only.contains(&"delete".to_owned()));
    assert!(!read_only.contains(&"purge".to_owned()));
    assert!(all.contains(&"settings_set".to_owned()));
    assert!(!all.contains(&"delete".to_owned()));
    assert!(all.iter().all(|t| !t.starts_with("key")));
}

#[test]
fn read_commands_take_the_api_parameters() {
    for c in COMMANDS.iter().filter(|c| c.route.is_some()) {
        let route = qulight_api::ROUTES
            .iter()
            .find(|r| Some(r.path) == c.route)
            .unwrap_or_else(|| panic!("{}: no route {:?}", c.words, c.route));
        let names: Vec<&str> = c.all_params().iter().map(|p| p.name).collect();
        for group in route.params {
            for p in *group {
                assert!(names.contains(&p.name), "{}: {} missing", c.words, p.name);
            }
        }
    }
    // Only parameters the API knows are sent to it.
    // (delete and purge send theirs to the routes that delete.)
    let route_of = |c: &qulight_agent::Command| match c.words {
        "delete" => qulight_api::routes::find_method("DELETE", "/api/v1/traces"),
        "purge" => qulight_api::routes::find_method("POST", "/api/v1/purge"),
        _ => qulight_api::ROUTES
            .iter()
            .find(|r| r.method == "GET" && Some(r.path) == c.route)
            .map(|r| (r, None)),
    };
    for c in COMMANDS {
        for p in c.all_params().iter().filter(|p| p.api) {
            let route = route_of(c).unwrap().0;
            assert!(
                route
                    .params
                    .iter()
                    .any(|g| g.iter().any(|q| q.name == p.name)),
                "{}: {}",
                c.words,
                p.name
            );
        }
    }
}

#[test]
fn every_command_is_in_the_help() {
    let help = cli::commands_help();
    for c in COMMANDS {
        assert!(help.contains(&format!("  {}", c.words)), "{}", c.words);
    }
    // The hook's own command line knows the hook commands that are tools.
    let mut out = Vec::new();
    qulight_hook::run(
        vec![std::ffi::OsString::from("--help")],
        &mut std::io::empty(),
        false,
        &mut out,
        &mut Vec::new(),
    )
    .unwrap();
    let hook_help = String::from_utf8(out).unwrap();
    for c in COMMANDS.iter().filter(|c| c.words.starts_with("hook ")) {
        assert!(
            hook_help.contains(&format!("qulight {}", c.words)),
            "{}",
            c.words
        );
    }
}

#[test]
fn every_tool_has_command_line_help() {
    let env = crate::common::Env::new(std::path::Path::new("."), "http://127.0.0.1:9");
    for c in COMMANDS
        .iter()
        .filter(|c| c.tool_name().is_some() && !c.words.starts_with("hook"))
    {
        let mut args: Vec<&str> = c.words.split(' ').collect();
        args.push("--help");
        let (code, out, err) = crate::common::cli(&env, &args);
        assert_eq!(code, 0, "{}: {err}", c.words);
        assert!(
            out.contains(&format!("Usage: qulight {}", c.words)),
            "{out}"
        );
        for p in c
            .params_for(Surface::Cli, true)
            .iter()
            .filter(|p| !p.positional)
        {
            assert!(out.contains(&p.flag()), "{}: {}", c.words, p.flag());
        }
    }
}

#[test]
fn argument_checks() {
    let list = commands::by_tool("traces_list").unwrap();
    let args = serde_json::json!({"limit": "5", "min_cost": 0.5, "status": "error"});
    let checked =
        commands::check_args(list, args.as_object().unwrap(), Surface::Mcp, false).unwrap();
    assert_eq!(checked["limit"], 5);
    assert_eq!(checked["min_cost"], 0.5);
    for (bad, says) in [
        (serde_json::json!({"limit": "five"}), "whole number"),
        (serde_json::json!({"status": "broken"}), "one of error, ok"),
        (serde_json::json!({"nope": 1}), "unknown parameter 'nope'"),
        (serde_json::json!({"limit": [1]}), "must be"),
    ] {
        let e =
            commands::check_args(list, bad.as_object().unwrap(), Surface::Mcp, false).unwrap_err();
        assert!(e.usage && e.message.contains(says), "{}", e.message);
    }
    let show = commands::by_tool("traces_show").unwrap();
    let e = commands::check_args(show, &serde_json::Map::new(), Surface::Mcp, false).unwrap_err();
    assert!(
        e.message.contains("'trace_id' is required"),
        "{}",
        e.message
    );
    // A writing parameter is refused read-only, with what to do instead.
    let init = commands::by_tool("init").unwrap();
    let w = serde_json::json!({"write": true});
    let e = commands::check_args(init, w.as_object().unwrap(), Surface::Mcp, false).unwrap_err();
    assert!(e.message.contains("--allow-write"), "{}", e.message);
    assert!(commands::check_args(init, w.as_object().unwrap(), Surface::Mcp, true).is_ok());
    // Local file paths are command line only.
    let e = commands::check_args(
        init,
        serde_json::json!({"env_file": "x"}).as_object().unwrap(),
        Surface::Mcp,
        true,
    )
    .unwrap_err();
    assert!(e.message.contains("command line only"), "{}", e.message);
}

#[test]
fn command_line_parsing() {
    let env = crate::common::Env::new(std::path::Path::new("."), "http://127.0.0.1:9");
    let (code, _, err) = crate::common::cli(&env, &["traces", "list", "--nope"]);
    assert_eq!(code, 2);
    assert!(err.contains("unknown option '--nope'"), "{err}");
    let (code, _, err) = crate::common::cli(&env, &["traces", "list", "--limit"]);
    assert_eq!(code, 2);
    assert!(err.contains("--limit needs a value"), "{err}");
    let (code, _, err) = crate::common::cli(&env, &["traces", "show"]);
    assert_eq!(code, 2);
    assert!(err.contains("'trace_id' is required"), "{err}");
    let (code, out, _) = crate::common::cli(&env, &["traces"]);
    assert_eq!(code, 2);
    assert!(
        out.contains("traces list") && out.contains("traces show"),
        "{out}"
    );
    let (code, _, err) = crate::common::cli(&env, &["traces", "frob"]);
    assert_eq!(code, 2);
    assert!(err.contains("unknown command"), "{err}");
}
