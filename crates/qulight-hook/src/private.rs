//! Owner-only files and folders. The spool and session state hold prompts, responses and
//! tool output, so on Unix they are created 0600 inside 0700 folders whatever the umask.
//! On Windows they inherit the per-user access rules of the data folder. `qulight import`
//! uses the same helpers for its ledger and lock files.

use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Creates `dir` and missing parents, owner-only on Unix. Existing folders are kept as is.
///
/// # Errors
/// When a folder cannot be created.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Open options that create owner-only files on Unix.
#[must_use]
pub fn options() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut, reason = "only Unix sets a mode"))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Like [`std::fs::write`], but a new file is owner-only.
///
/// # Errors
/// When the file cannot be opened or written.
pub fn write(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    let mut file: File = options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes.as_ref())
}

/// Where a write to `path` would land: the real place of its nearest existing part, every
/// symlink followed (the file itself too, when it is a link), with the missing parts
/// after it.
///
/// # Errors
/// When a part cannot be read, a symlink on the way points nowhere, or a missing part is
/// `..`.
pub fn write_place(path: &Path) -> io::Result<PathBuf> {
    let mut missing: Vec<OsString> = Vec::new();
    let mut at = path;
    loop {
        match std::fs::symlink_metadata(at) {
            Ok(_) => {
                // A link that points nowhere fails here: where it would write is not known.
                let mut real = std::fs::canonicalize(at)?;
                real.extend(missing.iter().rev());
                return Ok(real);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (at.parent(), at.file_name()) else {
                    return Err(e);
                };
                missing.push(name.to_owned());
                at = parent;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Refuses a write to `path` unless [`write_place`] is inside `root`: a `.env` or
/// `.claude` that is a symlink out of the folder is not written through.
///
/// # Errors
/// What to tell the user.
pub fn check_within(root: &Path, path: &Path) -> Result<(), String> {
    let root = std::fs::canonicalize(root)
        .map_err(|e| format!("{} cannot be used ({e})", root.display()))?;
    let real = write_place(path).map_err(|e| {
        format!(
            "{} is not written: where it leads cannot be checked ({e})",
            path.display()
        )
    })?;
    if real.starts_with(&root) {
        Ok(())
    } else {
        Err(format!(
            "{} is not written: it leads to {}, outside {} (a symlink out of the folder)",
            path.display(),
            real.display(),
            root.display()
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn modes() {
        let dir = std::env::temp_dir().join(format!("qulight-private-{}", std::process::id()));
        let nested = dir.join("a");
        create_dir_all(&nested).unwrap();
        write(&nested.join("f"), b"x").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&nested), 0o700);
        assert_eq!(mode(&nested.join("f")), 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod within_tests {
    use super::*;

    #[test]
    fn missing_parts_are_placed_under_the_nearest_real_folder() {
        let base = std::env::temp_dir().join(format!("qulight-within-{}", std::process::id()));
        let root = base.join("root");
        let other = base.join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let real = std::fs::canonicalize(&root).unwrap();
        let p = root.join("a").join("b.json");
        assert_eq!(write_place(&p).unwrap(), real.join("a").join("b.json"));
        assert!(check_within(&root, &p).is_ok());
        let dotdot = root.join("x").join("..").join("y");
        // Unix: a `..` after a missing folder cannot be placed without guessing: refused.
        #[cfg(unix)]
        assert!(write_place(&dotdot).is_err());
        // Windows reads `..` before it opens anything, so that is where a write lands.
        #[cfg(windows)]
        assert_eq!(write_place(&dotdot).unwrap(), real.join("y"));
        let err = check_within(&other, &p).unwrap_err();
        assert!(err.contains("is not written"), "{err}");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
