//! `qulight service install|uninstall|status|run`: start `qulight serve` at login on this
//! computer, for this user, with no administrator rights.
//!
//! Windows gets a Task Scheduler task with a logon trigger, macOS a `LaunchAgent`, Linux a
//! systemd user unit. Each runs `qulight service run`, which moves into the per-user data
//! folder and serves from there, so `data_dir` defaults to `data` below that folder and
//! every other setting comes from `qulight.toml` as usual. The files are written as text;
//! no crate is needed for them.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qulight_ingest::Config;

use instance::{Instance, reach};

mod instance;
pub(crate) mod updates;

/// Exit code for a command line that cannot be understood.
const EXIT_USAGE: u8 = 2;
/// Name of the Task Scheduler task (Windows).
const TASK: &str = "Qulight";
/// Label of the `LaunchAgent` (macOS).
const LABEL: &str = "qulight";
/// Name of the systemd user unit (Linux).
const UNIT: &str = "qulight.service";

pub(crate) fn help() -> String {
    "Start the server at login on this computer, for this user. No administrator rights.

Usage:
  qulight service install [--dry-run]    Start `qulight serve` at login, and start it now
  qulight service uninstall [--dry-run]  Stop it and remove what install added
  qulight service status                 Show whether it is installed and answering
  qulight service run [SERVE OPTIONS]    What the login entry runs (not for direct use)

Windows: a Task Scheduler task named Qulight that runs at your logon.
macOS:   a LaunchAgent, ~/Library/LaunchAgents/qulight.plist.
Linux:   a systemd user unit, ~/.config/systemd/user/qulight.service.

The server listens on 127.0.0.1 only (ports 4318 and 4317) unless qulight.toml says
otherwise, and keeps its data in a per-user folder:
  Windows  %LOCALAPPDATA%\\qulight\\data, log in %LOCALAPPDATA%\\qulight\\logs\\qulight.log
  macOS    ~/Library/Application Support/qulight/data, log in ~/Library/Logs/qulight/
  Linux    ~/.local/share/qulight/data, log in `journalctl --user -u qulight`

Settings come from qulight.toml in your user config folder, as for `qulight serve`.
Run install again after you move the binary or change the settings.

Install stops before it changes anything when another server already uses the address, for
example a `qulight serve` you left running, and says how to keep that server's data. When
the settings say to listen on all addresses (0.0.0.0 or [::]), it looks on the loopback
address only and does not see a server that listens just on a network address.

--dry-run prints the file and the commands and changes nothing. Uninstall keeps your data
and settings and prints where they are.

Exit status of status: 0 when installed and answering, 1 when not (also when another
server answers instead).
"
    .to_owned()
}

/// The operating systems with a per-user service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    Windows,
    Mac,
    Linux,
}

impl Os {
    /// The system this binary was built for, if it has a supported service manager.
    fn host() -> Option<Self> {
        if cfg!(windows) {
            Some(Self::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Self::Mac)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }

    fn sep(self) -> char {
        if self == Self::Windows { '\\' } else { '/' }
    }
}

/// One command to run. A step that `may_fail` is a cleanup whose failure changes nothing
/// (stopping something that is not running).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) argv: Vec<String>,
    pub(crate) may_fail: bool,
}

impl Step {
    fn new(argv: &[&str]) -> Self {
        Self {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            may_fail: false,
        }
    }

    fn optional(argv: &[&str]) -> Self {
        Self {
            may_fail: true,
            ..Self::new(argv)
        }
    }

