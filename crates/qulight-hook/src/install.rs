//! `qulight hook install <agent>`: writes (or, with `--dry-run`, prints) the hook config
//! each agent needs, keeping every hook the user already has.
//!
//! Formats, from each agent's hook docs:
//! - Claude Code `settings.json`, Codex `hooks.json`, Gemini CLI `settings.json`:
//!   `{"hooks": {"<Event>": [{"matcher"?, "hooks": [{"type": "command", "command", "timeout"}]}]}}`
//!   (timeouts: Claude and Codex in seconds, Gemini in milliseconds).
//! - Cursor `hooks.json`: `{"version": 1, "hooks": {"<event>": [{"command", "timeout"}]}}`.
//! - GitHub Copilot: a file of our own in a hooks folder,
//!   `{"version": 1, "hooks": {"<event>": [{"type", "bash", "powershell", "timeoutSec"}]}}`.
//! - Cline: one script file per hook name in a hooks folder.
//! - `OpenCode`: a plugin file (its hooks run in process, so the plugin starts `qulight hook`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::event::Agent;

/// Where to install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The user's own agent config (all projects).
    User,
    /// The project's agent config (shared with everyone who works on the project).
    Project,
}

/// Everything `install` and `uninstall` need. Paths are explicit so tests never touch the
/// real agent configs.
#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) agent: Agent,
    pub(crate) scope: Scope,
    /// The user's home folder.
    pub(crate) home: PathBuf,
    /// The project root, for `Scope::Project`.
    pub(crate) project_dir: PathBuf,
    /// Codex config folder (`$CODEX_HOME`, else `~/.codex`).
    pub(crate) codex_home: Option<PathBuf>,
    /// Copilot config folder (`$COPILOT_HOME`, else `~/.copilot`).
    pub(crate) copilot_home: Option<PathBuf>,
    /// The user config folder for `OpenCode` (`$XDG_CONFIG_HOME`, else `~/.config`).
    pub(crate) config_home: Option<PathBuf>,
    /// The `qulight` program as it should appear in hook commands.
    pub(crate) bin: String,
    /// Remove instead of add.
    pub(crate) uninstall: bool,
    /// When set, no file is read or written whose real place (symlinks followed) is
    /// outside this folder (`--within`, which `qulight mcp` passes).
    pub(crate) within: Option<PathBuf>,
}

/// One file change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub(crate) path: PathBuf,
    /// New content; `None` deletes the file.
    pub(crate) content: Option<String>,
    /// Mark the file executable (Cline scripts on Unix).
    pub(crate) executable: bool,
}

/// The changes for one agent plus notes for the user.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) changes: Vec<Change>,
    pub(crate) notes: Vec<String>,
}

/// Marker in files we write in full, so uninstall only removes our own.
const MARKER: &str = "Qulight Observability hook";

// ---------------------------------------------------------------------------------------
// Commands.

fn needs_quotes(s: &str) -> bool {
    s.is_empty()
        || s.chars()
            .any(|c| c.is_whitespace() || "\"'`$&|;<>()!*?[]{}#~%^".contains(c))
}

/// The program path with forward slashes on Windows, which `bash`, `cmd` and `PowerShell`
/// all accept, and which needs no escaping inside JSON or shell quotes.
fn normalise_bin(bin: &str) -> String {
    if cfg!(windows) {
        bin.replace('\\', "/")
    } else {
        bin.to_owned()
    }
}

