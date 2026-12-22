//! Restart only the current user's running registration for this exact executable.
use super::{
    Host, LABEL, Layout, Os, Served, Step, TASK, ThisComputer, UNIT, comes_up, exec, host_layout,
    instance, program_in, served,
};
use std::{fs, path::Path, process::Command, time::Duration};

pub(crate) struct Service {
    layout: Layout,
    listeners: Served,
}

pub(crate) fn running_service(exe: &Path) -> Result<Option<Service>, String> {
    let layout = host_layout()?;
    let Some(before) = instance::running(&layout.home) else {
        return Ok(None);
    };
    let bytes =
        fs::read(&layout.definition).map_err(|e| format!("cannot verify login service: {e}"))?;
    let program = program_in(layout.os, &bytes).ok_or("unrecognized service definition")?;
    if fs::canonicalize(program).ok() != Some(fs::canonicalize(exe).map_err(|e| e.to_string())?) {
        return Ok(None);
    }
    let listeners = served(&layout, &mut ThisComputer)?;
    if !listeners.is_by(&before) || !listeners.url.as_deref().is_some_and(super::is_healthy) {
        return Err("cannot verify the running login service and its HTTP health check".into());
    }
    Ok(Some(Service { layout, listeners }))
}

impl Service {
    pub(crate) fn restart(&self, expected: Option<&str>) -> Result<(), String> {
        let before = instance::running(&self.layout.home);
        match self.layout.os {
            Os::Linux => exec(&Step::new(&["systemctl", "--user", "restart", UNIT]))?,
            Os::Mac => exec(&Step::new(&[
                "launchctl",
                "kickstart",
                "-k",
                &format!("gui/{}/{LABEL}", self.layout.user),
            ]))?,
            Os::Windows => {
                if before.is_some() {
                    exec(&Step::new(&["schtasks", "/End", "/TN", TASK]))?;
                    for _ in 0..40 {
                        if instance::running(&self.layout.home).is_none() {
                            break;
                        }
                        ThisComputer.pause();
                    }
                }
                exec(&Step::new(&["schtasks", "/Run", "/TN", TASK]))?;
            }
        }
        if !comes_up(
            &self.layout,
            &self.listeners,
            before.as_ref(),
            &mut ThisComputer,
        ) {
            return Err("the restarted service did not pass its health check".into());
        }
        if let Some(version) = expected {
            let url = self
                .listeners
                .url
                .as_deref()
                .ok_or("missing service address")?;
            let end = std::time::Instant::now() + Duration::from_secs(60);
            while !qulight_ingest::health::ready(url, version) {
                if std::time::Instant::now() >= end {
                    return Err(format!("v{version} did not report a ready store"));
                }
                ThisComputer.pause();
            }
        }
        Ok(())
    }
}

pub(crate) fn require_auto() -> Result<(), String> {
    if ThisComputer.config()?.updates != "auto" {
        return Err("automatic updates are disabled".into());
    }
    Ok(())
}

// The updater must survive the service manager stopping the old process. Use
// a transient job and remember attempts across restarts to avoid rollback loops.
pub(crate) fn schedule(interval: Duration) -> Result<(), String> {
    require_auto()?;
    let layout = host_layout()?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let marker = layout.home.join("update.attempt");
    if fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < interval)
    {
        return Err("an update was attempted recently. See the service log".into());
    }
    fs::write(&marker, super::utc_now()).map_err(|e| e.to_string())?;
    let log_path = layout.home.join("update.log");
    let mut cmd = match layout.os {
        Os::Linux => {
            let mut c = Command::new("systemd-run");
            c.args(["--user", "--quiet", "--collect", "--wait", "--pipe"]);
            for key in ["XDG_DATA_HOME", "XDG_CONFIG_HOME"] {
                if std::env::var_os(key).is_some() {
                    c.arg(format!("--setenv={key}"));
                }
            }
            c.arg("--").arg(exe);
            c
        }
        Os::Mac => {
            let mut c = Command::new("launchctl");
            c.args([
                "submit",
                "-l",
                &format!("qulight-update-{}", std::process::id()),
                "-o",
            ])
            .arg(&log_path)
            .arg("-e")
            .arg(&log_path)
            .arg("--")
            .arg(exe);
            c
        }
        Os::Windows => return windows_job(&layout, &exe, &marker),
    };
    let log = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(log_path)
        .map_err(|e| e.to_string())?;
    cmd.args(["update", "--automatic"])
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("update job failed ({status})"));
    }
    // launchctl reports submission, not the exit status. If the old service
    // is still running, use the child's result to surface a failed attempt.
    if matches!(layout.os, Os::Mac) {
        return wait_for_result(&marker);
    }
    Ok(())
}

