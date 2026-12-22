//! The browser reads cached state. Only a local process can install a release.
use ring::digest::{SHA256, digest};
use semver::Version;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

use crate::service::updates;

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const DAY: Duration = Duration::from_hours(24);
const LIMIT: u64 = 32 * 1024 * 1024;
const HELP: &str = "Usage: qulight update [--check | --require-signature]

  --check              Show the latest stable release without installing it
  --require-signature  Require cosign verification of the signed checksums

By default, download and verify the update, then replace this executable.
A running login service is restarted and checked. Restart other servers yourself.
Use the container image to update Docker deployments.
";

fn container() -> bool {
    std::env::var_os("QULIGHT_CONTAINER").is_some() || Path::new("/.dockerenv").exists()
}

// Share the installer's fixed default, never its runtime override.
fn repo() -> Result<&'static str, String> {
    include_str!("../../../install/install.sh")
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("repo=${QULIGHT_REPO:-")?
                .strip_suffix('}')
        })
        .ok_or_else(|| "release repository missing from build".to_owned())
}

fn asset_name() -> Result<String, String> {
    let suffix = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "pc-windows-msvc",
        ("linux", "x86_64" | "aarch64") => "unknown-linux-musl",
        ("macos", "x86_64" | "aarch64") => "apple-darwin",
        _ => return Err("no published binary for this platform".into()),
    };
    Ok(format!(
        "qulight-{}-{suffix}.bin.gz",
        std::env::consts::ARCH
    ))
}

fn get(url: &str, limit: u64, seconds: u64) -> Result<Vec<u8>, String> {
    let mut response = qulight_hook::transport::http_agent("qulight-updater")
        .get(url)
        .config()
        .https_only(true)
        .max_redirects(4)
        .timeout_global(Some(Duration::from_secs(seconds)))
        .timeout_connect(Some(Duration::from_secs(8)))
        .build()
        .call()
        .map_err(|e| format!("cannot reach GitHub: {e}"))?;
    if response.status().as_u16() != 200 {
        return Err(format!(
            "GitHub returned HTTP {}. Check release availability and rate limits.",
            response.status()
        ));
    }
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| format!("cannot read release: {e}"))
}

struct Release {
    version: Version,
    metadata: Value,
}

impl Release {
    fn latest() -> Result<Self, String> {
        let latest = Self::fetch("latest")?;
        let asset = asset_name()?;
        let platform = if container() {
            "qulight-docker"
        } else {
            asset.trim_end_matches(".bin.gz")
        };
        if let Some(version) = latest.fallback(platform)? {
            let previous = Self::fetch(&format!("tags/v{version}"))?;
            if previous.version != version || previous.fallback(platform)?.is_some() {
                return Err("invalid platform release".into());
            }
            return Ok(previous);
        }
        Ok(latest)
    }

    fn fetch(endpoint: &str) -> Result<Self, String> {
        let url = format!(
            "https://api.github.com/repos/{}/releases/{endpoint}",
            repo()?
        );
        let data = get(&url, 1024 * 1024, 15)?;
        Self::parse(serde_json::from_slice(&data).map_err(|_| "invalid release metadata")?)
    }

    fn fallback(&self, platform: &str) -> Result<Option<Version>, String> {
        let prefix = format!("{platform}.fallback-v");
        let mut matches = self.metadata["assets"]
            .as_array()
            .ok_or("missing release assets")?
            .iter()
            .filter_map(|a| a["name"].as_str()?.strip_prefix(&prefix));
        let Some(tag) = matches.next() else {
            return Ok(None);
        };
        let version = Version::parse(tag).map_err(|_| "invalid fallback version")?;
        if matches.next().is_some()
            || version >= self.version
            || !version.pre.is_empty()
            || !version.build.is_empty()
        {
            return Err("expected one earlier stable platform release".into());
        }
        Ok(Some(version))
    }

    fn parse(metadata: Value) -> Result<Self, String> {
        let version = metadata["tag_name"]
            .as_str()
            .and_then(|tag| tag.strip_prefix('v'))
            .and_then(|tag| Version::parse(tag).ok())
            .ok_or("invalid release tag")?;
        if !version.pre.is_empty()
            || !version.build.is_empty()
            || metadata["draft"] != false
            || metadata["prerelease"] != false
        {
            return Err("expected a published stable release".into());
        }
        Ok(Self { version, metadata })
    }

