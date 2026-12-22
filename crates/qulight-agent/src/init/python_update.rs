//! Upgrade only byte-for-byte known SDK copies. Never execute the installed code.
use super::{Failure, Output, PYTHON, Path, json};
use ring::digest::{SHA256, digest};
use std::io::Write;

// Bundled files at 6038274, da4d673, 3dc6602 and 9a2cc1c.
const PREVIOUS: &[&str] = &[
    "e98de4acdeefde666e77f8e9b0c2d369a8e083b04a63f09b35d61f458901d56d",
    "e2cd064b29ca658c42a06d1a877c39aab8ba0890d56415a4063a8dd481f8befc",
    "57972940253cc031330e4af0004f7248f3d9483194cc2dae17bf437a96d4a6da",
    "ddc31564588b612a8842be150c489e3c5831dfc2a4ebddd1cb17616d196f9109",
];

pub(super) fn known(content: &[u8]) -> bool {
    let hash = digest(&SHA256, content);
    PREVIOUS.iter().any(|hex| {
        hash.as_ref()
            .iter()
            .zip(hex.as_bytes().as_chunks::<2>().0)
            .all(|(&byte, pair)| {
                std::str::from_utf8(pair)
                    .ok()
                    .and_then(|p| u8::from_str_radix(p, 16).ok())
                    == Some(byte)
            })
    })
}

fn checked(path: &Path) -> Result<Vec<u8>, Failure> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() <= 512 * 1024)
        && let Ok(bytes) = std::fs::read(path)
        && (bytes == PYTHON || known(&bytes))
    {
        return Ok(bytes);
    }
    Err(Failure::failed(format!(
        "{} is missing, linked, modified or unrecognized. Review it manually. Nothing was replaced.",
        path.display()
    )))
}

fn replace(path: &Path, expected: Option<&[u8]>, content: &[u8]) -> Result<(), Failure> {
    let fail = |e: std::io::Error| Failure::failed(format!("{}: {e}", path.display()));
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new("."))).map_err(fail)?;
    tmp.write_all(content).map_err(fail)?;
    tmp.as_file().sync_all().map_err(fail)?;
    if let Some(expected) = expected {
        if checked(path)? != expected {
            return Err(Failure::failed("Module changed during update. Try again."));
        }
        tmp.persist(path).map_err(|e| fail(e.error))?;
    } else {
        tmp.persist_noclobber(path).map_err(|e| fail(e.error))?;
    }
    Ok(())
}

pub(super) fn change(dir: &Path, rollback: bool) -> Result<Output, Failure> {
    let path = dir.join("qulight.py");
    let backup = dir.join(".qulight.py.previous");
    let old = checked(&path)?;
    let (changed, message) = if rollback {
        let saved = checked(&backup)?;
        if old != PYTHON || saved == PYTHON {
            return Err(Failure::usage(
                "Rollback requires the current bundled module and a recognized earlier backup.",
            ));
        }
        replace(&path, Some(&old), &saved)?;
        (
            true,
            "Restored qulight.py. Restart the application to load it.",
        )
    } else if old == PYTHON {
        (false, "The bundled qulight.py is already installed.")
    } else {
        let previous = if backup
            .try_exists()
            .map_err(|e| Failure::failed(e.to_string()))?
        {
            Some(checked(&backup)?)
        } else {
            None
        };
        replace(&backup, previous.as_deref(), &old)?;
        replace(&path, Some(&old), PYTHON)?;
        (
            true,
            "Updated qulight.py. Restart the app and verify a turn. Undo with qulight init --rollback-python.",
        )
    };
    Ok(Output::local(
        format!("{message}\n"),
        json!({"python_module":{"path":path, "backup":backup, "written":changed, "rollback":rollback},"message":message}),
    ))
}