fn wait_for_result(marker: &Path) -> Result<(), String> {
    for _ in 0..480 {
        match fs::read_to_string(marker).as_deref() {
            Ok("failed") => return Err("automatic update failed. See update.log".into()),
            Ok("finished") => return Ok(()),
            _ => ThisComputer.pause(),
        }
    }
    Err("update job did not finish. See update.log".into())
}

pub(crate) fn record_attempt(success: bool) {
    if cfg!(any(windows, target_os = "macos"))
        && let Ok(layout) = host_layout()
    {
        let _ = fs::write(
            layout.home.join("update.attempt"),
            if success { "finished" } else { "failed" },
        );
    }
}

// A process launched by Task Scheduler can be in a job that forbids breakaway.
// Ask the scheduler for a separate, same-user, demand-only instance instead.
// Remove its registration before allowing it to restart the login service.
fn windows_job(layout: &Layout, exe: &Path, marker: &Path) -> Result<(), String> {
    let temp = tempfile::Builder::new()
        .prefix("update-")
        .tempdir_in(&layout.home)
        .map_err(|e| e.to_string())?;
    let suffix = temp
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid task name")?;
    let name = format!("{TASK}-{suffix}");
    let mut task = layout.clone();
    task.definition = temp.path().join("job.xml");
    let user = super::xml(&layout.user);
    let program = super::xml(super::text(exe)?);
    let dir = super::xml(super::text(&layout.home)?);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Principals><Principal id="Owner"><UserId>{user}</UserId>
    <LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>
  </Principal></Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <ExecutionTimeLimit>PT15M</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Owner"><Exec>
    <Command>"{program}"</Command><Arguments>update --automatic</Arguments>
    <WorkingDirectory>{dir}</WorkingDirectory>
  </Exec></Actions>
</Task>
"#
    );
    super::write_definition(&task, &xml)?;
    let file = super::text(&task.definition)?;
    exec(&Step::new(&[
        "schtasks", "/Create", "/TN", &name, "/XML", file,
    ]))?;
    let started = exec(&Step::new(&["schtasks", "/Run", "/TN", &name]))
        .and_then(|()| wait_for_marker(marker, "started"));
    exec(&Step::new(&["schtasks", "/Delete", "/TN", &name, "/F"]))?;
    started?;
    fs::write(marker, "proceed").map_err(|e| e.to_string())?;
    wait_for_result(marker)
}

fn wait_for_marker(marker: &Path, expected: &str) -> Result<(), String> {
    for _ in 0..80 {
        if fs::read_to_string(marker).is_ok_and(|v| v == expected) {
            return Ok(());
        }
        ThisComputer.pause();
    }
    Err("timed out starting update task".into())
}

#[cfg(windows)]
pub(crate) fn begin_attempt() -> Result<(), String> {
    let layout = host_layout()?;
    super::windows::log_to(&layout.home.join("update.log")).map_err(|e| e.to_string())?;
    let marker = layout.home.join("update.attempt");
    fs::write(&marker, "started").map_err(|e| e.to_string())?;
    wait_for_marker(&marker, "proceed")
}
