//! Settings for `qulight hook`: environment variables first, then the config file, then
//! defaults.
//!
//! The config file is a small TOML subset (`key = value` lines, `#` comments), so no TOML
//! library is needed:
//!
//! ```toml
//! endpoint = "https://qulight.example.com"
//! api_key = "ql_..."
//! timeout_ms = 2000
//! capture_content = true
//! allow_insecure = false
//! ```

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Default server: the OTLP/HTTP port on this machine.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:4318";

/// Environment variable names.
pub(crate) mod vars {
    pub(crate) const ENDPOINT: &str = "QULIGHT_ENDPOINT";
    pub(crate) const API_KEY: &str = "QULIGHT_API_KEY";
    pub(crate) const TIMEOUT_MS: &str = "QULIGHT_HOOK_TIMEOUT_MS";
    pub(crate) const CAPTURE_CONTENT: &str = "QULIGHT_HOOK_CAPTURE_CONTENT";
    pub(crate) const MAX_CONTENT_BYTES: &str = "QULIGHT_HOOK_MAX_CONTENT_BYTES";
    pub(crate) const SPOOL_MAX_BYTES: &str = "QULIGHT_HOOK_SPOOL_MAX_BYTES";
    pub(crate) const DIR: &str = "QULIGHT_HOOK_DIR";
    pub(crate) const CONFIG: &str = "QULIGHT_HOOK_CONFIG";
    pub(crate) const DISABLED: &str = "QULIGHT_HOOK_DISABLED";
    pub(crate) const ALLOW_INSECURE: &str = "QULIGHT_ALLOW_INSECURE";
}

/// One `qulight hook` setting as documented. `qulight hook --help`, the environment
/// lookup in [`Config::load_from`] and the docs site's configuration reference all read this
/// list, so they cannot drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingDoc {
    /// Environment variable.
    pub env: &'static str,
    /// Key in `hook.toml`, when the setting can be set there.
    pub file: Option<&'static str>,
    /// Default value, as shown to people.
    pub default: &'static str,
    /// What it does, in one sentence.
    pub help: &'static str,
}

/// Every `qulight hook` setting, in `--help` order.
pub const SETTINGS: &[SettingDoc] = &[
    SettingDoc {
        env: vars::ENDPOINT,
        file: Some("endpoint"),
        default: DEFAULT_ENDPOINT,
        help: "server URL; /v1/traces and /v1/logs are added to it",
    },
    SettingDoc {
        env: vars::API_KEY,
        file: Some("api_key"),
        default: "none",
        help: "API key, sent as a Bearer token",
    },
    SettingDoc {
        env: vars::TIMEOUT_MS,
        file: Some("timeout_ms"),
        default: "2000",
        help: "network budget per hook run in milliseconds, 50 to 30000",
    },
    SettingDoc {
        env: vars::CAPTURE_CONTENT,
        file: Some("capture_content"),
        default: "true",
        help: "false keeps only names, ids, model, timings, counts and token usage (no prompts, responses, tool data, error text or paths)",
    },
    SettingDoc {
        env: vars::ALLOW_INSECURE,
        file: Some("allow_insecure"),
        default: "false",
        help: "true allows a plain http:// server on another machine (refused by default: key and data would travel unencrypted)",
    },
    SettingDoc {
        env: vars::MAX_CONTENT_BYTES,
        file: Some("max_content_bytes"),
        default: "65536",
        help: "longest content string kept, in bytes (at least 256); longer ones are cut",
    },
    SettingDoc {
        env: vars::SPOOL_MAX_BYTES,
        file: Some("spool_max_bytes"),
        default: "67108864",
        help: "most bytes kept in the local spool while the server cannot be reached",
    },
    SettingDoc {
        env: vars::DIR,
        file: None,
        default: "qulight/hook in the user state folder",
        help: "folder for the spool, per-session state and the hook log",
    },
    SettingDoc {
        env: vars::CONFIG,
        file: None,
        default: "qulight/hook.toml in the user config folder",
        help: "config file to read",
    },
    SettingDoc {
        env: vars::DISABLED,
        file: Some("disabled"),
        default: "false",
        help: "true turns the hook off",
    },
];

