//! `qulight settings show` and `qulight settings set`.

use crate::common::{Env, cli};

#[test]
fn set_writes_the_file_and_show_reads_it() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("qulight.toml");
    std::fs::write(
        &file,
        "# my settings\nui = true\n\n[project_retention_days]\nweb = 3\n",
    )
    .unwrap();
    let env = Env::new(tmp.path(), "http://127.0.0.1:9").set("QULIGHT_SEAL_AFTER_MINUTES", "5");
    let (code, out, err) = cli(&env, &["settings", "set", "retention_days", "30"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("restart `qulight serve`"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "# my settings\nui = true\n\nretention_days = 30\n[project_retention_days]\nweb = 3\n"
    );
    // A bad value or a key the server does not know leaves the file alone.
    let before = std::fs::read_to_string(&file).unwrap();
    let (code, _, err) = cli(&env, &["settings", "set", "retention_days", "many"]);
    assert_eq!(code, 2);
    assert!(err.contains("not written"), "{err}");
    let (code, _, err) = cli(&env, &["settings", "set", "no_such_thing", "1"]);
    assert_eq!(code, 2);
    assert!(err.contains("unknown setting"), "{err}");
    let (code, _, err) = cli(&env, &["settings", "set", "max_inflight_bytes", "1KiB"]);
    assert_eq!(code, 2, "{err}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);

    // An environment variable wins over the file, and set says so.
    let (code, out, _) = cli(&env, &["settings", "set", "seal_after_minutes", "30"]);
    assert_eq!(code, 0);
    assert!(out.contains("QULIGHT_SEAL_AFTER_MINUTES is set"), "{out}");

    let (code, out, err) = cli(&env, &["settings", "show", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let get = |k: &str| {
        v["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == k)
            .unwrap()
            .clone()
    };
    assert_eq!(get("retention_days")["value"], "30");
    assert_eq!(get("retention_days")["source"], "config file");
    assert_eq!(
        get("seal_after_minutes")["source"],
        "environment QULIGHT_SEAL_AFTER_MINUTES"
    );
    assert_eq!(get("http_listen")["source"], "default");
    assert_eq!(get("project_retention_days")["value"], "web=3");
}

#[test]
fn secrets_are_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env::new(tmp.path(), "http://127.0.0.1:9");
    let (code, out, err) = cli(
        &env,
        &["settings", "set", "s3_secret_access_key", "hunter2"],
    );
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains("hunter2"), "{out}");
    let (_, out, _) = cli(&env, &["settings", "show"]);
    assert!(
        !out.contains("hunter2") && out.contains("(set, hidden)"),
        "{out}"
    );
    let env = env.set("QULIGHT_S3_SECRET_ACCESS_KEY", "from-env");
    let (_, out, _) = cli(&env, &["settings", "show", "--json"]);
    assert!(!out.contains("from-env"), "{out}");
}
