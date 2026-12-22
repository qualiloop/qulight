//! The Qulight Observability docs site generator.
//!
//! - [`site`] builds a static site from `docs/`: plain HTML and CSS, a small search script
//!   with a prebuilt index, nothing loaded from other hosts.
//! - [`config_doc`] generates `docs/configuration.md` from the settings tables in the code.
//! - [`generated`] keeps the command table and the setup recipes in the docs current.
//! - [`openapi`] generates the API reference from `docs/openapi.json`.
//! - [`snippets`] runs the code blocks marked `test` against a built binary, with model
//!   calls answered by [`fake_model`].

pub mod config_doc;
pub mod fake_model;
pub mod generated;
pub mod markdown;
pub mod openapi;
pub mod site;
pub mod snippets;

/// The repository, for source links.
pub const REPO_URL: &str = "https://github.com/qualiloop/qulight";

/// The repository root (two folders above this crate).
#[must_use]
pub fn repo_root() -> std::path::PathBuf {
    let raw = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = raw.canonicalize().unwrap_or(raw);
    // Windows: drop the `\\?\` prefix canonicalize adds, which other programs do not take.
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(plain) => std::path::PathBuf::from(plain),
        None => path,
    }
}