/// Resolved settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Server base URL; `/v1/traces` and `/v1/logs` are appended.
    pub endpoint: String,
    /// Sent as `Authorization: Bearer <key>` when set.
    pub api_key: Option<String>,
    /// Network budget for one hook run, in milliseconds (all requests together).
    pub timeout_ms: u64,
    /// Send prompts, responses and tool input and output. Off keeps only structural fields:
    /// event names, ids, names, model, timings, counts, token usage and whether a step failed.
    pub capture_content: bool,
    /// Longest string kept in a content field, in bytes; longer ones are cut.
    pub max_content_bytes: usize,
    /// Most bytes kept in the local spool while the server is down; newer data is dropped
    /// past it.
    pub spool_max_bytes: u64,
    /// Folder for the spool, per-session state and the hook log.
    pub dir: PathBuf,
    /// When true, hook runs do nothing at all.
    pub disabled: bool,
    /// Allow a plain `http://` endpoint on another machine, which sends the key and the
    /// content unencrypted. Off by default: such an endpoint is refused.
    pub allow_insecure: bool,
    /// The config file that was read, if any.
    pub file: Option<PathBuf>,
}

impl Config {
    /// Defaults with the given data folder.
    #[must_use]
    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.to_owned(),
            api_key: None,
            timeout_ms: 2000,
            capture_content: true,
            max_content_bytes: 64 * 1024,
            spool_max_bytes: 64 * 1024 * 1024,
            dir,
            disabled: false,
            allow_insecure: false,
            file: None,
        }
    }

    /// Reads settings from the process environment and the config file.
    #[must_use]
    pub fn load() -> Self {
        Self::load_from(&|name| env::var(name).ok())
    }

    /// Reads settings through `get_env` (tests pass a map instead of the real environment).
    pub fn load_from(get_env: &dyn Fn(&str) -> Option<String>) -> Self {
        let dir = get_env(vars::DIR)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| default_dir(get_env));
        // No home folder and no QULIGHT_HOOK_DIR: the only place left would be the shared
        // temp folder, where another local user could read the spool or plant files. Stay off.
        let no_dir = dir.is_none();
        let mut config =
            Self::with_dir(dir.unwrap_or_else(|| env::temp_dir().join("qulight-hook")));

        let file = get_env(vars::CONFIG)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| config_home(get_env).map(|h| h.join("qulight").join("hook.toml")));
        if let Some(path) = file
            && let Ok(text) = fs::read_to_string(&path)
        {
            for (key, value) in parse_kv(&text) {
                config.set(&key, &value);
            }
            config.file = Some(path);
        }

        for setting in SETTINGS {
            let Some(key) = setting.file else { continue };
            if let Some(value) = get_env(setting.env).filter(|v| !v.is_empty()) {
                config.set(key, &value);
            }
        }
        if no_dir {
            config.disabled = true;
        }
        config
    }

    /// Applies one setting; unknown keys and bad values are ignored.
    fn set(&mut self, key: &str, value: &str) {
        match key {
            "endpoint" => value
                .trim()
                .trim_end_matches('/')
                .clone_into(&mut self.endpoint),
            "api_key" => self.api_key = Some(value.trim().to_owned()).filter(|k| !k.is_empty()),
            "timeout_ms" => {
                if let Ok(v) = value.trim().parse::<u64>() {
                    self.timeout_ms = v.clamp(50, 30_000);
                }
            }
            "capture_content" => {
                if let Some(b) = parse_bool(value) {
                    self.capture_content = b;
                }
            }
            "max_content_bytes" => {
                if let Ok(v) = value.trim().parse::<usize>() {
                    self.max_content_bytes = v.max(256);
                }
            }
            "spool_max_bytes" => {
                if let Ok(v) = value.trim().parse() {
                    self.spool_max_bytes = v;
                }
            }
            "disabled" => {
                if let Some(b) = parse_bool(value) {
                    self.disabled = b;
                }
            }
            "allow_insecure" => {
                if let Some(b) = parse_bool(value) {
                    self.allow_insecure = b;
                }
            }
            _ => {}
        }
    }

    /// Why the endpoint must not be used, if it must not: a plain `http://` URL to a host
    /// other than this machine, unless `allow_insecure` is set. The API key and the content
    /// would cross the network unencrypted.
    #[must_use]
    pub fn insecure_endpoint(&self) -> Option<String> {
        if self.allow_insecure || !is_cleartext_remote(&self.endpoint) {
            return None;
        }
        Some(format!(
            "refusing to send to {}: plain http:// to another machine sends the API key and              content unencrypted. Use https://, or set allow_insecure = true              (QULIGHT_ALLOW_INSECURE=true) on a network you trust",
            crate::transport::without_userinfo(&self.endpoint)
        ))
    }

    /// The full URL for one OTLP signal (`traces` or `logs`).
    #[must_use]
    pub fn signal_url(&self, signal: &str) -> String {
        let base = self.endpoint.trim_end_matches('/');
        // Accept an endpoint given with a signal path, like OTEL_EXPORTER_OTLP_*_ENDPOINT.
        let base = ["/v1/traces", "/v1/logs", "/v1/metrics"]
            .iter()
            .find_map(|suffix| base.strip_suffix(suffix))
            .unwrap_or(base);
        format!("{base}/v1/{signal}")
    }
}