/// `s` as one word for a POSIX shell (`sh`, `bash`, `zsh`; `fish` reads it the same way):
/// in single quotes, where nothing expands, with each `'` written as `'\''`.
fn posix_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:,@=".contains(c));
    if plain {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// A command line for `sh` or `bash`.
fn posix_command(bin: &str, args: &str) -> String {
    format!("{} {args}", posix_quote(&normalise_bin(bin)))
}

/// Characters that expand or end the quotes inside double quotes in at least one of `cmd`
/// (`%`, `!`, `"`), `PowerShell` (`$`, `` ` ``, `"`) and `bash` (`$`, `` ` ``, `"`, `!`).
const UNSAFE_IN_DOUBLE_QUOTES: &str = "\"$`%!";

/// A command line for an agent on Windows, where the shell that runs it may be `cmd`,
/// `PowerShell` or Git Bash: double quotes are the only quoting all three read, so a path
/// with a character that would expand inside them is refused.
fn windows_command(bin: &str, args: &str) -> Result<String, String> {
    if let Some(c) = bin
        .chars()
        .find(|c| UNSAFE_IN_DOUBLE_QUOTES.contains(*c) || c.is_control())
    {
        return Err(format!(
            "the program path {bin} contains {c:?}, which a hook shell could expand; \
             move qulight to a folder without $ ` % ! \" in its path, or pass --bin"
        ));
    }
    Ok(if needs_quotes(bin) {
        format!("\"{bin}\" {args}")
    } else {
        format!("{bin} {args}")
    })
}

/// A command line for an agent's JSON config (Claude Code, Codex, Gemini CLI, Cursor). They
/// run it with a POSIX shell on macOS and Linux; on Windows see [`windows_command`].
fn agent_command(bin: &str, args: &str) -> Result<String, String> {
    if cfg!(windows) {
        windows_command(&normalise_bin(bin), args)
    } else {
        Ok(posix_command(bin, args))
    }
}

/// A command line for `PowerShell`: single quotes, where nothing expands, with `'` doubled.
fn powershell_command(bin: &str, args: &str) -> String {
    let bin = normalise_bin(bin).replace('\'', "''");
    format!("& '{bin}' {args}")
}

fn hook_args(agent: Agent, event: Option<&str>) -> String {
    match event {
        Some(e) => format!("hook {} --event {e}", agent.id()),
        None => format!("hook {}", agent.id()),
    }
}

/// True for a hook command that this tool wrote for `agent`: it runs `hook <agent>` from
/// a program named qulight or from `bin`, the program this install writes (`--bin` may
/// name one without "qulight" in its path).
fn is_ours(command: &str, agent: Agent, bin: &str) -> bool {
    let bin = normalise_bin(bin);
    command.contains(&format!("hook {}", agent.id()))
        && (command.contains("qulight") || (!bin.is_empty() && command.contains(&bin)))
}

// ---------------------------------------------------------------------------------------
// Per-agent settings.

/// Events registered per agent. Only events whose hooks may print nothing are used, so a
/// Qulight hook never takes part in an allow or deny decision.
fn events(agent: Agent) -> &'static [&'static str] {
    match agent {
        Agent::ClaudeCode => &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "SubagentStart",
            "SubagentStop",
            "Stop",
            "StopFailure",
            "PreCompact",
            "PostCompact",
            "Notification",
            "SessionEnd",
        ],
        Agent::Codex => &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "SubagentStart",
            "SubagentStop",
            "PreModelRequest",
            "PostModelRequest",
            "Stop",
            "SessionEnd",
        ],
        Agent::Gemini => &[
            "SessionStart",
            "BeforeAgent",
            "AfterAgent",
            "BeforeTool",
            "AfterTool",
            "BeforeModel",
            "AfterModel",
            "PreCompress",
            "Notification",
            "SessionEnd",
        ],
        // preToolUse and subagentStart are permission hooks that must answer; postToolUse
        // carries the duration and subagentStop the run time, so they are not needed.
        Agent::Cursor => &[
            "sessionStart",
            "beforeSubmitPrompt",
            "postToolUse",
            "postToolUseFailure",
            "subagentStop",
            "afterAgentResponse",
            "stop",
            "sessionEnd",
        ],
        Agent::Copilot => &[
            "sessionStart",
            "userPromptSubmitted",
            "preToolUse",
            "postToolUse",
            "postToolUseFailure",
            "subagentStart",
            "subagentStop",
            "agentStop",
            "errorOccurred",
            "sessionEnd",
        ],
        Agent::Cline => &[
            "TaskStart",
            "TaskResume",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PreCompact",
            "TaskComplete",
            "TaskError",
            "TaskCancel",
            "SessionShutdown",
        ],
        Agent::OpenCode => &[],
    }
}