    fn newer(&self) -> bool {
        Version::parse(CURRENT).is_ok_and(|v| self.version.cmp_precedence(&v).is_gt())
    }

    fn url(&self, file: &str) -> Result<String, String> {
        Ok(format!(
            "https://github.com/{}/releases/download/v{}/{file}",
            repo()?,
            self.version
        ))
    }

    fn checksum(&self, name: &str, sums: &[u8]) -> Result<String, String> {
        let expected = self.metadata["assets"]
            .as_array()
            .and_then(|a| a.iter().find(|v| v["name"] == name))
            .and_then(|a| a["digest"].as_str())
            .and_then(|s| s.strip_prefix("sha256:"))
            .ok_or("no update asset with a SHA-256 digest for this platform")?;
        let wanted = format!("{expected}  {name}");
        if expected.len() != 64
            || !expected.bytes().all(|b| b.is_ascii_hexdigit())
            || !std::str::from_utf8(sums).is_ok_and(|s| s.lines().any(|l| l == wanted))
        {
            return Err("SHA256SUMS does not match the release digest".into());
        }
        Ok(expected.to_owned())
    }

    fn download(&self, dir: &Path, strict: bool, err: &mut impl Write) -> Result<(), String> {
        let name = asset_name()?;
        let sums = get(&self.url("SHA256SUMS")?, 128 * 1024, 20)?;
        let sha = self.checksum(&name, &sums)?;
        let manifest = dir.join("SHA256SUMS");
        let bundle = dir.join("SHA256SUMS.sigstore.json");
        fs::write(&manifest, sums).map_err(io_error)?;
        fs::write(
            &bundle,
            get(&self.url("SHA256SUMS.sigstore.json")?, 1024 * 1024, 20)?,
        )
        .map_err(io_error)?;
        let identity = format!(
            "https://github.com/{}/.github/workflows/release.yml@refs/tags/v{}",
            repo()?,
            self.version
        );
        match Command::new("cosign")
            .args([
                "verify-blob",
                "--certificate-oidc-issuer",
                "https://token.actions.githubusercontent.com",
                "--certificate-identity",
                &identity,
                "--bundle",
            ])
            .arg(&bundle)
            .arg(&manifest)
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => {}
            Err(e) if !strict && e.kind() == std::io::ErrorKind::NotFound => {
                let _ = writeln!(
                    err,
                    "Warning: cosign is unavailable. Verifying SHA-256 over HTTPS only. Use --require-signature to require cosign."
                );
            }
            Err(e) => return Err(format!("cannot run cosign to verify the release: {e}")),
            Ok(_) => return Err("the release signature did not verify".into()),
        }
        fs::remove_file(manifest).map_err(io_error)?;
        fs::remove_file(bundle).map_err(io_error)?;
        let bytes = get(&self.url(&name)?, LIMIT, 120)?;
        stage(&dir.join(executable()), &bytes, &sha)?;
        let out = Command::new(dir.join(executable()))
            .arg("--version")
            .output()
            .map_err(io_error)?;
        if !out.status.success()
            || String::from_utf8_lossy(&out.stdout).trim() != format!("qulight {}", self.version)
        {
            return Err("downloaded program failed its version check".into());
        }
        Ok(())
    }
}

#[allow(clippy::needless_pass_by_value, reason = "called via Result::map_err")]
fn io_error(e: std::io::Error) -> String {
    e.to_string()
}

fn executable() -> &'static str {
    if cfg!(windows) {
        "qulight.exe"
    } else {
        "qulight"
    }
}