/// True for an `http://` URL whose host is not a loopback address or `localhost`.
fn is_cleartext_remote(url: &str) -> bool {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    !loopback
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parses `key = value` lines. Values may be bare or double-quoted (with `\"` and `\\`).
fn parse_kv(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else {
            continue;
        };
        let rest = rest.trim();
        let value = if let Some(quoted) = rest.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = quoted.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => {
                        if let Some(next) = chars.next() {
                            value.push(next);
                        }
                    }
                    c => value.push(c),
                }
            }
            value
        } else {
            rest.split('#').next().unwrap_or("").trim().to_owned()
        };
        out.push((key.trim().to_owned(), value));
    }
    out
}

/// The user's home folder.
pub(crate) fn home_dir(get_env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    get_env(var)
        .or_else(|| get_env("HOME"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn config_home(get_env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(appdata) = get_env("APPDATA").filter(|a| !a.is_empty()) {
            return Some(PathBuf::from(appdata));
        }
    } else if let Some(xdg) = get_env("XDG_CONFIG_HOME").filter(|x| Path::new(x).is_absolute()) {
        return Some(PathBuf::from(xdg));
    }
    home_dir(get_env).map(|h| h.join(".config"))
}

fn default_dir(get_env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(local) = get_env("LOCALAPPDATA").filter(|l| !l.is_empty()) {
            return Some(PathBuf::from(local).join("qulight").join("hook"));
        }
    } else if let Some(xdg) = get_env("XDG_STATE_HOME").filter(|x| Path::new(x).is_absolute()) {
        return Some(PathBuf::from(xdg).join("qulight").join("hook"));
    }
    home_dir(get_env).map(|h| h.join(".local").join("state").join("qulight").join("hook"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn parses_toml_subset() {
        let kv = parse_kv(
            "# comment\n[hook]\nendpoint = \"https://x.example/\" # trailing\napi_key=\"a\\\"b\"\ntimeout_ms = 1500 # ms\nbad line\n",
        );
        assert_eq!(
            kv,
            vec![
                ("endpoint".into(), "https://x.example/".into()),
                ("api_key".into(), "a\"b".into()),
                ("timeout_ms".into(), "1500".into()),
            ]
        );
    }

    #[test]
    fn env_beats_file_beats_default() {
        let dir = env::temp_dir().join(format!("qulight-hook-cfg-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hook.toml");
        fs::write(
            &file,
            "endpoint = \"http://file:1\"\napi_key = \"from-file\"\ncapture_content = off\n",
        )
        .unwrap();
        let file_str = file.to_string_lossy().into_owned();
        let dir_str = dir.to_string_lossy().into_owned();
        let get = env_of(&[
            (vars::CONFIG, &file_str),
            (vars::DIR, &dir_str),
            (vars::ENDPOINT, "http://env:2/"),
        ]);
        let c = Config::load_from(&get);
        assert_eq!(c.endpoint, "http://env:2");
        assert_eq!(c.api_key.as_deref(), Some("from-file"));
        assert!(!c.capture_content);
        assert_eq!(c.timeout_ms, 2000);
        assert_eq!(c.dir, dir);
        assert_eq!(c.file.as_deref(), Some(file.as_path()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_home_means_off_not_the_shared_temp_folder() {
        let c = Config::load_from(&env_of(&[]));
        assert!(c.disabled);
        let c = Config::load_from(&env_of(&[(vars::DIR, "/somewhere/private")]));
        assert!(!c.disabled);
        assert_eq!(c.dir, PathBuf::from("/somewhere/private"));
    }

    #[test]
    fn cleartext_to_another_machine_is_refused() {
        for url in [
            "http://127.0.0.1:4318",
            "http://localhost:4318/",
            "HTTP://LOCALHOST",
            "http://[::1]:4318",
            "http://127.0.0.2",
            "http://u:p@127.0.0.1:4318",
            "https://qulight.example.com",
            "https://10.0.0.5:4318",
        ] {
            assert!(!is_cleartext_remote(url), "{url}");
        }
        for url in [
            "http://qulight.example.com",
            "http://10.0.0.5:4318",
            "http://[2001:db8::1]:4318",
            "http://localhost.evil.example",
            "http://127.0.0.1@evil.example",
        ] {
            assert!(is_cleartext_remote(url), "{url}");
        }
        let mut c = Config::with_dir(PathBuf::from("."));
        assert!(c.insecure_endpoint().is_none());
        c.endpoint = "http://u:secret@qulight.example.com:4318".into();
        let e = c.insecure_endpoint().unwrap();
        assert!(e.contains("allow_insecure") && !e.contains("secret"), "{e}");
        c.set("allow_insecure", "true");
        assert!(c.insecure_endpoint().is_none());
    }

    #[test]
    fn signal_urls() {
        let mut c = Config::with_dir(PathBuf::from("."));
        assert_eq!(c.signal_url("traces"), "http://127.0.0.1:4318/v1/traces");
        c.endpoint = "https://p.example/base/v1/logs".into();
        assert_eq!(c.signal_url("traces"), "https://p.example/base/v1/traces");
    }

    /// The documented settings match the code: every file key is one `set` knows, the
    /// documented defaults are the real ones, and each variable is read from the environment.
    #[test]
    fn documented_settings_match_the_code() {
        let defaults = Config::with_dir(PathBuf::from("."));
        let shown = |key: &str| -> String {
            match key {
                "endpoint" => defaults.endpoint.clone(),
                "api_key" => "none".to_owned(),
                "timeout_ms" => defaults.timeout_ms.to_string(),
                "capture_content" => defaults.capture_content.to_string(),
                "allow_insecure" => defaults.allow_insecure.to_string(),
                "max_content_bytes" => defaults.max_content_bytes.to_string(),
                "spool_max_bytes" => defaults.spool_max_bytes.to_string(),
                "disabled" => defaults.disabled.to_string(),
                other => format!("documented key '{other}' is not handled here"),
            }
        };
        for s in SETTINGS {
            let Some(key) = s.file else { continue };
            assert_eq!(s.default, shown(key), "{}", s.env);
            // A value different from the default, set through the environment, must change
            // the config: proves the variable is read and the key is known to `set`.
            let value = match key {
                "capture_content" | "disabled" | "allow_insecure" => {
                    if s.default == "true" {
                        "false"
                    } else {
                        "true"
                    }
                }
                "endpoint" => "https://other.example",
                "api_key" => "ql_x",
                _ => "1000",
            };
            let get = env_of(&[(vars::DIR, "/private"), (s.env, value)]);
            let mut base = Config::with_dir(PathBuf::from("/private"));
            base.file = None;
            assert_ne!(Config::load_from(&get), base, "{} is not read", s.env);
        }
        let envs: Vec<&str> = SETTINGS.iter().map(|s| s.env).collect();
        for var in [
            vars::ENDPOINT,
            vars::API_KEY,
            vars::TIMEOUT_MS,
            vars::CAPTURE_CONTENT,
            vars::MAX_CONTENT_BYTES,
            vars::SPOOL_MAX_BYTES,
            vars::DIR,
            vars::CONFIG,
            vars::DISABLED,
            vars::ALLOW_INSECURE,
        ] {
            assert!(envs.contains(&var), "{var} is not documented");
        }
    }
}