fn config_path(opts: &Options) -> PathBuf {
    let home = &opts.home;
    let project = &opts.project_dir;
    let user = opts.scope == Scope::User;
    match opts.agent {
        Agent::ClaudeCode if user => home.join(".claude").join("settings.json"),
        Agent::ClaudeCode => project.join(".claude").join("settings.json"),
        Agent::Codex if user => opts
            .codex_home
            .clone()
            .unwrap_or_else(|| home.join(".codex"))
            .join("hooks.json"),
        Agent::Codex => project.join(".codex").join("hooks.json"),
        Agent::Gemini if user => home.join(".gemini").join("settings.json"),
        Agent::Gemini => project.join(".gemini").join("settings.json"),
        Agent::Cursor if user => home.join(".cursor").join("hooks.json"),
        Agent::Cursor => project.join(".cursor").join("hooks.json"),
        Agent::Copilot if user => opts
            .copilot_home
            .clone()
            .unwrap_or_else(|| home.join(".copilot"))
            .join("hooks")
            .join("qulight.json"),
        Agent::Copilot => project.join(".github").join("hooks").join("qulight.json"),
        Agent::Cline if user => home.join("Documents").join("Cline").join("Hooks"),
        Agent::Cline => project.join(".clinerules").join("hooks"),
        Agent::OpenCode if user => opts
            .config_home
            .clone()
            .unwrap_or_else(|| home.join(".config"))
            .join("opencode")
            .join("plugins")
            .join("qulight.ts"),
        Agent::OpenCode => project.join(".opencode").join("plugins").join("qulight.ts"),
    }
}

fn notes(agent: Agent) -> Vec<String> {
    let mut notes = vec![match agent {
        Agent::ClaudeCode => "Claude Code loads hooks at start: restart it, or review them with /hooks.",
        Agent::Codex => "Codex reads project hooks only in trusted projects. SessionEnd hooks get at most 3 s, so they use a 3 s timeout.",
        Agent::Gemini => "Gemini CLI loads hooks at start: restart it. BeforeModel and AfterModel add a chat span per model call.",
        Agent::Cursor => "Restart Cursor. afterAgentResponse does not fire in the Cursor CLI; there the turn span has no answer text.",
        Agent::Copilot => "Copilot CLI reads ~/.copilot/hooks; the cloud agent reads only .github/hooks in the repository, so commit the project file and make sure `qulight` is installed there.",
        Agent::Cline => "Cline runs each hook file with the interpreter for its extension (sh on macOS and Linux, PowerShell .ps1 on Windows). The payload transport for Cline hook files is not documented; qulight reads stdin.",
        Agent::OpenCode => "The OpenCode v2 plugin API is only partly documented, so the plugin reads event fields defensively; check `qulight hook status` after a session to see events arrive.",
    }
    .to_owned()];
    notes.push(
        "Set the server with QULIGHT_ENDPOINT and QULIGHT_API_KEY, or in the config file shown by `qulight hook status`."
            .to_owned(),
    );
    notes
}

// ---------------------------------------------------------------------------------------
// JSON configs.

fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Map::new()),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(format!(
                "{} does not hold a JSON object; not changed",
                path.display()
            )),
            Err(e) => Err(format!(
                "{} is not valid JSON ({e}); not changed. Fix it or use --dry-run and add the hooks by hand",
                path.display()
            )),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// The `hooks` object, created when missing.
fn hooks_object(root: &mut Map<String, Value>) -> Result<&mut Map<String, Value>, String> {
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    hooks
        .as_object_mut()
        .ok_or_else(|| "the \"hooks\" key is not a JSON object; not changed".to_owned())
}

