//! `qulight delete` and `purge` against a fake server: the count first, the question,
//! `--yes`, MCP that only counts until `yes`, and what a refused key is told.

use serde_json::{Value, json};

use crate::common::{Env, Fake, cli, json};

fn server() -> Fake {
    Fake::start(|s| {
        if s.target == "/api/v1/me" {
            return json(200, &json!({"project": "default"}));
        }
        if s.target.starts_with("/api/v1/purge") {
            return json(200, &json!({"days": ["2026-12-01"]}));
        }
        let dry = s.target.contains("dry_run=true");
        json(
            200,
            &json!({"dry_run": dry, "traces": 3, "days": ["2026-12-01", "2026-12-02"],
                    "purged": false, "removed_from_disk_by": if dry { Value::Null } else { json!("2026-12-16T14:00:00.000Z") }}),
        )
    })
}

fn deletes(fake: &Fake) -> Vec<String> {
    let seen = fake.seen.lock().unwrap();
    seen.iter()
        .filter(|s| s.method == "DELETE")
        .map(|s| s.target.clone())
        .collect()
}

fn cli_with_stdin(env: &Env, args: &[&str], stdin: &str) -> (u8, String, String) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let get = |k: &str| env.get(k);
    let mut input = std::io::Cursor::new(stdin.as_bytes().to_vec());
    let code = qulight_agent::cli::run(&args, &get, &mut input, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn the_command_line_counts_then_asks() {
    let fake = server();
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url).set("QULIGHT_API_KEY", "ql_admin");
    // No answer: nothing deleted.
    let (code, _, err) = cli(&env, &["delete", "--user", "u1"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("This deletes 3 traces on 2 days"), "{err}");
    assert!(err.contains("from project 'default'"), "{err}");
    assert!(err.contains("not deleted"), "{err}");
    assert_eq!(deletes(&fake), ["/api/v1/traces?user=u1&dry_run=true"]);
    // "yes": deleted.
    let (code, out, err) = cli_with_stdin(&env, &["delete", "--user", "u1"], "yes\n");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Deleted 3 traces"), "{out}");
    assert!(
        out.contains("removed from disk by 2026-12-16T14:00:00.000Z"),
        "{out}"
    );
    assert_eq!(deletes(&fake).last().unwrap(), "/api/v1/traces?user=u1");
    // --dry-run only counts; --yes does not ask.
    let (code, out, _) = cli(&env, &["delete", "--session-id", "s 1", "--dry-run"]);
    assert_eq!(code, 0);
    assert!(out.contains("Would delete 3 traces"), "{out}");
    let n = deletes(&fake).len();
    let (code, _, err) = cli(
        &env,
        &[
            "delete",
            "--trace-id",
            "a",
            "--trace-id",
            "b",
            "--yes",
            "--purge",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let all = deletes(&fake);
    assert_eq!(all.len(), n + 1);
    assert_eq!(all[n], "/api/v1/traces?trace_id=a%2Cb&purge=true");
    let seen = fake.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .all(|s| s.authorization.as_deref() == Some("Bearer ql_admin"))
    );
    drop(seen);
    let (code, out, _) = cli(&env, &["purge", "--day", "2026-12-01"]);
    assert_eq!(code, 0);
    assert!(out.contains("gone from disk"), "{out}");
    let seen = fake.seen.lock().unwrap().clone();
    let last = seen.last().unwrap();
    assert_eq!(
        (last.method.as_str(), last.target.as_str()),
        ("POST", "/api/v1/purge?day=2026-12-01")
    );
}

#[test]
fn a_key_that_may_not_delete_is_told_what_to_do() {
    let fake = Fake::start(|_| {
        json(
            403,
            &json!({"error": {"code": "forbidden", "message": "this key may not delete data"}}),
        )
    });
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url).set("QULIGHT_API_KEY", "ql_read");
    let (code, _, err) = cli(&env, &["delete", "--all", "--yes"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("may not delete") && err.contains("--scope admin"),
        "{err}"
    );
}

#[test]
fn mcp_only_counts_until_yes() {
    use qulight_agent::mcp::{Options, Server};
    use qulight_agent::{Ctx, Surface};
    let fake = server();
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let get = |k: &str| env.get(k);
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": qulight_agent::mcp::PROTOCOL,
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let call = |id: u64, name: &str, args: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": name, "arguments": args, "_meta": meta}})
        .to_string()
    };
    let run = |allow_write: bool, lines: &[String]| -> Vec<Value> {
        let ctx = Ctx {
            env: &get,
            cwd: std::env::current_dir().unwrap(),
            allow_write: true,
            surface: Surface::Cli,
        };
        let mut server = Server::new(
            Options {
                allow_write,
                allow_delete: allow_write,
                ..Options::default()
            },
            ctx,
        );
        let mut out = Vec::new();
        server
            .serve(
                &mut std::io::Cursor::new((lines.join("\n") + "\n").into_bytes()),
                &mut out,
            )
            .unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    // Read-only: refused, nothing sent.
    let out = run(false, &[call(1, "delete", json!({"user": "u1"}))]);
    assert_eq!(out[0]["result"]["isError"], true, "{}", out[0]);
    assert_eq!(deletes(&fake).len(), 0);
    let unconfirmed = run(true, &[call(1, "delete", json!({"user":"u1","yes":true}))]);
    assert_eq!(unconfirmed[0]["result"]["isError"], true);
    assert_eq!(deletes(&fake).len(), 0);
    // With both flags: a count, then the delete once `yes` is given.
    let out = run(
        true,
        &[
            call(1, "delete", json!({"user": "u1"})),
            call(2, "delete", json!({"user": "u1", "yes": true})),
        ],
    );
    let first = out[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(first.contains("Nothing was deleted yet"), "{first}");
    assert_eq!(
        deletes(&fake),
        [
            "/api/v1/traces?user=u1&dry_run=true",
            "/api/v1/traces?user=u1"
        ]
    );
}