fn stage(path: &Path, bytes: &[u8], expected: &str) -> Result<(), String> {
    use std::fmt::Write as _;
    let mut sha = String::new();
    for b in digest(&SHA256, bytes).as_ref() {
        let _ = write!(sha, "{b:02x}");
    }
    if sha != expected {
        return Err("update download failed SHA-256 verification".into());
    }
    let mut f = fs::File::create_new(path).map_err(io_error)?;
    let mut decoder = flate2::read::GzDecoder::new(bytes).take(LIMIT + 1);
    let len = std::io::copy(&mut decoder, &mut f).map_err(io_error)?;
    if !(1..=LIMIT).contains(&len) {
        return Err("invalid executable size".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(io_error)?;
    }
    f.sync_all().map_err(io_error)
}

// Unix permits atomic replacement. Windows allows renaming a running executable
// but denies overwriting it. Never discard a failed restore.
fn replace(
    exe: &Path,
    dir: tempfile::TempDir,
    mut restart: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let backup = dir.path().join("qulight.previous.exe");
    let new = dir.path().join(executable());
    #[cfg(windows)]
    fs::rename(exe, &backup).map_err(io_error)?;
    #[cfg(not(windows))]
    fs::hard_link(exe, &backup).map_err(io_error)?;
    let installed = fs::rename(&new, exe);
    let swapped = installed.is_ok();
    let failure = match installed.map_err(io_error).and_then(|()| restart()) {
        Ok(()) => {
            #[cfg(windows)]
            if dir.close().is_err() && backup.exists() {
                retire(exe, &backup);
            }
            return Ok(());
        }
        Err(e) => e,
    };
    let restore = || {
        if cfg!(windows) && swapped {
            fs::rename(exe, &new)?;
        }
        fs::rename(&backup, exe)
    };
    if let Err(e) = restore() {
        let _ = dir.keep();
        return Err(format!(
            "{failure}. Restore failed ({e}). Previous executable: {}",
            backup.display()
        ));
    }
    if swapped && let Err(e) = restart() {
        return Err(format!(
            "{failure}. Restored the previous executable but restart failed: {e}"
        ));
    }
    Err(format!("{failure}. Restored the previous executable."))
}

fn perform(
    check: bool,
    automatic: bool,
    strict: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), String> {
    if automatic {
        updates::require_auto()?;
    }
    let release = Release::latest()?;
    let _ = writeln!(
        out,
        "Installed: {CURRENT}. Latest stable: {}.",
        release.version
    );
    if !release.newer() {
        let _ = writeln!(out, "No newer stable release.");
        return Ok(());
    }
    if container() {
        let _ = writeln!(
            out,
            "Pull ghcr.io/{}:{} and recreate the container with the same /data volume.",
            repo()?,
            release.version
        );
        return Ok(());
    }
    if check {
        let _ = writeln!(out, "Run 'qulight update' to install.");
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(io_error)?;
    let parent = exe
        .parent()
        .ok_or("cannot locate the installation directory")?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(exe.with_extension("update.lock"))
        .map_err(|e| format!("cannot write to {}: {e}", parent.display()))?;
    lock.try_lock().map_err(|_| "another update is running")?;
    let dir = tempfile::Builder::new()
        .prefix(".qulight-update-")
        .rand_bytes(6)
        .tempdir_in(parent)
        .map_err(io_error)?;
    let _ = writeln!(out, "Downloading and verifying v{}...", release.version);
    release.download(dir.path(), strict, err)?;
    let service = updates::running_service(&exe)?;
    if automatic && service.is_none() {
        return Err("no matching login service".into());
    }
    let version = release.version.to_string();
    let mut expected = Some(version.as_str());
    replace(&exe, dir, || match &service {
        Some(s) => s.restart(expected.take()),
        None => Ok(()),
    })?;
    let _ = writeln!(
        out,
        "Installed v{}. {}",
        release.version,
        if service.is_some() {
            "The login service restarted and passed its health check."
        } else {
            "Restart any manually managed servers to use it."
        }
    );
    Ok(())
}

// Windows keeps our own image mapped through process exit. Only the installed
// replacement can retire it. Pass a single directory name, never a deletion path.
#[cfg(windows)]
fn retire(exe: &Path, backup: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    let Some(name) = backup.parent().and_then(Path::file_name) else {
        return;
    };
    let result = Command::new(exe)
        .args(["update", "--retire"])
        .arg(name)
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(e) = result {
        let _ = writeln!(
            std::io::stderr(),
            "Previous executable kept at {} ({e})",
            backup.display()
        );
    }
}

#[cfg(windows)]
fn remove_retired(exe: &Path, name: &str) -> Result<(), String> {
    if !name
        .strip_prefix(".qulight-update-")
        .is_some_and(|part| part.len() == 6 && part.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err("invalid staging directory".into());
    }
    let parent = exe.parent().ok_or("missing installation directory")?;
    let dir = parent.join(name);
    if fs::canonicalize(&dir).map_err(io_error)?
        != fs::canonicalize(parent).map_err(io_error)?.join(name)
    {
        return Err("staging directory is a link".into());
    }
    let old = dir.join("qulight.previous.exe");
    for _ in 0..120 {
        if fs::remove_file(&old).is_ok() || !old.try_exists().map_err(io_error)? {
            return fs::remove_dir(&dir).map_err(io_error);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("previous executable still in use".into())
}

pub(crate) fn run(args: &[String], out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    #[cfg(windows)]
    if let [option, name] = args
        && option == "--retire"
    {
        return if std::env::current_exe().is_ok_and(|exe| remove_retired(&exe, name).is_ok()) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let option = args.first().map_or("", String::as_str);
    if args.len() > 1
        || !matches!(
            option,
            "" | "-h" | "--help" | "--check" | "--automatic" | "--require-signature"
        )
    {
        let _ = err.write_all(HELP.as_bytes());
        return ExitCode::from(2);
    }
    if matches!(option, "-h" | "--help") {
        let _ = out.write_all(HELP.as_bytes());
        return ExitCode::SUCCESS;
    }
    let auto = option == "--automatic";
    #[cfg(windows)]
    if auto && let Err(e) = updates::begin_attempt() {
        let _ = writeln!(err, "Update failed: {e}");
        return ExitCode::FAILURE;
    }
    let result = perform(
        option == "--check",
        auto,
        auto || option == "--require-signature",
        out,
        err,
    );
    if auto {
        updates::record_attempt(result.is_ok());
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(err, "Update failed: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn watch(running: &qulight_ingest::Running, mode: &'static str, service: bool) {
    let api = running.api().clone();
    let docker = container();
    let auto = mode == "auto" && service && !docker;
    let mut info = json!({"mode": mode, "container":docker, "automatic":auto, "service":service,
        "repo":repo().ok(), "status":if mode == "off" {"off"} else {"checking"}});
    api.set_update_info(info.clone());
    if mode == "off" {
        return;
    }
    let publisher = api.clone();
    let initial = info.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("release-check".into())
        .spawn(move || {
            loop {
                match Release::latest() {
                    Ok(r) => {
                        info["status"] = json!(if r.newer() { "available" } else { "current" });
                        info["latest"] = json!(r.version.to_string());
                        if auto
                            && r.newer()
                            && let Err(e) = updates::schedule(DAY)
                        {
                            info["status"] = json!("manual");
                            let _ =
                                writeln!(std::io::stderr(), "Cannot start automatic update: {e}");
                        }
                    }
                    Err(e) => {
                        info["status"] = json!("unavailable");
                        let _ = writeln!(std::io::stderr(), "Release check failed: {e}");
                    }
                }
                publisher.set_update_info(info.clone());
                std::thread::sleep(DAY);
            }
        })
    {
        let mut failed = initial;
        failed["status"] = json!("unavailable");
        api.set_update_info(failed);
        let _ = writeln!(std::io::stderr(), "Cannot start release checks: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn release(tag: &str) -> Value {
        json!({"tag_name":tag, "draft":false, "prerelease":false})
    }

    #[test]
    fn only_newer_stable_tags() {
        assert!(repo().unwrap().ends_with("/qulight"));
        for tag in [
            "1.1.0",
            "v1.1",
            "v1.1.0-beta",
            "v1.1.0+other",
            "v1.1.0/evil",
        ] {
            assert!(Release::parse(release(tag)).is_err());
        }
        for flag in ["draft", "prerelease"] {
            let mut r = release("v1.0.0");
            r[flag] = json!(true);
            assert!(Release::parse(r).is_err());
        }
        assert!(!Release::parse(release("v0.0.1")).unwrap().newer());
        assert!(
            !Release::parse(release(&format!("v{CURRENT}")))
                .unwrap()
                .newer()
        );
        assert!(Release::parse(release("v999.0.0")).unwrap().newer());
    }

    #[test]
    fn fallback_is_platform_specific_and_only_accepts_earlier_stable_versions() {
        let mut meta = release("v2.0.0");
        meta["assets"] = json!([{"name": "qulight-test.fallback-v1.9.0"}]);
        let mut r = Release::parse(meta).unwrap();
        assert_eq!(r.fallback("qulight-other").unwrap(), None);
        assert_eq!(
            r.fallback("qulight-test").unwrap(),
            Some(Version::new(1, 9, 0))
        );
        for bad in ["2.0.0", "3.0.0", "1.0.0-beta", "1.0.0+build", "1.0.0/evil"] {
            r.metadata["assets"] = json!([{"name": format!("qulight-test.fallback-v{bad}")}]);
            assert!(r.fallback("qulight-test").is_err());
        }
    }

    #[test]
    fn release_must_match_asset_manifest_and_bytes() {
        use std::fmt::Write as _;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"new binary").unwrap();
        let bytes = encoder.finish().unwrap();
        let mut sha = String::new();
        for b in digest(&SHA256, &bytes).as_ref() {
            write!(sha, "{b:02x}").unwrap();
        }
        let mut r = release("v999.0.0");
        let name = asset_name().unwrap();
        r["assets"] = json!([{"name":name,"digest":format!("sha256:{sha}")}]);
        let r = Release::parse(r).unwrap();
        let sums = format!("{sha}  {name}\n");
        assert!(r.checksum("other", sums.as_bytes()).is_err());
        assert!(
            r.checksum(&name, format!("{sha}  {name}.other").as_bytes())
                .is_err()
        );
        let expected = r.checksum(&name, sums.as_bytes()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(executable());
        assert!(stage(&path, b"changed", &expected).is_err());
        assert!(!path.exists());
        stage(&path, &bytes, &expected).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"new binary");
    }

    #[test]
    fn replacement_and_health_rollback() {
        for failures in 0..=2 {
            let home = tempfile::tempdir().unwrap();
            let dir = tempfile::tempdir_in(&home).unwrap();
            let exe = home.path().join(executable());
            fs::write(&exe, b"old").unwrap();
            fs::write(dir.path().join(executable()), b"new").unwrap();
            let mut tries = 0;
            let result = replace(&exe, dir, || {
                tries += 1;
                assert_eq!(
                    fs::read(&exe).unwrap(),
                    if tries == 1 { b"new" } else { b"old" }
                );
                if tries <= failures {
                    Err("unhealthy".into())
                } else {
                    Ok(())
                }
            });
            assert_eq!(tries, if failures == 0 { 1 } else { 2 });
            assert_eq!(result.is_ok(), failures == 0);
            if failures == 2 {
                assert!(result.unwrap_err().contains("restart failed"));
            }
            assert_eq!(
                fs::read(&exe).unwrap(),
                if failures == 0 { b"new" } else { b"old" }
            );
        }
    }

    #[test]
    fn missing_staged_file_preserves_original() {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir_in(&home).unwrap();
        let exe = home.path().join(executable());
        fs::write(&exe, b"old").unwrap();
        let mut restarted = false;
        assert!(
            replace(&exe, dir, || {
                restarted = true;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert!(!restarted);
    }

    #[test]
    #[cfg(windows)]
    fn cleanup_is_confined_to_the_previous_executable() {
        let home = tempfile::tempdir().unwrap();
        let exe = home.path().join(executable());
        fs::write(&exe, b"keep").unwrap();
        let dir = tempfile::Builder::new()
            .prefix(".qulight-update-")
            .rand_bytes(6)
            .tempdir_in(&home)
            .unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        fs::write(dir.path().join("qulight.previous.exe"), b"old").unwrap();
        assert!(remove_retired(&exe, "../outside").is_err());
        assert!(remove_retired(&exe, ".qulight-update-../bad").is_err());
        remove_retired(&exe, name).unwrap();
        assert!(!dir.path().exists());
        assert_eq!(fs::read(exe).unwrap(), b"keep");
    }

    #[test]
    fn preferences_are_off_by_default_and_validate() {
        use qulight_ingest::Config;
        assert_eq!(Config::default().updates, "off");
        let from_env =
            |v: &str| Config::load(&[], |k| (k == "QULIGHT_UPDATES").then(|| v.to_owned()));
        assert_eq!(from_env("auto").unwrap().updates, "auto");
        assert_eq!(from_env("notify").unwrap().updates, "notify");
        assert!(from_env("yes").is_err());
        assert!(Config::check_file_text("updates = \"notify\"").is_ok());
    }
}
