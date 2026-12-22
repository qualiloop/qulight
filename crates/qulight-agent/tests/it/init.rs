//! `qulight init`: server found or not, key needed or not, SDKs detected, the plan, the env
//! file written without showing secrets, and the test span.

use serde_json::{Value, json};

use crate::common::{Env, Fake, cli, json as answer};

/// A server that takes data without a key and stores what it gets.
fn open_server() -> Fake {
    let stored = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    Fake::start(move |s| match (s.method.as_str(), s.target.as_str()) {
        ("GET", "/health") => (200, "text/plain", b"ok\n".to_vec()),
        ("GET", "/api/v1/me") => answer(200, &json!({"project": "default", "version": "0.1.0"})),
        ("POST", "/v1/traces") => {
            let v: Value = serde_json::from_slice(&s.body).unwrap();
            let id = v["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["traceId"]
                .as_str()
                .unwrap()
                .to_owned();
            stored.lock().unwrap().push(id);
            answer(200, &json!({}))
        }
        ("GET", t) if t.starts_with("/api/v1/traces/") => {
            let id = &t["/api/v1/traces/".len()..];
            if stored.lock().unwrap().iter().any(|s| s == id) {
                answer(200, &json!({"trace_id": id}))
            } else {
                answer(
                    404,
                    &json!({"error": {"code": "not_found", "message": "no such trace"}}),
                )
            }
        }
        _ => (404, "text/plain", Vec::new()),
    })
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("shop-bot");
    std::fs::create_dir(&app).unwrap();
    for (name, text) in files {
        std::fs::write(app.join(name), text).unwrap();
    }
    tmp
}

fn plan(env: &Env, dir: &std::path::Path, extra: &[&str]) -> Value {
    let d = dir.display().to_string();
    let mut args = vec!["init", "--json", "--dir", d.as_str()];
    args.extend(extra);
    let (code, out, err) = cli(env, &args);
    assert_eq!(code, 0, "{err}");
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

#[test]
fn project_server_is_local_and_cannot_redirect_a_reader_key() {
    let local = open_server();
    let tmp = project(&[
        ("requirements.txt", "openai\n"),
        (
            ".env",
            &format!(
                "\u{feff}export QULIGHT_TRACE_ENDPOINT=\"{}/v1/traces\"\r\n",
                local.url
            ),
        ),
    ]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), "").set("QULIGHT_API_KEY", "private-reader");
    let p = plan(&env, &app, &["--check"]);
    assert_eq!(p["server"]["endpoint"], local.url);
    assert_eq!(p["server"]["from_project"], true);
    assert_eq!(p["existing_tracing"], false);
    assert_eq!(p["check"]["stored"], true);
    assert!(
        local
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|s| s.authorization.is_none())
    );
    assert!(!p.to_string().contains("private-reader"));
    let (code, text, error) = cli(
        &env,
        &["status", "--project-dir", app.to_str().unwrap(), "--json"],
    );
    assert_eq!(code, 0, "{error}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["endpoint"],
        local.url
    );
    assert!(
        local
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|s| s.authorization.is_none())
    );
    let other = open_server();
    let explicit = Env::new(tmp.path(), &other.url);
    let p = plan(&explicit, &app, &[]);
    assert_eq!(p["server"]["endpoint"], other.url);
    assert_eq!(p["existing_tracing"], true);
    for unsafe_url in [
        "https://example.invalid",
        "http://localhost:14318@other",
        "http://127.0.0.1:1234/?secret",
    ] {
        std::fs::write(
            app.join(".env"),
            format!("QULIGHT_TRACE_ENDPOINT={unsafe_url}\n"),
        )
        .unwrap();
        let (exit, _, err) = cli(&env, &["init", "--dir", app.to_str().unwrap()]);
        assert_ne!(exit, 0);
        assert!(err.contains("QULIGHT_ENDPOINT") && !err.contains(unsafe_url));
    }
}