    fn display(&self) -> String {
        self.argv
            .iter()
            .map(|a| {
                if a.contains(' ') {
                    format!("\"{a}\"")
                } else {
                    a.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Where things go for one user on one system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) os: Os,
    /// The service's working folder: data goes to `data` below it unless qulight.toml says
    /// otherwise.
    pub(crate) home: PathBuf,
    /// The file install writes: the task XML (kept as a record of what was registered), the
    /// `LaunchAgent` plist or the systemd unit.
    pub(crate) definition: PathBuf,
    /// The log file; `None` on Linux, where journald keeps the log.
    pub(crate) log: Option<PathBuf>,
    /// Windows: `DOMAIN\user` for the task. macOS: the numeric user id for launchctl.
    /// Linux: unused.
    pub(crate) user: String,
}

fn join(os: Os, base: &str, parts: &[&str]) -> PathBuf {
    let mut s = base.trim_end_matches(['/', '\\']).to_owned();
    for p in parts {
        s.push(os.sep());
        s.push_str(p);
    }
    PathBuf::from(s)
}

fn is_absolute(os: Os, p: &str) -> bool {
    match os {
        Os::Windows => {
            let b = p.as_bytes();
            (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'\\' | b'/'))
                || p.starts_with("\\\\")
        }
        Os::Mac | Os::Linux => p.starts_with('/'),
    }
}

impl Layout {
    /// The layout for `os`, from the environment (`env` looks up a variable) and the user
    /// id (`user`, see [`Layout::user`]).
    pub(crate) fn new(
        os: Os,
        env: &dyn Fn(&str) -> Option<String>,
        user: String,
    ) -> Result<Self, String> {
        let var = |name: &str| env(name).filter(|v| is_absolute(os, v));
        let home_dir =
            || var("HOME").ok_or_else(|| "HOME is not set to an absolute folder".to_owned());
        Ok(match os {
            Os::Windows => {
                let local = var("LOCALAPPDATA")
                    .or_else(|| {
                        var("USERPROFILE").map(|h| {
                            join(os, &h, &["AppData", "Local"])
                                .to_string_lossy()
                                .into_owned()
                        })
                    })
                    .ok_or("LOCALAPPDATA is not set to an absolute folder")?;
                Self {
                    os,
                    home: join(os, &local, &["qulight"]),
                    definition: join(os, &local, &["qulight", "qulight-task.xml"]),
                    log: Some(join(os, &local, &["qulight", "logs", "qulight.log"])),
                    user,
                }
            }
            Os::Mac => {
                let h = home_dir()?;
                Self {
                    os,
                    home: join(os, &h, &["Library", "Application Support", "qulight"]),
                    definition: join(os, &h, &["Library", "LaunchAgents", "qulight.plist"]),
                    log: Some(join(os, &h, &["Library", "Logs", "qulight", "qulight.log"])),
                    user,
                }
            }
            Os::Linux => {
                let data = match var("XDG_DATA_HOME") {
                    Some(d) => d,
                    None => join(os, &home_dir()?, &[".local", "share"])
                        .to_string_lossy()
                        .into_owned(),
                };
                let config = match var("XDG_CONFIG_HOME") {
                    Some(d) => d,
                    None => join(os, &home_dir()?, &[".config"])
                        .to_string_lossy()
                        .into_owned(),
                };
                Self {
                    os,
                    home: join(os, &data, &["qulight"]),
                    definition: join(os, &config, &["systemd", "user", UNIT]),
                    log: None,
                    user,
                }
            }
        })
    }

    /// Where the log is, for people.
    pub(crate) fn log_hint(&self) -> String {
        match &self.log {
            Some(p) => p.display().to_string(),
            None => format!("journalctl --user -u {LABEL}"),
        }
    }

    /// What the service manager knows it as.
    fn entry_name(&self) -> String {
        match self.os {
            Os::Windows => format!("Task Scheduler task \"{TASK}\""),
            Os::Mac => format!("LaunchAgent {LABEL}"),
            Os::Linux => format!("systemd user unit {UNIT}"),
        }
    }

    /// The text of [`Layout::definition`] for a service that runs `exe`.
    pub(crate) fn definition_text(&self, exe: &Path) -> Result<String, String> {
        let exe = text(exe)?;
        let home = text(&self.home)?;
        Ok(match self.os {
            Os::Windows => task_xml(exe, home, &self.user),
            Os::Mac => {
                let log = text(self.log.as_deref().unwrap_or(Path::new("")))?;
                launchd_plist(exe, log)
            }
            Os::Linux => systemd_unit(exe, home.strip_suffix("/qulight").unwrap_or(home)),
        })
    }

    /// Commands that register and start the service, after the definition is written.
    pub(crate) fn install_steps(&self) -> Vec<Step> {
        let def = self.definition.to_string_lossy();
        match self.os {
            Os::Windows => vec![
                Step::optional(&["schtasks", "/End", "/TN", TASK]),
                Step::new(&["schtasks", "/Create", "/TN", TASK, "/XML", &def, "/F"]),
                Step::new(&["schtasks", "/Run", "/TN", TASK]),
            ],
            Os::Mac => {
                let domain = format!("gui/{}", self.user);
                let target = format!("{domain}/{LABEL}");
                vec![
                    Step::optional(&["launchctl", "bootout", &target]),
                    Step::optional(&["launchctl", "enable", &target]),
                    Step::new(&["launchctl", "bootstrap", &domain, &def]),
                ]
            }
            Os::Linux => vec![
                Step::new(&["systemctl", "--user", "daemon-reload"]),
                Step::new(&["systemctl", "--user", "enable", UNIT]),
                Step::new(&["systemctl", "--user", "restart", UNIT]),
            ],
        }
    }

    /// Commands that stop and unregister the service, before the definition is removed.
    pub(crate) fn uninstall_steps(&self) -> Vec<Step> {
        match self.os {
            Os::Windows => vec![
                Step::optional(&["schtasks", "/End", "/TN", TASK]),
                Step::new(&["schtasks", "/Delete", "/TN", TASK, "/F"]),
            ],
            Os::Mac => vec![Step::optional(&[
                "launchctl",
                "bootout",
                &format!("gui/{}/{LABEL}", self.user),
            ])],
            Os::Linux => vec![Step::optional(&[
                "systemctl",
                "--user",
                "disable",
                "--now",
                UNIT,
            ])],
        }
    }

    /// Commands run after the definition is removed.
    fn after_uninstall_steps(&self) -> Vec<Step> {
        match self.os {
            Os::Linux => vec![Step::optional(&["systemctl", "--user", "daemon-reload"])],
            Os::Windows | Os::Mac => Vec::new(),
        }
    }

    /// The command that starts the installed service now.
    pub(crate) fn start_command(&self) -> String {
        match self.os {
            Os::Windows => format!("schtasks /Run /TN {TASK}"),
            Os::Mac => format!("launchctl kickstart gui/{}/{LABEL}", self.user),
            Os::Linux => format!("systemctl --user start {UNIT}"),
        }
    }

    /// The command whose success means the service is registered.
    fn query_step(&self) -> Option<Step> {
        match self.os {
            Os::Windows => Some(Step::new(&["schtasks", "/Query", "/TN", TASK])),
            Os::Mac => Some(Step::new(&[
                "launchctl",
                "print",
                &format!("gui/{}/{LABEL}", self.user),
            ])),
            Os::Linux => None,
        }
    }
}

/// A path as text for a service file. Control characters are refused: no service file
/// format can hold them safely.
fn text(p: &Path) -> Result<&str, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("the path {} is not valid UTF-8", p.display()))?;
    if s.chars().any(char::is_control) {
        return Err(format!("the path {s:?} has control characters"));
    }
    Ok(s)
}