/// Removes our handlers from the nested (Claude-style) format. Groups left empty by the
/// removal are dropped, and so are events left with no groups.
fn remove_nested(hooks: &mut Map<String, Value>, agent: Agent, bin: &str) {
    for groups in hooks.values_mut() {
        let Some(list) = groups.as_array_mut() else {
            continue;
        };
        list.retain_mut(|group| {
            let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = handlers.len();
            handlers.retain(|h| {
                !h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|c| is_ours(c, agent, bin))
            });
            !(handlers.is_empty() && before > 0)
        });
    }
    hooks.retain(|_, groups| groups.as_array().is_none_or(|l| !l.is_empty()));
}

/// Removes our entries from Cursor's flat format.
fn remove_flat(hooks: &mut Map<String, Value>, agent: Agent, bin: &str) {
    for entries in hooks.values_mut() {
        if let Some(list) = entries.as_array_mut() {
            list.retain(|h| {
                !h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|c| is_ours(c, agent, bin))
            });
        }
    }
    hooks.retain(|_, entries| entries.as_array().is_none_or(|l| !l.is_empty()));
}

fn nested_handler(agent: Agent, event: &str, command: &str) -> Value {
    match agent {
        Agent::Gemini => json!({
            "name": "qulight",
            "type": "command",
            "command": command,
            "timeout": 10_000,
        }),
        Agent::Codex if event == "SessionEnd" => {
            json!({ "type": "command", "command": command, "timeout": 3 })
        }
        _ => json!({ "type": "command", "command": command, "timeout": 10 }),
    }
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

fn plan_nested(opts: &Options, path: &Path) -> Result<Change, String> {
    let mut root = read_json_object(path)?;
    let hooks = hooks_object(&mut root)?;
    remove_nested(hooks, opts.agent, &opts.bin);
    if !opts.uninstall {
        let command = agent_command(&opts.bin, &hook_args(opts.agent, None))?;
        for event in events(opts.agent) {
            let group = json!({ "hooks": [nested_handler(opts.agent, event, &command)] });
            let list = hooks
                .entry((*event).to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            match list.as_array_mut() {
                Some(list) => list.push(group),
                None => return Err(format!("hooks.{event} is not a JSON array; not changed")),
            }
        }
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
    Ok(Change {
        path: path.to_owned(),
        content: Some(pretty(&Value::Object(root))),
        executable: false,
    })
}

fn plan_cursor(opts: &Options, path: &Path) -> Result<Change, String> {
    let mut root = read_json_object(path)?;
    root.entry("version").or_insert(json!(1));
    let hooks = hooks_object(&mut root)?;
    remove_flat(hooks, opts.agent, &opts.bin);
    if !opts.uninstall {
        let command = agent_command(&opts.bin, &hook_args(opts.agent, None))?;
        for event in events(opts.agent) {
            let list = hooks
                .entry((*event).to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            match list.as_array_mut() {
                Some(list) => list.push(json!({ "command": command, "timeout": 10 })),
                None => return Err(format!("hooks.{event} is not a JSON array; not changed")),
            }
        }
    }
    Ok(Change {
        path: path.to_owned(),
        content: Some(pretty(&Value::Object(root))),
        executable: false,
    })
}

fn plan_copilot(opts: &Options, path: &Path) -> Change {
    if opts.uninstall {
        return Change {
            path: path.to_owned(),
            content: None,
            executable: false,
        };
    }
    let mut hooks = Map::new();
    for event in events(opts.agent) {
        let args = hook_args(opts.agent, Some(event));
        hooks.insert(
            (*event).to_owned(),
            json!([{
                "type": "command",
                "bash": posix_command(&opts.bin, &args),
                "powershell": powershell_command(&opts.bin, &args),
                "timeoutSec": 10,
            }]),
        );
    }
    Change {
        path: path.to_owned(),
        content: Some(pretty(&json!({ "version": 1, "hooks": hooks }))),
        executable: false,
    }
}

// ---------------------------------------------------------------------------------------
// Cline scripts.

fn cline_script(bin: &str, hook: &str) -> (String, String, bool) {
    let args = hook_args(Agent::Cline, Some(hook));
    if cfg!(windows) {
        let content = format!(
            "# {MARKER} (written by `qulight hook install cline`; remove with `qulight hook uninstall cline`)\r\n\
             $OutputEncoding = [System.Text.UTF8Encoding]::new($false)\r\n\
             [Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)\r\n\
             $payload = [Console]::In.ReadToEnd()\r\n\
             $payload | {}\r\n\
             exit 0\r\n",
            powershell_command(bin, &args)
        );
        (format!("{hook}.ps1"), content, false)
    } else {
        let content = format!(
            "#!/bin/sh\n# {MARKER} (written by `qulight hook install cline`; remove with `qulight hook uninstall cline`)\nexec {}\n",
            posix_command(bin, &args)
        );
        (hook.to_owned(), content, true)
    }
}

fn plan_cline(opts: &Options, dir: &Path) -> Result<Vec<Change>, String> {
    let mut changes = Vec::new();
    for hook in events(Agent::Cline) {
        let (name, content, executable) = cline_script(&opts.bin, hook);
        let path = dir.join(name);
        let existing = fs::read_to_string(&path).ok();
        let ours = existing.as_deref().is_some_and(|t| t.contains(MARKER));
        if existing.is_some() && !ours {
            if opts.uninstall {
                continue;
            }
            return Err(format!(
                "{} exists and was not written by qulight; not changed. Move it or call `qulight hook cline --event {hook}` from it",
                path.display()
            ));
        }
        if opts.uninstall {
            if ours {
                changes.push(Change {
                    path,
                    content: None,
                    executable: false,
                });
            }
        } else {
            changes.push(Change {
                path,
                content: Some(content),
                executable,
            });
        }
    }
    Ok(changes)
}

// ---------------------------------------------------------------------------------------
// OpenCode plugin.

const OPENCODE_PLUGIN: &str = include_str!("opencode-plugin.ts");

fn plan_opencode(opts: &Options, path: &Path) -> Result<Change, String> {
    if opts.uninstall {
        let foreign = path.exists() && !fs::read_to_string(path).is_ok_and(|t| t.contains(MARKER));
        if foreign {
            return Err(format!(
                "{} was not written by qulight; not removed",
                path.display()
            ));
        }
        return Ok(Change {
            path: path.to_owned(),
            content: None,
            executable: false,
        });
    }
    let bin = serde_json::to_string(&normalise_bin(&opts.bin)).unwrap_or_default();
    Ok(Change {
        path: path.to_owned(),
        content: Some(OPENCODE_PLUGIN.replace("\"__QULIGHT_BIN__\"", &bin)),
        executable: false,
    })
}

// ---------------------------------------------------------------------------------------
// Planning and applying.

/// Works out the file changes for one agent. Reads existing files; writes nothing.
pub(crate) fn plan(opts: &Options) -> Result<Plan, String> {
    let path = config_path(opts);
    let within = |p: &Path| match &opts.within {
        Some(root) => crate::private::check_within(root, p),
        None => Ok(()),
    };
    // Before anything is read: a settings file or folder that is a symlink out of the
    // folder is neither shown nor changed.
    within(&path)?;
    let changes = match opts.agent {
        Agent::ClaudeCode | Agent::Codex | Agent::Gemini => vec![plan_nested(opts, &path)?],
        Agent::Cursor => vec![plan_cursor(opts, &path)?],
        Agent::Copilot => vec![plan_copilot(opts, &path)],
        Agent::Cline => plan_cline(opts, &path)?,
        Agent::OpenCode => vec![plan_opencode(opts, &path)?],
    };
    for c in &changes {
        within(&c.path)?;
        within(&backup_path(&c.path))?;
    }
    // Drop no-op changes (same content, or deleting a file that is not there).
    let changes = changes
        .into_iter()
        .filter(|c| match &c.content {
            // Uninstalling never creates a settings file that was not there.
            Some(_) if opts.uninstall && !c.path.exists() => false,
            Some(new) => fs::read_to_string(&c.path).ok().as_deref() != Some(new.as_str()),
            None => c.path.exists(),
        })
        .collect();
    Ok(Plan {
        changes,
        notes: if opts.uninstall {
            Vec::new()
        } else {
            notes(opts.agent)
        },
    })
}

/// Where the copy of `path` goes before it changes.
fn backup_path(path: &Path) -> PathBuf {
    let mut backup = path.to_path_buf().into_os_string();
    backup.push(".qulight.bak");
    PathBuf::from(backup)
}

/// Writes the plan. An existing file is copied to `<file>.qulight.bak` before it changes.
/// Returns one line per file for the user.
pub(crate) fn apply(plan: &Plan) -> io::Result<Vec<String>> {
    let mut lines = Vec::new();
    for change in &plan.changes {
        let existed = change.path.exists();
        let backup = backup_path(&change.path);
        if existed {
            fs::copy(&change.path, &backup)?;
        }
        match &change.content {
            None => {
                fs::remove_file(&change.path)?;
                lines.push(format!(
                    "removed {} (backup {})",
                    change.path.display(),
                    backup.display()
                ));
            }
            Some(content) => {
                if let Some(parent) = change.path.parent() {
                    fs::create_dir_all(parent)?;
                }
                // Write through a symlink (dotfile managers link these files) instead of
                // replacing the link with a plain file.
                let target = fs::canonicalize(&change.path).unwrap_or_else(|_| change.path.clone());
                let mut tmp = target.clone().into_os_string();
                tmp.push(".qulight.tmp");
                let tmp = PathBuf::from(tmp);
                fs::write(&tmp, content)?;
                // Keep the file's permissions: agent settings can hold API keys in an env
                // block and are often 0600.
                if let Ok(meta) = fs::metadata(&target) {
                    fs::set_permissions(&tmp, meta.permissions())?;
                }
                set_executable(&tmp, change.executable)?;
                fs::rename(&tmp, &target)?;
                lines.push(if existed {
                    format!(
                        "updated {} (backup {})",
                        change.path.display(),
                        backup.display()
                    )
                } else {
                    format!("created {}", change.path.display())
                });
            }
        }
    }
    Ok(lines)
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if executable {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "same signature as the Unix version"
)]
fn set_executable(_path: &Path, _executable: bool) -> io::Result<()> {
    Ok(())
}

/// The plan as text, for `--dry-run`.
pub(crate) fn render(plan: &Plan) -> String {
    let mut out = String::new();
    if plan.changes.is_empty() {
        out.push_str("Nothing to change: the hooks are already as they should be.\n");
    }
    for change in &plan.changes {
        let path = change.path.display();
        match &change.content {
            None => {
                out.push_str("--- would remove ");
                out.push_str(&path.to_string());
                out.push('\n');
            }
            Some(content) => {
                let verb = if change.path.exists() {
                    "update"
                } else {
                    "create"
                };
                out.push_str("--- would ");
                out.push_str(verb);
                out.push(' ');
                out.push_str(&path.to_string());
                out.push('\n');
                out.push_str(content);
                if !content.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn apply_keeps_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("qulight-install-perm-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real-settings.json");
        let link = dir.join("settings.json");
        fs::write(&real, "{}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let plan = Plan {
            changes: vec![Change {
                path: link.clone(),
                content: Some("{\"hooks\":{}}".to_owned()),
                executable: false,
            }],
            notes: Vec::new(),
        };
        apply(&plan).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "{\"hooks\":{}}");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quoting() {
        assert_eq!(posix_command("qulight", "hook codex"), "qulight hook codex");
        assert_eq!(
            posix_command("/opt/my tools/qulight", "hook codex"),
            "'/opt/my tools/qulight' hook codex"
        );
        // Nothing expands inside single quotes; a quote in the path is closed, escaped and
        // reopened.
        assert_eq!(
            posix_command("/opt/$(id)`x`\"%HOME%/it's/qulight", "hook codex"),
            "'/opt/$(id)`x`\"%HOME%/it'\\''s/qulight' hook codex"
        );
        assert_eq!(
            powershell_command("/o'k/$env:X/qulight", "hook copilot --event x"),
            "& '/o''k/$env:X/qulight' hook copilot --event x"
        );
        assert_eq!(
            windows_command("C:/Program Files/qulight/qulight.exe", "hook codex").unwrap(),
            "\"C:/Program Files/qulight/qulight.exe\" hook codex"
        );
        assert_eq!(
            windows_command("C:/tools/qulight.exe", "hook codex").unwrap(),
            "C:/tools/qulight.exe hook codex"
        );
        for bad in [
            "C:/a$b/p.exe",
            "C:/%TEMP%/p.exe",
            "C:/a`b/p.exe",
            "C:/a\"b/p.exe",
            "C:/a!b/p.exe",
        ] {
            let e = windows_command(bad, "hook codex").unwrap_err();
            assert!(e.contains("--bin"), "{e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn posix_quoting_survives_a_real_shell() {
        let dir = std::env::temp_dir().join(format!("qulight-quote-{}", std::process::id()));
        let odd = dir.join("a $(touch pwned) `x` \"%y%' b");
        fs::create_dir_all(&odd).unwrap();
        let script = odd.join("qulight");
        fs::write(&script, "#!/bin/sh\necho \"$@\"\n").unwrap();
        set_executable(&script, true).unwrap();
        let command = posix_command(&script.display().to_string(), "hook codex");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "hook codex\n",
            "{command}"
        );
        assert!(!dir.join("pwned").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recognises_own_commands() {
        assert!(is_ours(
            "/usr/bin/qulight hook claude-code",
            Agent::ClaudeCode,
            "qulight"
        ));
        assert!(!is_ours(
            "/usr/bin/qulight hook codex",
            Agent::ClaudeCode,
            "qulight"
        ));
        assert!(!is_ours(
            "python3 ~/.codex/hooks/x.py",
            Agent::Codex,
            "qulight"
        ));
    }

    #[test]
    fn nested_merge_keeps_other_hooks() {
        let mut hooks = serde_json::from_value::<Map<String, Value>>(json!({
            "PostToolUse": [
                {"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "python3 lint.py"},
                    {"type": "command", "command": "qulight hook claude-code"}
                ]},
                {"hooks": [{"type": "command", "command": "qulight hook claude-code"}]}
            ],
            "Stop": [{"hooks": [{"type": "command", "command": "qulight hook claude-code"}]}]
        }))
        .unwrap();
        remove_nested(&mut hooks, Agent::ClaudeCode, "qulight");
        assert_eq!(
            Value::Object(hooks),
            json!({"PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "python3 lint.py"}]}]})
        );
    }
}

#[cfg(test)]
mod reinstall_tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]

    use super::*;

    fn opts(home: &Path, bin: &str, uninstall: bool) -> Options {
        Options {
            agent: Agent::ClaudeCode,
            scope: Scope::User,
            home: home.to_path_buf(),
            project_dir: home.to_path_buf(),
            codex_home: None,
            copilot_home: None,
            config_home: None,
            bin: bin.to_owned(),
            uninstall,
            within: None,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qulight-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn uninstall_does_not_create_a_settings_file() {
        let home = scratch("uninstall-empty");
        let changes = plan(&opts(&home, "qulight", true)).unwrap().changes;
        fs::remove_dir_all(&home).unwrap();
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn reinstall_with_a_bin_not_named_qulight_does_not_duplicate() {
        let home = scratch("reinstall-bin");
        let bin = "/opt/tools/pl";
        apply(&plan(&opts(&home, bin, false)).unwrap()).unwrap();
        apply(&plan(&opts(&home, bin, false)).unwrap()).unwrap();
        let path = home.join(".claude").join("settings.json");
        let twice: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        apply(&plan(&opts(&home, bin, true)).unwrap()).unwrap();
        let removed = fs::read_to_string(&path).unwrap();
        fs::remove_dir_all(&home).unwrap();
        assert_eq!(twice["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(!removed.contains("hook claude-code"), "{removed}");
    }
}