#[test]
fn preserve_windows_newlines_and_distinguish_observed_sdk_versions() {
    let local = open_server();
    let tmp = project(&[("requirements.txt", "openai\n"), (".env", "A=one\r\nB=two")]);
    let app = tmp.path().join("shop-bot");
    std::fs::create_dir_all(app.join(".venv/Lib/site-packages/openai-3.46.0.dist-info")).unwrap();
    let env = Env::new(tmp.path(), &local.url);
    let p = plan(&env, &app, &["--write"]);
    assert_eq!(
        p["steps"][0]["sdks"][0]["local_versions"],
        json!(["3.46.0"])
    );
    let warnings = p["warnings"].to_string();
    assert!(!warnings.contains("3.46.0") && !warnings.contains("3.66.0"));
    assert!(
        p["steps"][0]["sdks"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("3.66.0")
    );
    let expected = format!(
        "A=one\r\nB=two\r\n# Qulight Observability (qulight init)\r\nQULIGHT_TRACE_ENDPOINT={}\r\n",
        local.url
    );
    assert_eq!(std::fs::read_to_string(app.join(".env")).unwrap(), expected);
    assert_eq!(plan(&env, &app, &["--write"])["env_file"]["written"], false);
}

#[test]
fn verify_one_connected_turn_instead_of_individual_calls() {
    let check = "11".repeat(16);
    let trace = "22".repeat(16);
    let local = Fake::start(|s| {
        let Some(id) = s.target.strip_prefix("/api/v1/traces/") else {
            return answer(200, &json!({}));
        };
        let mut rows = if id.starts_with("11") {
            json!([{"service":"qulight-init/shop-bot","name":"qulight init check","start_unix_nano":"1"}])
        } else {
            json!([
                {"span_id":"a","kind":"agent","name":"turn","session_id":"hidden-session"},
                {"span_id":"b","parent_span_id":"a","kind":"llm"},
                {"span_id":"c","parent_span_id":"a","kind":"tool","name":"web_search"},
                {"span_id":"d","parent_span_id":"a","kind":"llm"}
            ])
        };
        if !id.starts_with("11") {
            for row in rows.as_array_mut().unwrap() {
                row["service"] = json!("shop-bot");
                row["start_unix_nano"] = json!("10");
            }
            match &id[..2] {
                "33" => rows[2]["parent_span_id"] = json!("missing"),
                "44" => rows[1]["session_id"] = json!("other"),
                "55" => rows[3]["service"] = json!("other"),
                "66" => rows[2]["parent_span_id"] = json!("c"),
                "77" => rows[3]["start_unix_nano"] = json!("1"),
                "88" => rows[0]["session_id"] = Value::Null,
                "99" => rows = json!([rows[1]]),
                _ => {}
            }
        }
        answer(200, &json!({"trace":{"trace_id":id},"spans":rows}))
    });
    let tmp = project(&[("requirements.txt", "openai\n")]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &local.url);
    let verify = |id: &str, count: &str, tool: &str| {
        let p = plan(
            &env,
            &app,
            &[
                "--after-check",
                &check,
                "--verify-trace",
                id,
                "--expect-models",
                count,
                "--expect-tool",
                tool,
                "--expect-session",
            ],
        );
        assert!(!p.to_string().contains("hidden-session"));
        p["application"].clone()
    };
    let good = verify(&trace, "2", "web_search");
    assert_eq!(good["verified"], true, "{good}");
    assert_eq!(good["coverage"]["tools"], 1);
    assert_eq!(verify(&trace, "1", "web_search")["verified"], false);
    assert_eq!(verify(&trace, "2", "other")["verified"], false);
    for bad in ["33", "44", "55", "66", "77", "88", "99"] {
        assert_eq!(
            verify(&bad.repeat(16), "2", "web_search")["verified"],
            false
        );
    }
    let single = plan(
        &env,
        &app,
        &["--after-check", &check, "--verify-trace", &"99".repeat(16)],
    );
    assert_eq!(single["application"]["verified"], true);
    assert_eq!(single["application"]["coverage"]["grouped"], false);
    assert_eq!(
        single["application"]["coverage"]["structure_checked"],
        false
    );
}

#[test]
fn python_openai_plan_on_a_keyless_local_server() {
    let fake = open_server();
    let tmp = project(&[("requirements.txt", "openai==3.66.0\nlangchain-openai\n")]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    let p = plan(&env, &app, &[]);
    assert_eq!(p["service"], "shop-bot");
    assert_eq!(p["server"]["reachable"], true);
    assert_eq!(p["server"]["key_needed"], false);
    assert_eq!(p["detected"][0]["language"], "python");
    assert_eq!(p["detected"][0]["sdks"], json!(["openai", "langchain"]));
    let step = &p["steps"][0];
    assert_eq!(step["recipe"], "python-qulight");
    assert_eq!(step["sdks"][0]["checked"], "fake-model");
    assert!(
        step["install"]
            .as_str()
            .unwrap()
            .contains("qulight init --install-python")
    );
    assert!(
        step["snippet"]
            .as_str()
            .unwrap()
            .contains("service_name=\"shop-bot\"")
    );
    assert_eq!(
        step["alternatives"],
        json!(["python-openllmetry", "python-otel-genai"])
    );
    assert_eq!(p["env"]["QULIGHT_TRACE_ENDPOINT"], fake.url);
    // No key needed: no header variable.
    assert!(p["env"].get("QULIGHT_TRACE_HEADERS").is_none());
    assert_eq!(p["env_file"]["written"], false);
    assert!(!app.join(".env").exists());

    // The text plan says the same for people.
    let (_, text, _) = cli(&env, &["init", "--dir", app.to_str().unwrap()]);
    assert!(
        text.contains("Qulight Python")
            && text.contains("checked with Qulight against a fake model server"),
        "{text}"
    );
    assert!(text.contains("qulight init --install-python"), "{text}");
}

#[test]
fn node_openllmetry_keeps_a_header_on_a_keyless_server() {
    // Without TRACELOOP_HEADERS the Node SDK sends `Authorization: Bearer undefined`.
    let fake = open_server();
    let tmp = project(&[("package.json", r#"{"dependencies": {"openai": "^6.0.0"}}"#)]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    let p = plan(&env, &app, &[]);
    assert_eq!(p["steps"][0]["recipe"], "node-openllmetry");
    assert_eq!(p["env"]["TRACELOOP_HEADERS"], "x-qulight-keyless=1");
    assert!(
        p["steps"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("require('@traceloop/node-server-sdk')")
    );
}

#[test]
fn write_appends_and_check_confirms() {
    let fake = open_server();
    let tmp = project(&[
        (
            "package.json",
            r#"{"dependencies":{"ai":"^7","openai":"^5"}}"#,
        ),
        (
            ".env",
            "OPENAI_API_KEY=sk-test\nOTEL_EXPORTER_OTLP_ENDPOINT=http://mine:1",
        ),
    ]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    let p = plan(&env, &app, &["--write", "--check", "--service", "shop"]);
    let ids: Vec<&str> = p["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["recipe"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["node-openllmetry", "node-vercel-ai"]);
    assert_eq!(p["steps"][0]["sdks"][0]["checked"], "fake-model");
    assert_eq!(p["env_file"]["written"], true);
    assert_eq!(
        p["env_file"]["kept"],
        json!(["OTEL_EXPORTER_OTLP_ENDPOINT"])
    );
    let text = std::fs::read_to_string(app.join(".env")).unwrap();
    // The user's lines are untouched; new ones follow.
    assert!(
        text.starts_with(
            "OPENAI_API_KEY=sk-test\nOTEL_EXPORTER_OTLP_ENDPOINT=http://mine:1\n# Qulight"
        ),
        "{text}"
    );
    assert!(
        text.contains(&format!("TRACELOOP_BASE_URL={}\n", fake.url)),
        "{text}"
    );
    assert_eq!(p["check"]["sent"], true, "{}", p["check"]);
    assert_eq!(p["check"]["stored"], true, "{}", p["check"]);
    assert_eq!(p["application"]["verified"], false);
    assert!(p["env"].get("TRACELOOP_TELEMETRY").is_none());
    // The probe stays outside the application service.
    let posted = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.method == "POST")
        .cloned()
        .unwrap();
    let v: Value = serde_json::from_slice(&posted.body).unwrap();
    assert_eq!(
        v["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
        "qulight-init/shop"
    );
}

#[test]
fn a_key_is_made_written_and_never_printed() {
    let fake = Fake::start(|s| match s.target.as_str() {
        "/v1/traces" => answer(200, &json!({})),
        "/health" => (200, "text/plain", b"ok\n".to_vec()),
        _ => answer(
            401,
            &json!({"error": {"code": "unauthenticated", "message": "API key required"}}),
        ),
    });
    let tmp = project(&[
        (
            "pyproject.toml",
            "[project]\ndependencies = [\"anthropic>=2\"]\n",
        ),
        (".gitignore", "target\n"),
    ]);
    let app = tmp.path().join("shop-bot");
    // The server's settings file (empty: defaults), as QULIGHT_CONFIG names it.
    std::fs::write(tmp.path().join("qulight.toml"), "").unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    let p = plan(&env, &app, &[]);
    assert_eq!(p["server"]["key_needed"], true);
    assert_eq!(
        p["env"]["QULIGHT_TRACE_HEADERS"],
        "x-api-key=<an ingest key: qulight key create <project>>"
    );

    let d = app.display().to_string();
    let attempt = || cli(&env, &["init", "--json", "--dir", &d, "--write"]);
    assert_ne!(attempt().0, 0);
    let folder = tmp.path().join("data");
    assert!(!folder.join("catalog.db").exists());
    std::fs::create_dir_all(&folder).unwrap();
    drop(qulight_catalog::Catalog::open(&folder.join("catalog.db")).unwrap());
    let (code, out, err) = attempt();
    assert_eq!(code, 0, "{err}");
    let text = std::fs::read_to_string(app.join(".env")).unwrap();
    let key = text
        .lines()
        .find_map(|l| l.strip_prefix("QULIGHT_TRACE_HEADERS=x-api-key="))
        .unwrap()
        .to_owned();
    assert!(key.starts_with("ql_"), "{text}");
    // The key is in the file only.
    assert!(!out.contains(&key) && !err.contains(&key), "{out}{err}");
    let p: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(p["env_file"]["key_created"], true);
    assert_eq!(
        p["env"]["QULIGHT_TRACE_HEADERS"],
        "x-api-key=<key, in the env file only>"
    );
    assert!(
        p["warnings"].to_string().contains(".gitignore"),
        "{}",
        p["warnings"]
    );
    // The key is in the catalog of the data folder `qulight serve` would use.
    let catalog =
        qulight_catalog::Catalog::open(&tmp.path().join("data").join("catalog.db")).unwrap();
    let (project, scope) = catalog.authenticate_key(&key).unwrap().unwrap();
    assert_eq!(project.name, "shop-bot");
    assert_eq!(scope, qulight_catalog::Scope::Ingest);
    // A second run finds the key and makes no other.
    let p = plan(&env, &app, &["--write"]);
    assert_eq!(p["server"]["key_in_env_file"], true);
    assert_eq!(p["env_file"]["written"], false);
    assert_eq!(catalog.keys().unwrap().len(), 1);
}

#[test]
fn no_key_is_made_when_it_could_not_be_written() {
    let fake = Fake::start(|s| match s.target.as_str() {
        "/health" => (200, "text/plain", b"ok\n".to_vec()),
        _ => answer(
            401,
            &json!({"error": {"code": "unauthenticated", "message": "API key required"}}),
        ),
    });
    // No SDK found, and a project whose header variable is set without a key.
    let tmp = project(&[]);
    let other = project(&[("requirements.txt", "openai\n")]);
    let other_app = other.path().join("shop-bot");
    std::fs::write(
        other_app.join(".env"),
        "QULIGHT_TRACE_HEADERS=x-other=1\nTRACELOOP_HEADERS=x-other=1\nOTEL_EXPORTER_OTLP_HEADERS=x-other=1\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("qulight.toml"), "").unwrap();
    let env = Env::new(tmp.path(), &fake.url);
    for app in [tmp.path().join("shop-bot"), other_app] {
        let p = plan(&env, &app, &["--write"]);
        assert_eq!(p["env_file"]["key_created"], false, "{p}");
        assert!(
            p["next"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n.as_str().unwrap().contains("no key was made")),
            "{}",
            p["next"]
        );
    }
    // Nothing in the catalog: a key that is never shown and never stored would be lost.
    let catalog = tmp.path().join("data").join("catalog.db");
    if catalog.exists() {
        let catalog = qulight_catalog::Catalog::open(&catalog).unwrap();
        assert_eq!(catalog.keys().unwrap().len(), 0);
    }
}

#[test]
fn server_down_offers_the_start_command() {
    // Keep the port taken for the whole test so no other process can grab it and answer. The
    // listener accepts and drops every connection at once, which is no server to the probe.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            drop(conn);
        }
    });
    let tmp = project(&[]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &format!("http://127.0.0.1:{port}"))
        .set("QULIGHT_DATA_DIR", "private data");
    let p = plan(&env, &app, &[]);
    assert_eq!(p["server"]["reachable"], false);
    assert_eq!(
        p["server"]["start_command"],
        format!(
            "qulight serve --data-dir \"private data\" --http-listen 127.0.0.1:{port} --grpc-listen off"
        )
    );
    assert_eq!(p["server"]["key_needed"], false);
    assert!(p["steps"].as_array().unwrap().is_empty(), "not empty");
    let next = p["next"].to_string();
    assert!(
        next.contains("qulight serve") && next.contains("--recipe"),
        "{next}"
    );
    // A recipe picked by hand.
    let p = plan(&env, &app, &["--recipe", "python-strands"]);
    assert_eq!(p["steps"][0]["recipe"], "python-strands");
    assert_eq!(p["steps"][0]["sdks"], json!([]));
    let (code, _, err) = cli(
        &env,
        &["init", "--dir", app.to_str().unwrap(), "--recipe", "nope"],
    );
    assert_eq!(code, 2);
    assert!(err.contains("unknown recipe 'nope'"), "{err}");
}

#[test]
fn repeat_setup_distinguishes_declarations_metadata_and_runtime() {
    let fake = open_server();
    let tmp = project(&[
        (
            "requirements.txt",
            "openai\ntraceloop-sdk==0.63.1\nopentelemetry-sdk<1.46\nopentelemetry-exporter-otlp-proto-http<1.46\n",
        ),
        ("app.py", "# Traceloop.init(app_name='ignored')\n"),
    ]);
    let dir = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    let first = plan(&env, &dir, &["--write"]);
    assert_eq!(
        first["steps"][0]["progress"],
        json!({"opentelemetry_api_versions":[],"packages":"declared","startup":"unknown"})
    );
    assert!(first["env"].get("TRACELOOP_TELEMETRY").is_none());
    assert!(first["steps"][0]["notes"].to_string().contains("aiohttp"));
    for pkg in [
        "traceloop_sdk-0.63.1",
        "opentelemetry_sdk-1.45.3",
        "opentelemetry_exporter_otlp_proto_http-1.45.3",
    ] {
        std::fs::create_dir_all(dir.join(format!(".venv/Lib/site-packages/{pkg}.dist-info")))
            .unwrap();
    }
    std::fs::write(
        dir.join("app.py"),
        "from traceloop.sdk import Traceloop\nTraceloop.init( app_name='shop-bot' )\n",
    )
    .unwrap();
    let repeat = plan(&env, &dir, &[]);
    assert_eq!(
        repeat["steps"][0]["progress"],
        json!({"opentelemetry_api_versions":[],"packages":"installed","startup":"detected"})
    );
    assert_eq!(repeat["application"]["status"], "pending");
    assert_eq!(repeat["env_file"]["missing"], json!([]));
    assert!(!repeat["next"].to_string().contains("installing"));
    assert!(!repeat["next"].to_string().contains("snippet"));
    assert!(!repeat["next"].to_string().contains("--write"));
    let site = dir.join(".venv/Lib/site-packages");
    std::fs::rename(
        site.join("opentelemetry_sdk-1.45.3.dist-info"),
        site.join("opentelemetry_sdk-1.46.2.dist-info"),
    )
    .unwrap();
    let conflict = plan(&env, &dir, &[]);
    assert_eq!(conflict["steps"][0]["progress"]["packages"], "conflict");
    assert!(conflict["next"].to_string().contains("disposable"));
}

#[test]
fn wrong_catalog_does_not_save_an_invalid_key() {
    let server = Fake::start(|s| match s.target.as_str() {
        "/health" => (200, "text/plain", b"ok\n".to_vec()),
        _ => answer(
            401,
            &json!({"error":{"code":"unauthenticated","message":"Key required"}}),
        ),
    });
    let tmp = project(&[("requirements.txt", "openai\n"), (".gitignore", ".env\n")]);
    let dir = tmp.path().join("data");
    std::fs::create_dir_all(&dir).unwrap();
    let catalog = qulight_catalog::Catalog::open(&dir.join("catalog.db")).unwrap();
    std::fs::write(tmp.path().join("qulight.toml"), "").unwrap();
    let env = Env::new(tmp.path(), &server.url);
    let app = tmp.path().join("shop-bot");
    let (code, _, err) = cli(&env, &["init", "--dir", app.to_str().unwrap(), "--write"]);
    assert_ne!(code, 0);
    assert!(err.contains("QULIGHT_DATA_DIR"), "{err}");
    assert!(!app.join(".env").exists());
    let keys = catalog.keys().unwrap();
    assert_eq!(keys.len(), 1);
    assert!(keys[0].revoked_at.is_some());
}

#[test]
fn native_python_is_explicit_safe_and_repeatable() {
    let fake = open_server();
    let tmp = project(&[
        ("requirements.txt", "openai\nanthropic\n"),
        (".env", "OTEL_EXPORTER_OTLP_HEADERS=x-api-key=other\n"),
    ]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    let path = app.join("qulight.py");
    let first = plan(&env, &app, &["--write"]);
    assert_eq!(first["server"]["ui_url"], format!("{}/", fake.url));
    assert_eq!(first["server"]["key_in_env_file"], false);
    assert!(!path.exists());
    let install = plan(&env, &app, &["--install-python", "--write", "--check"]);
    assert_eq!(install["steps"].as_array().unwrap().len(), 1);
    assert_eq!(install["python_module"]["written"], true);
    assert_eq!(install["steps"][0]["progress"]["startup"], "unknown");
    assert_eq!(install["check"]["stored"], true);
    assert_eq!(install["existing_tracing"], false);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        include_bytes!("../../../../sdk/python/qulight.py")
    );
    std::fs::write(
        app.join("app.py"),
        install["steps"][0]["snippet"].as_str().unwrap(),
    )
    .unwrap();
    let repeat = plan(&env, &app, &["--install-python", "--write"]);
    assert_eq!(repeat["python_module"]["written"], false);
    assert_eq!(repeat["env_file"]["written"], false);
    assert_eq!(repeat["steps"][0]["progress"]["startup"], "detected");
    assert_eq!(repeat["steps"][0]["progress"]["packages"], "not_required");
    assert!(!repeat["next"].to_string().contains("--install-python"));
    std::fs::write(&path, "# owned by user").unwrap();
    assert_eq!(plan(&env, &app, &[])["python_module"]["status"], "conflict");
    for extra in [vec!["--write"], vec!["--recipe", "python-openllmetry"]] {
        let mut args = vec!["init", "--dir", app.to_str().unwrap(), "--install-python"];
        args.extend(extra);
        assert_ne!(cli(&env, &args).0, 0);
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "# owned by user");
}

#[test]
fn nested_projects_and_optional_downgrade_are_visible() {
    let fake = open_server();
    let tmp = project(&[]);
    let root = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    for folder in [
        "agents/demo",
        ".venv/app",
        "node_modules/example",
        "target/fake",
    ] {
        let path = root.join(folder);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("requirements.txt"), "openai\n").unwrap();
    }
    let app = root.join("agents/demo");
    let plan0 = plan(&env, &root, &["--write"]);
    assert_eq!(plan0["candidates"], json!(["agents/demo"]));
    assert!(!app.join(".env").exists());
    std::fs::create_dir_all(
        app.join(".venv-py314/Lib/site-packages/opentelemetry_api-1.46.2.dist-info"),
    )
    .unwrap();
    let fallback = plan(&env, &app, &["--recipe", "python-openllmetry"]);
    assert!(fallback["warnings"].to_string().contains("1.46.2"));
    let native = plan(
        &env,
        &app,
        &["--env-file", "custom.env", "--service", "test\"app"],
    );
    let snippet = native["steps"][0]["snippet"].as_str().unwrap();
    assert!(snippet.contains("service_name=\"test\\\"app\""));
    assert!(snippet.contains("Path(qulight.__file__).resolve().parent / \"custom.env\""));
    assert!(snippet.contains("qulight.stats()"));
    assert!(!native["warnings"].to_string().contains("downgrade"));
    std::fs::write(
        app.join(".env"),
        "QULIGHT_TRACE_ENDPOINT=https://example.invalid\nQULIGHT_TRACE_HEADERS=x-api-key=private\n",
    )
    .unwrap();
    let conflict = plan(&env, &app, &[]);
    assert_eq!(conflict["server"]["key_in_env_file"], false);
    assert_eq!(conflict["existing_tracing"], true);
    assert!(!conflict.to_string().contains("private"));
    assert_ne!(
        cli(
            &env,
            &[
                "init",
                "--dir",
                app.to_str().unwrap(),
                "--install-python",
                "--write"
            ]
        )
        .0,
        0
    );
    assert!(!app.join("qulight.py").exists());
}

#[cfg(unix)]
#[test]
fn links_never_install_a_module_or_discover_external_apps() {
    let fake = open_server();
    let tmp = project(&[]);
    let app = tmp.path().join("shop-bot");
    let outside = project(&[("requirements.txt", "openai\n")]);
    let env = Env::new(tmp.path(), &fake.url);
    let target = outside.path().join("shop-bot");
    std::os::unix::fs::symlink(&target, app.join("external")).unwrap();
    std::os::unix::fs::symlink(target.join("qulight.py"), app.join("qulight.py")).unwrap();
    assert_eq!(plan(&env, &app, &[])["candidates"], json!([]));
    assert_ne!(
        cli(
            &env,
            &["init", "--dir", app.to_str().unwrap(), "--install-python"]
        )
        .0,
        0
    );
    assert!(!target.join("qulight.py").exists());
}

#[test]
fn preserve_capture_opt_out_when_migrating() {
    let fake = open_server();
    let tmp = project(&[
        ("requirements.txt", "openai\n"),
        (
            ".env",
            "TRACELOOP_TRACE_CONTENT=false\nTRACELOOP_TRACING_ENABLED=false\nQULIGHT_TRACE_SAMPLE_RATE=0.0\n",
        ),
    ]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    let native = plan(&env, &app, &["--install-python", "--write"]);
    assert_eq!(native["env"]["QULIGHT_TRACE_CONTENT"], "false");
    assert_eq!(native["env"]["QULIGHT_TRACE_ENABLED"], "false");
    assert!(native["warnings"].to_string().contains("sampling is zero"));
    assert!(
        std::fs::read_to_string(app.join(".env"))
            .unwrap()
            .contains("QULIGHT_TRACE_CONTENT=false")
    );
}

#[test]
fn native_provider_defaults_preserve_legacy_setups() {
    let fake = open_server();
    let tmp = project(&[]);
    let app = tmp.path().join("shop-bot");
    let env = Env::new(tmp.path(), &fake.url);
    for package in [
        "google-genai",
        "ollama",
        "boto3",
        "litellm",
        "langchain-google-genai",
        "langgraph",
    ] {
        std::fs::write(app.join("requirements.txt"), package).unwrap();
        let p = plan(&env, &app, &[]);
        assert_eq!(p["steps"][0]["recipe"], "python-qulight", "{package}");
        assert_eq!(p["steps"][0]["sdks"][0]["checked"], "fake-model");
    }
    for manifest in ["google-generativeai", "boto3\ntraceloop-sdk"] {
        std::fs::write(app.join("requirements.txt"), manifest).unwrap();
        let p = plan(&env, &app, &[]);
        assert_eq!(p["steps"][0]["recipe"], "python-openllmetry");
    }
}