fn xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// The Task Scheduler task: runs `exe service run` at this user's logon, as this user with
/// normal rights, on battery too, with no time limit, restarted when it fails.
pub(crate) fn task_xml(exe: &str, home: &str, user: &str) -> String {
    let (exe, home, user) = (xml(exe), xml(home), xml(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Qulight Observability for this user, started at logon. Added by `qulight service install`; remove it with `qulight service uninstall`.</Description>
    <URI>\{TASK}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe}"</Command>
      <Arguments>service run</Arguments>
      <WorkingDirectory>{home}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// The `LaunchAgent`: runs `exe service run` at login, restarted when it stops with an error,
/// output appended to `log`.
pub(crate) fn launchd_plist(exe: &str, log: &str) -> String {
    let (exe, log) = (xml(exe), xml(log));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Qulight Observability for this user, started at login. Added by `qulight service install`;
     remove it with `qulight service uninstall`. -->
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>service</string>
    <string>run</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ExitTimeOut</key>
  <integer>30</integer>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// A path quoted for `ExecStart=`: in double quotes with `\` and `"` escaped, and `%` and
/// `$` doubled so systemd does not expand them.
fn systemd_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The systemd user unit: runs `exe service run` when the user's service manager starts (at
/// login), restarted when it fails; the log goes to journald. `data_home` is the
/// `XDG_DATA_HOME` install saw: one set only in the shell would otherwise give the service
/// another folder than the one install and status look in.
pub(crate) fn systemd_unit(exe: &str, data_home: &str) -> String {
    // `$` is not special in Environment=.
    let data_home = systemd_quote(&format!("XDG_DATA_HOME={data_home}")).replace("$$", "$");
    format!(
        "# Qulight Observability for this user, started at login. Added by
# `qulight service install`; remove it with `qulight service uninstall`.
# Log: journalctl --user -u {LABEL}

[Unit]
Description=Qulight Observability (LLM and AI agent tracing)

[Service]
Type=simple
Environment={data_home}
ExecStart={} service run
Restart=on-failure
RestartSec=2
TimeoutStopSec=30
NoNewPrivileges=yes
UMask=0077

[Install]
WantedBy=default.target
",
        systemd_quote(exe)
    )
}

/// `qulight service <args>`.
pub(crate) fn run(args: &[String], out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    let first = args.first().map_or("", String::as_str);
    if matches!(first, "" | "-h" | "--help" | "help") {
        let _ = out.write_all(help().as_bytes());
        return ExitCode::SUCCESS;
    }
    if first == "run" {
        return serve(&args[1..], out, err);
    }
    if !matches!(first, "install" | "uninstall" | "status") {
        return usage(err, &format!("unknown command '{first}'"));
    }
    let mut dry_run = false;
    for a in &args[1..] {
        match a.as_str() {
            "--dry-run" if first != "status" => dry_run = true,
            "-h" | "--help" => {
                let _ = out.write_all(help().as_bytes());
                return ExitCode::SUCCESS;
            }
            other => return usage(err, &format!("unexpected argument '{other}'")),
        }
    }
    let layout = match host_layout() {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = match first {
        "install" => install(&layout, &mut ThisComputer, dry_run, out),
        "uninstall" => uninstall(&layout, &mut ThisComputer, dry_run, out),
        _ => Ok(status(&layout, &mut ThisComputer, out)),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage(err: &mut impl Write, message: &str) -> ExitCode {
    let _ = writeln!(
        err,
        "error: {message}\n\nRun 'qulight service --help' for usage."
    );
    ExitCode::from(EXIT_USAGE)
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn host_layout() -> Result<Layout, String> {
    let os = Os::host().ok_or("start at login is supported on Windows, macOS and Linux only")?;
    let user = match os {
        Os::Windows => {
            let name = env_var("USERNAME").ok_or("USERNAME is not set")?;
            match env_var("USERDOMAIN") {
                Some(d) => format!("{d}\\{name}"),
                None => name,
            }
        }
        Os::Mac => {
            let o = Command::new("id")
                .arg("-u")
                .output()
                .map_err(|e| format!("cannot run id -u: {e}"))?;
            let uid = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            if !o.status.success() || uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
                return Err("cannot find the user id (id -u)".to_owned());
            }
            uid
        }
        Os::Linux => String::new(),
    };
    Layout::new(os, &env_var, user)
}

/// Runs one step; its output is kept, and shown only when a needed step fails.
fn exec(step: &Step) -> Result<(), String> {
    let (program, args) = step.argv.split_first().ok_or("empty command")?;
    let output = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if output.status.success() || step.may_fail {
        return Ok(());
    }
    let mut msg = format!("`{}` failed ({})", step.display(), output.status);
    for part in [&output.stderr, &output.stdout] {
        let t = String::from_utf8_lossy(part);
        let t = t.trim();
        if !t.is_empty() {
            let _ = write!(msg, ":\n{t}");
            break;
        }
    }
    Err(msg)
}

/// Who listens on an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listener {
    Nobody,
    /// Some Qulight server; whether it is the login service is for [`instance`] to say.
    Qulight,
    Other,
}

/// What install, uninstall and status need from the computer. Tests put their own in
/// place, so that they never touch the real login entries or the usual ports.
trait Host {
    fn exec(&mut self, step: &Step) -> Result<(), String>;
    /// The settings the service will read.
    fn config(&mut self) -> Result<Config, String>;
    fn listener(&mut self, addr: SocketAddr) -> Listener;
    fn is_healthy(&mut self, url: &str) -> bool;
    /// Waits a moment before the next look at a service that is starting.
    fn pause(&mut self);
}

struct ThisComputer;

impl Host for ThisComputer {
    fn exec(&mut self, step: &Step) -> Result<(), String> {
        exec(step)
    }

    fn config(&mut self) -> Result<Config, String> {
        // The service does not see variables set only in this shell, but it reads the same
        // qulight.toml; flags are not used.
        Config::load(&[], env_var)
    }

    fn listener(&mut self, addr: SocketAddr) -> Listener {
        listener(addr)
    }

    fn is_healthy(&mut self, url: &str) -> bool {
        is_healthy(url)
    }

    fn pause(&mut self) {
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn listener(addr: SocketAddr) -> Listener {
    // The address is on this computer, so a server there accepts at once.
    if TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_err() {
        Listener::Nobody
    } else if qulight_ingest::health::is_qulight(&addr.to_string()) {
        Listener::Qulight
    } else {
        Listener::Other
    }
}

/// The addresses `qulight service run` would listen on (as addresses to connect to) and
/// where its data goes, from the same settings it reads.
struct Served {
    http: Option<SocketAddr>,
    grpc: Option<SocketAddr>,
    url: Option<String>,
    data: PathBuf,
    loopback: bool,
}

impl Served {
    /// Whether `service` listens on every address the settings name.
    fn is_by(&self, service: &Instance) -> bool {
        [self.http, self.grpc]
            .into_iter()
            .flatten()
            .all(|a| service.holds(a))
    }
}

/// A settings error is returned as text, to show.
fn served(layout: &Layout, host: &mut impl Host) -> Result<Served, String> {
    let config = host.config()?;
    let data = if config.data_dir.is_absolute() {
        config.data_dir.clone()
    } else {
        layout.home.join(&config.data_dir)
    };
    let listeners = [config.http_listen, config.grpc_listen];
    let loopback = listeners.iter().flatten().all(|a| a.ip().is_loopback());
    let [http, grpc] = listeners.map(|a| a.map(reach));
    let scheme = if config.tls_cert.is_some() {
        "https"
    } else {
        "http"
    };
    Ok(Served {
        http,
        grpc,
        url: http.map(|a| format!("{scheme}://{a}")),
        data,
        loopback,
    })
}

fn is_healthy(url: &str) -> bool {
    let args = ["--url".to_owned(), url.to_owned()];
    qulight_ingest::health::health(&args, |_| None, &mut io::sink(), &mut io::sink())
        == ExitCode::SUCCESS
}

fn settings_file() -> String {
    match qulight_ingest::config::default_config_path(env_var) {
        Some(p) if p.exists() => p.display().to_string(),
        Some(p) => format!("{} (not created; defaults are used)", p.display()),
        None => "defaults (no user config folder)".to_owned(),
    }
}

/// Why the service cannot have its addresses and what to do about it, when a server other
/// than `service` (the login service, if it runs) listens on one of them.
fn taken(
    layout: &Layout,
    served: &Served,
    service: Option<&Instance>,
    installed: bool,
    host: &mut impl Host,
) -> Option<String> {
    let (addr, who, setting) = [(served.http, "http_listen"), (served.grpc, "grpc_listen")]
        .into_iter()
        .filter_map(|(a, setting)| Some((a?, setting)))
        .filter(|(a, _)| !service.is_some_and(|s| s.holds(*a)))
        .find_map(|(a, setting)| match host.listener(a) {
            Listener::Nobody => None,
            who => Some((a, who, setting)),
        })?;
    let settings = qulight_ingest::config::default_config_path(env_var).map_or_else(
        || "qulight.toml in your user config folder".to_owned(),
        |p| {
            let new = if p.exists() { "" } else { " (a new file)" };
            format!("{}{new}", p.display())
        },
    );
    let mut msg = if who == Listener::Qulight {
        let example = if layout.os == Os::Windows {
            r"C:\full\path\to\data"
        } else {
            "/full/path/to/data"
        };
        let mut msg = format!(
            "another Qulight server already answers at {addr}. Nothing was changed.

The login service needs that address, and it keeps its data in its own folder:
  {data}

1. Stop the other server: press Ctrl+C where `qulight serve` runs, or stop its container.
2. To keep the traces it has, find its data folder: `data` in the folder you started
   `qulight serve` from, or the one you gave it as data_dir. Then
   - leave it where it is and put its full path in {settings}:
       data_dir = '{example}'",
            data = served.data.display(),
        );
        // Moving onto a folder that is there would mix two sets of data.
        if !served.data.exists() {
            let _ = write!(
                msg,
                "\n   - or move it, so that it becomes {}",
                served.data.display()
            );
        }
        msg.push_str("\n3. Run `qulight service install` again.");
        msg
    } else {
        format!(
            "another program already answers at {addr}. Nothing was changed.

The login service needs that address. Stop that program, or give the service another
address in {settings}, for example:
  {setting} = \"127.0.0.1:{port}\"
Then run `qulight service install` again.",
            port = if setting == "http_listen" {
                14318
            } else {
                14317
            },
        )
    };
    if installed {
        let _ = write!(msg, "\n\n{OLDER_SERVICE}");
    }
    Some(msg)
}

/// A service started by a version that did not announce itself cannot be told from
/// another server.
const OLDER_SERVICE: &str =
    "If it is the login service itself, started by an older version of qulight, run
`qulight service uninstall` (it keeps your data) and then `qulight service install`.";

/// Waits up to 10 s for a service other than `before` to listen and be healthy.
fn comes_up(
    layout: &Layout,
    served: &Served,
    before: Option<&Instance>,
    host: &mut impl Host,
) -> bool {
    (0..40).any(|i| {
        if i > 0 {
            host.pause();
        }
        instance::running(&layout.home)
            .is_some_and(|now| served.is_by(&now) && !before.is_some_and(|b| b.is_same_start(&now)))
            && served.url.as_deref().is_none_or(|url| host.is_healthy(url))
    })
}

fn install(
    layout: &Layout,
    host: &mut impl Host,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<ExitCode, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let definition = layout.definition_text(&exe)?;
    let steps = layout.install_steps();
    if dry_run {
        let _ = writeln!(
            out,
            "Would write {}:\n\n{definition}\nThen run:",
            layout.definition.display()
        );
        for s in &steps {
            let _ = writeln!(out, "  {}", s.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let served = served(layout, host);
    let installed = is_installed(layout, host);
    // Only an installed service is stopped by the steps below and frees its address.
    let before = instance::running(&layout.home).filter(|_| installed);
    if let Ok(served) = &served
        && let Some(why) = taken(layout, served, before.as_ref(), installed, host)
    {
        return Err(why);
    }
    for dir in [
        Some(layout.home.as_path()),
        layout.log.as_deref().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    .chain(layout.definition.parent())
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    write_definition(layout, &definition)?;
    for step in &steps {
        if let Err(e) = host.exec(step) {
            // Leave nothing half done.
            for s in layout.uninstall_steps() {
                let _ = host.exec(&Step {
                    may_fail: true,
                    ..s
                });
            }
            let _ = std::fs::remove_file(&layout.definition);
            let hint = if layout.os == Os::Linux {
                "\nThis needs a systemd user session (`systemctl --user` must work)."
            } else {
                ""
            };
            return Err(format!("{e}{hint}\nNothing was installed."));
        }
    }
    let _ = writeln!(
        out,
        "Installed: {} starts `qulight serve` at login.",
        layout.entry_name()
    );
    let served = match served {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(
                out,
                "warning: the settings have an error, so the server will not start: {e}\nFix {} and run `qulight service install` again.",
                settings_file()
            );
            return Ok(ExitCode::FAILURE);
        }
    };
    let up = comes_up(layout, &served, before.as_ref(), host);
    let _ = match (&served.url, up) {
        (Some(url), true) => writeln!(out, "Running:   answers at {url}"),
        (None, true) => writeln!(out, "Running:   yes (the HTTP listener is off)"),
        (_, false) => writeln!(
            out,
            "warning: started, but the service does not answer after 10 s. See the log below."
        ),
    };
    print_places(layout, &served, &exe, out);
    if !served.loopback {
        let _ = writeln!(
            out,
            "note: qulight.toml makes it listen beyond this computer; keys are required then."
        );
    }
    let _ = writeln!(out, "\nUndo: qulight service uninstall");
    Ok(if up {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn write_definition(layout: &Layout, text: &str) -> Result<(), String> {
    let bytes = if layout.os == Os::Windows {
        // schtasks reads the XML reliably as UTF-16 with a byte order mark.
        std::iter::once(0xFEFF_u16)
            .chain(text.replace('\n', "\r\n").encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        text.as_bytes().to_vec()
    };
    std::fs::write(&layout.definition, bytes)
        .map_err(|e| format!("cannot write {}: {e}", layout.definition.display()))
}

fn print_places(layout: &Layout, served: &Served, exe: &Path, out: &mut impl Write) {
    if let Some(url) = &served.url {
        let _ = writeln!(out, "Web UI:    {url}/");
    }
    let _ = writeln!(out, "Program:   {}", exe.display());
    let _ = writeln!(out, "Data:      {}", served.data.display());
    let _ = writeln!(out, "Log:       {}", layout.log_hint());
    let _ = writeln!(out, "Settings:  {}", settings_file());
    let _ = writeln!(out, "Entry:     {}", layout.definition.display());
}

fn is_installed(layout: &Layout, host: &mut impl Host) -> bool {
    match layout.query_step() {
        Some(step) => host.exec(&step).is_ok() || layout.definition.exists(),
        None => layout.definition.exists(),
    }
}

fn uninstall(
    layout: &Layout,
    host: &mut impl Host,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<ExitCode, String> {
    if dry_run {
        let _ = writeln!(out, "Would run:");
        for s in layout.uninstall_steps() {
            let _ = writeln!(out, "  {}", s.display());
        }
        let _ = writeln!(out, "Would remove {}", layout.definition.display());
        for s in layout.after_uninstall_steps() {
            let _ = writeln!(out, "  {}", s.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !is_installed(layout, host) {
        let _ = writeln!(out, "Not installed; nothing to remove.");
        return Ok(ExitCode::SUCCESS);
    }
    for step in layout.uninstall_steps() {
        host.exec(&step)?;
    }
    match std::fs::remove_file(&layout.definition) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "cannot remove {}: {e}",
                layout.definition.display()
            ));
        }
    }
    for step in layout.after_uninstall_steps() {
        host.exec(&step)?;
    }
    let _ = writeln!(
        out,
        "Removed: {} is stopped and no longer starts at login.",
        layout.entry_name()
    );
    let data = served(layout, host).map_or_else(|_| layout.home.join("data"), |s| s.data);
    let _ = writeln!(
        out,
        "Kept your data and settings. To delete them too, remove:\n  {}",
        layout.home.display()
    );
    if !data.starts_with(&layout.home) {
        let _ = writeln!(out, "  {}", data.display());
    }
    if let Some(log) = layout.log.as_deref().and_then(Path::parent)
        && !log.starts_with(&layout.home)
    {
        let _ = writeln!(out, "  {}", log.display());
    }
    if let Some(p) = qulight_ingest::config::default_config_path(env_var).filter(|p| p.exists()) {
        let _ = writeln!(out, "  {}", p.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn status(layout: &Layout, host: &mut impl Host, out: &mut impl Write) -> ExitCode {
    let installed = is_installed(layout, host);
    let _ = writeln!(
        out,
        "Start at login: {}",
        if installed {
            format!("installed ({})", layout.entry_name())
        } else {
            "not installed (run `qulight service install`)".to_owned()
        }
    );
    let mut served = match served(layout, host) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(out, "Settings error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let service = instance::running(&layout.home);
    let ours = service.as_ref().is_some_and(|s| served.is_by(s));
    let up = ours && served.url.as_deref().is_none_or(|url| host.is_healthy(url));
    // Whoever else has the address the service should have.
    let mut other = Listener::Nobody;
    let state = match (&served.url, served.http) {
        (Some(url), _) if up => format!("answers at {url}"),
        (Some(url), _) if ours => format!("running, but not healthy at {url} (see the log)"),
        (None, _) if up => "running (the HTTP listener is off)".to_owned(),
        _ if service.is_some() => {
            "running, but not on the addresses in the settings; run `qulight service install` to restart it with them".to_owned()
        }
        (Some(url), Some(addr)) => {
            other = host.listener(addr);
            match other {
                Listener::Nobody => format!("not answering at {url}"),
                Listener::Qulight => {
                    format!("not the login service: another Qulight server answers at {url}")
                }
                Listener::Other => format!("not the login service: another program answers at {url}"),
            }
        }
        _ => "not running (the HTTP listener is off)".to_owned(),
    };
    let _ = writeln!(out, "Server:    {state}");
    if other != Listener::Nobody {
        // That web UI, if there is one, is not the service's.
        served.url = None;
    }
    if installed {
        let program = std::fs::read(&layout.definition)
            .ok()
            .and_then(|b| program_in(layout.os, &b));
        let exe = program.map_or_else(
            || std::env::current_exe().unwrap_or_default(),
            PathBuf::from,
        );
        print_places(layout, &served, &exe, out);
        if other != Listener::Nobody {
            let _ = writeln!(
                out,
                "\nThe data folder above is the login service's, not the other server's. Stop the other\nserver, then run `qulight service install`.\n{OLDER_SERVICE}"
            );
        } else if service.is_none() {
            let _ = writeln!(
                out,
                "Start it now: {} (the log says why it stopped)",
                layout.start_command()
            );
        }
    }
    if installed && up {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The program a definition file starts, read back from what [`Layout::definition_text`]
/// wrote.
pub(crate) fn program_in(os: Os, bytes: &[u8]) -> Option<String> {
    let text = if os == Os::Windows && bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16(&units).ok()?
    } else {
        String::from_utf8(bytes.to_vec()).ok()?
    };
    let unxml = |s: &str| {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    };
    match os {
        Os::Windows => {
            let a = text.find("<Command>\"")? + "<Command>\"".len();
            let b = a + text[a..].find("\"</Command>")?;
            Some(unxml(&text[a..b]))
        }
        Os::Mac => {
            let a = text.find("<array>")?;
            let s = text[a..].find("<string>")? + a + "<string>".len();
            let e = s + text[s..].find("</string>")?;
            Some(unxml(&text[s..e]))
        }
        Os::Linux => {
            let line = text.lines().find(|l| l.starts_with("ExecStart=\""))?;
            let q = &line["ExecStart=\"".len()..];
            let mut out = String::new();
            let mut chars = q.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.push(chars.next()?),
                    '"' => return Some(out.replace("%%", "%").replace("$$", "$")),
                    c => out.push(c),
                }
            }
            None
        }
    }
}

/// `qulight service run`: move into the per-user folder and serve. On Windows the output
/// goes to the log file and the console window the task opened is let go.
fn serve(args: &[String], out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = out.write_all(help().as_bytes());
        return ExitCode::SUCCESS;
    }
    let layout = match host_layout() {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) =
        std::fs::create_dir_all(&layout.home).and_then(|()| std::env::set_current_dir(&layout.home))
    {
        let _ = writeln!(err, "error: cannot use {}: {e}", layout.home.display());
        return ExitCode::FAILURE;
    }
    #[cfg(windows)]
    if let Some(log) = &layout.log
        && let Err(e) = windows::log_to(log)
    {
        let _ = writeln!(err, "error: cannot open the log {}: {e}", log.display());
        return ExitCode::FAILURE;
    }
    let _ = writeln!(
        err,
        "qulight service: started {} in {}",
        utc_now(),
        layout.home.display()
    );
    // Held until the server stops; see `instance`.
    let mut announced = None;
    qulight_ingest::cli::serve_with(args, out, err, |running, mode| {
        let listens: Vec<SocketAddr> = [running.http_addr(), running.grpc_addr()]
            .into_iter()
            .flatten()
            .collect();
        announced = Some(instance::announce(&layout.home, &listens));
        crate::update::watch(running, mode, matches!(announced, Some(Ok(_))));
        if let Some(Err(e)) = &announced {
            let _ = writeln!(
                io::stderr(),
                "qulight service: `qulight service status` will not see this server: cannot write in {}: {e}",
                layout.home.display()
            );
        }
    })
}

/// The time as `2026-12-15T10:20:30Z`.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(windows)]
mod windows {
    use std::fs::OpenOptions;
    use std::io;
    use std::os::windows::io::IntoRawHandle;
    use std::path::Path;

    /// The log is moved to `qulight.log.1` when `service run` starts and it is over this
    /// size (launchd and journald keep their own logs on the other systems).
    const LOG_ROTATE_BYTES: u64 = 1024 * 1024;

    use windows_sys::Win32::System::Console::{
        FreeConsole, GetConsoleProcessList, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    /// Sends standard output and error to `log` (appended; moved to `.1` first when over
    /// the size limit) and lets go of a console that only this process uses, which closes
    /// the window Task Scheduler opened for it.
    #[allow(unsafe_code, reason = "three system calls, no safe wrapper in std")]
    pub(super) fn log_to(log: &Path) -> io::Result<()> {
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if std::fs::metadata(log).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
            let mut old = log.as_os_str().to_owned();
            old.push(".1");
            let _ = std::fs::rename(log, old);
        }
        let file = OpenOptions::new().create(true).append(true).open(log)?;
        let mut list = [0u32; 2];
        // SAFETY: `list` is writable memory for two process ids, its length is passed.
        let on_console = unsafe { GetConsoleProcessList(list.as_mut_ptr(), 2) };
        if on_console == 1 {
            // SAFETY: no arguments; it only detaches this process from its console.
            unsafe { FreeConsole() };
        }
        // The handle lives for the rest of the process: standard output and error use it.
        let handle = file.into_raw_handle();
        // SAFETY: `handle` is an open file handle that is never closed.
        let ok = unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, handle) != 0
                && SetStdHandle(STD_ERROR_HANDLE, handle) != 0
        };
        if ok {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn windows() -> Layout {
        Layout::new(
            Os::Windows,
            &env(&[
                ("LOCALAPPDATA", r"C:\Users\Ann Lee\AppData\Local"),
                ("USERPROFILE", r"C:\Users\Ann Lee"),
            ]),
            r"PC\Ann Lee".to_owned(),
        )
        .unwrap()
    }

    fn mac() -> Layout {
        Layout::new(Os::Mac, &env(&[("HOME", "/Users/ann")]), "501".to_owned()).unwrap()
    }

    fn linux() -> Layout {
        Layout::new(Os::Linux, &env(&[("HOME", "/home/ann")]), String::new()).unwrap()
    }

    #[test]
    fn per_user_folders() {
        let w = windows();
        assert_eq!(
            w.home,
            PathBuf::from(r"C:\Users\Ann Lee\AppData\Local\qulight")
        );
        assert_eq!(
            w.log.as_deref(),
            Some(Path::new(
                r"C:\Users\Ann Lee\AppData\Local\qulight\logs\qulight.log"
            ))
        );
        let m = mac();
        assert_eq!(
            m.home,
            PathBuf::from("/Users/ann/Library/Application Support/qulight")
        );
        assert_eq!(
            m.definition,
            PathBuf::from("/Users/ann/Library/LaunchAgents/qulight.plist")
        );
        assert_eq!(
            m.log.as_deref(),
            Some(Path::new("/Users/ann/Library/Logs/qulight/qulight.log"))
        );
        let l = linux();
        assert_eq!(l.home, PathBuf::from("/home/ann/.local/share/qulight"));
        assert_eq!(
            l.definition,
            PathBuf::from("/home/ann/.config/systemd/user/qulight.service")
        );
        assert_eq!(l.log_hint(), "journalctl --user -u qulight");
    }

    #[test]
    fn xdg_folders_win_when_absolute() {
        let l = Layout::new(
            Os::Linux,
            &env(&[
                ("HOME", "/home/ann"),
                ("XDG_DATA_HOME", "/data/ann"),
                ("XDG_CONFIG_HOME", "relative"),
            ]),
            String::new(),
        )
        .unwrap();
        assert_eq!(l.home, PathBuf::from("/data/ann/qulight"));
        assert_eq!(
            l.definition,
            PathBuf::from("/home/ann/.config/systemd/user/qulight.service")
        );
    }

    #[test]
    fn missing_home_is_an_error() {
        assert!(Layout::new(Os::Mac, &env(&[]), "501".to_owned()).is_err());
        assert!(Layout::new(Os::Linux, &env(&[("HOME", "rel")]), String::new()).is_err());
        assert!(Layout::new(Os::Windows, &env(&[]), String::new()).is_err());
        // USERPROFILE is enough on Windows.
        let w = Layout::new(
            Os::Windows,
            &env(&[("USERPROFILE", r"C:\Users\ann")]),
            String::new(),
        )
        .unwrap();
        assert_eq!(w.home, PathBuf::from(r"C:\Users\ann\AppData\Local\qulight"));
    }

    #[test]
    fn task_xml_runs_service_run_at_this_users_logon() {
        let w = windows();
        let x = w
            .definition_text(Path::new(r"C:\Tools\A&B\qulight.exe"))
            .unwrap();
        assert!(x.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"));
        assert!(x.contains(
            "<LogonTrigger>\n      <Enabled>true</Enabled>\n      <UserId>PC\\Ann Lee</UserId>"
        ));
        assert!(x.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(x.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(x.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(x.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(x.contains("<Command>\"C:\\Tools\\A&amp;B\\qulight.exe\"</Command>"));
        assert!(x.contains("<Arguments>service run</Arguments>"));
        assert!(x.contains(
            r"<WorkingDirectory>C:\Users\Ann Lee\AppData\Local\qulight</WorkingDirectory>"
        ));
        assert_eq!(x.matches("<Task ").count(), 1);
        assert!(x.trim_end().ends_with("</Task>"));
    }

    #[test]
    fn plist_runs_service_run_with_a_log() {
        let p = mac()
            .definition_text(Path::new("/opt/q <1>/qulight"))
            .unwrap();
        assert!(p.contains("<key>Label</key>\n  <string>qulight</string>"));
        assert!(p.contains(
            "<array>\n    <string>/opt/q &lt;1&gt;/qulight</string>\n    <string>service</string>\n    <string>run</string>\n  </array>"
        ));
        assert!(p.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(p.contains("<key>SuccessfulExit</key>\n    <false/>"));
        assert_eq!(
            p.matches("<string>/Users/ann/Library/Logs/qulight/qulight.log</string>")
                .count(),
            2
        );
        // Every opened tag closes (a cheap check that the XML is well formed).
        for tag in ["plist", "dict", "array"] {
            assert_eq!(
                p.matches(&format!("<{tag}")).count(),
                p.matches(&format!("</{tag}>")).count(),
                "{tag}"
            );
        }
    }

    #[test]
    fn unit_quotes_the_program() {
        let u = linux()
            .definition_text(Path::new("/home/ann/my bin/50%$\"q\\/qulight"))
            .unwrap();
        assert!(
            u.contains("ExecStart=\"/home/ann/my bin/50%%$$\\\"q\\\\/qulight\" service run\n"),
            "{u}"
        );
        assert!(u.contains("Restart=on-failure"));
        assert!(u.contains("WantedBy=default.target"));
        assert!(!u.contains("WorkingDirectory"));
        assert!(
            u.contains("Environment=\"XDG_DATA_HOME=/home/ann/.local/share\"\n"),
            "{u}"
        );
        // `%` is special in Environment=, `$` is not.
        let l = Layout::new(
            Os::Linux,
            &env(&[("HOME", "/home/ann"), ("XDG_DATA_HOME", "/d/5%$$x y")]),
            String::new(),
        )
        .unwrap();
        let u = l.definition_text(Path::new("/q")).unwrap();
        assert!(
            u.contains("Environment=\"XDG_DATA_HOME=/d/5%%$$x y\"\n"),
            "{u}"
        );
    }

    /// A computer with one login service and maybe other servers, none of them real. Only
    /// the service folder, in a temporary folder, is.
    struct Fake {
        dir: tempfile::TempDir,
        layout: Layout,
        http: SocketAddr,
        grpc: SocketAddr,
        others: Vec<(SocketAddr, Listener)>,
        /// Servers that take their address while the service starts.
        late: Vec<(SocketAddr, Listener)>,
        registered: bool,
        service: Option<instance::ServiceLock>,
        /// The service manager does not really stop the old service.
        stuck: bool,
        healthy: bool,
        ran: Vec<String>,
    }

    impl Fake {
        fn new(os: Os) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("qulight");
            let layout = Layout {
                os,
                definition: dir.path().join("entries").join("entry"),
                log: (os != Os::Linux).then(|| dir.path().join("logs").join("qulight.log")),
                home,
                user: "501".to_owned(),
            };
            Self {
                dir,
                layout,
                http: "127.0.0.1:4318".parse().unwrap(),
                grpc: "127.0.0.1:4317".parse().unwrap(),
                others: Vec::new(),
                late: Vec::new(),
                registered: false,
                service: None,
                stuck: false,
                healthy: true,
                ran: Vec::new(),
            }
        }

        fn start(&mut self) {
            self.others.append(&mut self.late);
            let free = self
                .others
                .iter()
                .all(|(a, _)| *a != self.http && *a != self.grpc);
            if self.service.is_none() && free {
                self.service =
                    Some(instance::announce(&self.layout.home, &[self.http, self.grpc]).unwrap());
            }
        }

        fn install(&mut self) -> Result<(ExitCode, String), String> {
            let layout = self.layout.clone();
            let mut out = Vec::new();
            let code = install(&layout, self, false, &mut out)?;
            Ok((code, String::from_utf8(out).unwrap()))
        }

        fn status(&mut self) -> (ExitCode, String) {
            let layout = self.layout.clone();
            let mut out = Vec::new();
            let code = status(&layout, self, &mut out);
            (code, String::from_utf8(out).unwrap())
        }
    }

    impl Host for Fake {
        fn exec(&mut self, step: &Step) -> Result<(), String> {
            let has = |words: &[&str]| step.argv.iter().any(|a| words.contains(&a.as_str()));
            if has(&["/Query", "print"]) {
                return if self.registered {
                    Ok(())
                } else {
                    Err("not found".to_owned())
                };
            }
            self.ran.push(step.display());
            if has(&["/End", "bootout", "restart", "disable"]) && !self.stuck {
                self.service = None;
            }
            if has(&["/Create", "bootstrap", "enable"]) {
                self.registered = true;
            }
            if has(&["/Run", "bootstrap", "restart"]) {
                self.start();
            }
            Ok(())
        }

        fn config(&mut self) -> Result<Config, String> {
            Ok(Config {
                http_listen: Some(self.http),
                grpc_listen: Some(self.grpc),
                ..Config::default()
            })
        }

        fn listener(&mut self, addr: SocketAddr) -> Listener {
            let other = self.others.iter().find(|(a, _)| *a == addr);
            let service = instance::running(&self.layout.home).filter(|s| s.holds(addr));
            match (other, service) {
                (Some((_, who)), _) => *who,
                (None, Some(_)) => Listener::Qulight,
                (None, None) => Listener::Nobody,
            }
        }

        fn is_healthy(&mut self, _url: &str) -> bool {
            self.healthy
        }

        fn pause(&mut self) {}
    }

    const ALL: [Os; 3] = [Os::Windows, Os::Mac, Os::Linux];

    #[test]
    fn install_starts_the_service_and_can_run_again() {
        for os in ALL {
            let mut pc = Fake::new(os);
            let (code, out) = pc.install().unwrap();
            assert_eq!(code, ExitCode::SUCCESS, "{out}");
            assert!(
                out.contains("Running:   answers at http://127.0.0.1:4318\n"),
                "{out}"
            );
            let first = instance::running(&pc.layout.home).unwrap();

            // The address is taken now, but by the service that install replaces.
            let (code, out) = pc.install().unwrap();
            assert_eq!(code, ExitCode::SUCCESS, "{out}");
            assert!(out.contains("Running:   answers at"), "{out}");
            let second = instance::running(&pc.layout.home).unwrap();
            assert!(!second.is_same_start(&first));

            // Also with a new address in the settings.
            pc.http = "127.0.0.1:5318".parse().unwrap();
            let (code, out) = pc.status();
            assert_eq!(code, ExitCode::FAILURE);
            assert!(
                out.contains("not on the addresses in the settings"),
                "{out}"
            );
            let (code, out) = pc.install().unwrap();
            assert_eq!(code, ExitCode::SUCCESS, "{out}");
            assert!(out.contains("answers at http://127.0.0.1:5318\n"), "{out}");
        }
    }

    #[test]
    fn install_changes_nothing_when_another_server_has_the_address() {
        for os in ALL {
            let mut pc = Fake::new(os);
            pc.others.push((pc.http, Listener::Qulight));
            let why = pc.install().unwrap_err();
            assert!(
                why.starts_with(
                    "another Qulight server already answers at 127.0.0.1:4318. Nothing was changed."
                ),
                "{why}"
            );
            assert!(why.contains("Stop the other server"), "{why}");
            assert!(why.contains("data_dir = '"), "{why}");
            let data = pc.layout.home.join("data");
            assert!(
                why.contains(&format!("so that it becomes {}", data.display())),
                "{why}"
            );
            assert!(!why.contains("older version"), "{why}");
            assert!(!why.contains('\u{2014}'), "no em dashes");
            assert_eq!(pc.ran, [""; 0]);
            assert_eq!(std::fs::read_dir(pc.dir.path()).unwrap().count(), 0);

            // A folder that is there must not be moved over.
            std::fs::create_dir_all(&data).unwrap();
            let why = pc.install().unwrap_err();
            assert!(!why.contains("so that it becomes"), "{why}");
            assert!(why.contains("data_dir = '"), "{why}");
        }
    }

    #[test]
    fn install_names_the_setting_when_another_program_has_an_address() {
        let mut pc = Fake::new(Os::Linux);
        pc.others.push((pc.grpc, Listener::Other));
        let why = pc.install().unwrap_err();
        assert!(
            why.contains("another program already answers at 127.0.0.1:4317"),
            "{why}"
        );
        assert!(why.contains("grpc_listen = \"127.0.0.1:14317\""), "{why}");
        assert_eq!(pc.ran, [""; 0]);
    }

    #[test]
    fn an_installed_service_does_not_make_another_server_ours() {
        for os in ALL {
            let mut pc = Fake::new(os);
            let _ = pc.install().unwrap();
            // The service stopped and someone started `qulight serve`, maybe even on the
            // service's data.
            pc.service = None;
            pc.others.push((pc.http, Listener::Qulight));
            pc.ran.clear();
            let why = pc.install().unwrap_err();
            assert!(why.contains("another Qulight server"), "{why}");
            assert!(why.contains(OLDER_SERVICE), "{why}");
            assert_eq!(pc.ran, [""; 0]);
            assert!(pc.layout.definition.exists());

            let (code, out) = pc.status();
            assert_eq!(code, ExitCode::FAILURE);
            assert!(
                out.contains("Server:    not the login service: another Qulight server answers at http://127.0.0.1:4318\n"),
                "{out}"
            );
            assert!(!out.contains("Web UI"), "{out}");
            assert!(out.contains("not the other server's"), "{out}");
            assert!(!out.contains("Start it now"), "{out}");
        }
    }

    #[test]
    fn install_says_when_the_service_did_not_come_up() {
        for os in ALL {
            // Another server was quicker.
            let mut pc = Fake::new(os);
            pc.late.push((pc.http, Listener::Qulight));
            let (code, out) = pc.install().unwrap();
            assert_eq!(code, ExitCode::FAILURE);
            assert!(out.contains("warning: started, but"), "{out}");
            assert!(!out.contains("Running:"), "{out}");
        }
        // The old service never stopped, so the new one did not start.
        let mut pc = Fake::new(Os::Windows);
        let _ = pc.install().unwrap();
        pc.stuck = true;
        let (code, out) = pc.install().unwrap();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(!out.contains("Running:"), "{out}");
    }

    #[test]
    fn status_tells_the_states_apart() {
        let mut pc = Fake::new(Os::Linux);
        let (code, out) = pc.status();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.contains("Start at login: not installed"), "{out}");
        assert!(out.contains("not answering at"), "{out}");

        let _ = pc.install().unwrap();
        let (code, out) = pc.status();
        assert_eq!(code, ExitCode::SUCCESS, "{out}");
        assert!(
            out.contains("Server:    answers at http://127.0.0.1:4318\n"),
            "{out}"
        );
        assert!(out.contains("Web UI:    http://127.0.0.1:4318/\n"), "{out}");

        pc.healthy = false;
        let (code, out) = pc.status();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.contains("running, but not healthy"), "{out}");

        pc.service = None;
        let (code, out) = pc.status();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.contains("not answering at"), "{out}");
        assert!(out.contains("Start it now: systemctl"), "{out}");

        pc.others.push((pc.http, Listener::Other));
        let (_, out) = pc.status();
        assert!(out.contains("another program answers at"), "{out}");
    }

    /// Answers every connection on a free port with `answer`, for as long as the tests run.
    fn serve_text(answer: &'static str) -> SocketAddr {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let _ = io::Read::read(&mut s, &mut [0; 1024]);
                let _ = s.write_all(answer.as_bytes());
            }
        });
        addr
    }

    #[test]
    fn the_port_check_knows_a_qulight_server() {
        let qulight =
            serve_text("HTTP/1.1 503 Service Unavailable\r\n\r\nstopped\nwal_state: stopped\n");
        assert_eq!(listener(qulight), Listener::Qulight);
        let other = serve_text("HTTP/1.1 200 OK\r\n\r\nok\n");
        assert_eq!(listener(other), Listener::Other);
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert_eq!(listener(closed), Listener::Nobody);
    }

    #[test]
    fn the_program_reads_back_from_each_file() {
        let tricky = "/a b/50%$\"&<x>'/qulight";
        for (layout, exe) in [
            (windows(), r"C:\a b\x&y<1>'\qulight.exe"),
            (mac(), tricky),
            (linux(), tricky),
        ] {
            let text = layout.definition_text(Path::new(exe)).unwrap();
            let bytes: Vec<u8> = if layout.os == Os::Windows {
                std::iter::once(0xFEFF_u16)
                    .chain(text.encode_utf16())
                    .flat_map(u16::to_le_bytes)
                    .collect()
            } else {
                text.into_bytes()
            };
            assert_eq!(program_in(layout.os, &bytes).as_deref(), Some(exe));
        }
    }

    #[test]
    fn control_characters_are_refused() {
        for layout in [windows(), mac(), linux()] {
            assert!(layout.definition_text(Path::new("/x\n[Service]")).is_err());
        }
    }

    #[test]
    fn steps_register_start_and_undo() {
        let show = |steps: Vec<Step>| -> Vec<String> { steps.iter().map(Step::display).collect() };
        let w = windows();
        assert_eq!(
            show(w.install_steps()),
            [
                "schtasks /End /TN Qulight",
                "schtasks /Create /TN Qulight /XML \"C:\\Users\\Ann Lee\\AppData\\Local\\qulight\\qulight-task.xml\" /F",
                "schtasks /Run /TN Qulight",
            ]
        );
        assert_eq!(
            show(w.uninstall_steps()),
            [
                "schtasks /End /TN Qulight",
                "schtasks /Delete /TN Qulight /F"
            ]
        );
        assert_eq!(
            show(mac().install_steps()),
            [
                "launchctl bootout gui/501/qulight",
                "launchctl enable gui/501/qulight",
                "launchctl bootstrap gui/501 /Users/ann/Library/LaunchAgents/qulight.plist",
            ]
        );
        assert_eq!(
            show(mac().uninstall_steps()),
            ["launchctl bootout gui/501/qulight"]
        );
        assert_eq!(mac().start_command(), "launchctl kickstart gui/501/qulight");
        assert_eq!(
            show(linux().install_steps()),
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable qulight.service",
                "systemctl --user restart qulight.service",
            ]
        );
        assert_eq!(
            show(linux().uninstall_steps()),
            ["systemctl --user disable --now qulight.service"]
        );
        // The step that starts it must succeed; only cleanups may fail.
        for l in [windows(), mac(), linux()] {
            assert!(!l.install_steps().last().unwrap().may_fail);
        }
    }

    #[test]
    fn utc_now_is_rfc3339() {
        let t = utc_now();
        assert_eq!(t.len(), 20, "{t}");
        assert!(t.starts_with("20") && t.ends_with('Z'), "{t}");
        assert_eq!(&t[10..11], "T");
    }

    #[test]
    fn help_and_usage() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(run(&[], &mut out, &mut err), ExitCode::SUCCESS);
        let help = String::from_utf8(out).unwrap();
        assert!(help.contains("qulight service install"));
        assert!(!help.contains('\u{2014}'), "no em dashes");
        let mut out = Vec::new();
        let code = run(&["nope".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::from(EXIT_USAGE));
        let code = run(
            &["status".to_owned(), "--dry-run".to_owned()],
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::from(EXIT_USAGE));
    }

    #[test]
    fn dry_run_changes_nothing() {
        let Ok(layout) = host_layout() else { return };
        let existed = layout.definition.exists();
        for cmd in ["install", "uninstall"] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run(
                &[cmd.to_owned(), "--dry-run".to_owned()],
                &mut out,
                &mut err,
            );
            assert_eq!(code, ExitCode::SUCCESS, "{}", String::from_utf8_lossy(&err));
            let out = String::from_utf8(out).unwrap();
            assert!(
                out.contains(&layout.definition.display().to_string()),
                "{out}"
            );
        }
        assert_eq!(layout.definition.exists(), existed);
    }
}
