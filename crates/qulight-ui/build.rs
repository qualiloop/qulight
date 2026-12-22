//! Builds the asset table of the web UI: each file in `assets/` gets a content hash in its
//! name (so it can be cached for good), `index.html` is rewritten to point at the hashed
//! names, comment lines and indentation are left out, and every file is gzipped once here so
//! the server sends the bytes as they are.
//! No Node, no npm: the assets are hand-written and this is the whole build.

#![allow(clippy::expect_used, reason = "a build script fails loudly")]
#![allow(clippy::panic, reason = "a build script fails loudly")]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::{env, fs};

#[path = "src/strip.rs"]
mod strip;
use strip::strip;

/// Files served under `/assets/` with a hashed name, and their media types.
const HASHED: &[(&str, &str)] = &[
    ("app.js", "text/javascript; charset=utf-8"),
    ("app.css", "text/css; charset=utf-8"),
    ("icon.svg", "image/svg+xml"),
];

fn gzip(data: &[u8]) -> Vec<u8> {
    // No file name and a zero time in the header, so the output depends on the input only.
    let mut enc = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::best());
    enc.write_all(data).expect("gzip");
    enc.finish().expect("gzip")
}

fn main() {
    let dir = Path::new("assets");
    println!("cargo:rerun-if-changed=assets");
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let out = Path::new(&out_dir);
    let mut table = String::from("&[\n");
    let mut html = fs::read_to_string(dir.join("index.html")).expect("assets/index.html");
    for (file, media) in HASHED {
        println!("cargo:rerun-if-changed=assets/{file}");
        let text =
            fs::read_to_string(dir.join(file)).unwrap_or_else(|e| panic!("assets/{file}: {e}"));
        let data = strip(file, &text).into_bytes();
        let hash = blake3::hash(&data).to_hex();
        let (stem, ext) = file.rsplit_once('.').expect("extension");
        let name = format!("{stem}.{}.{ext}", &hash[..12]);
        let placeholder = format!("{{{{{file}}}}}");
        assert!(
            html.contains(&placeholder),
            "index.html does not use {placeholder}"
        );
        html = html.replace(&placeholder, &format!("/assets/{name}"));
        let gz = gzip(&data);
        let gz_name = format!("{name}.gz");
        fs::write(out.join(&gz_name), &gz).expect("write");
        let _ = writeln!(
            table,
            "    Asset {{ path: \"/assets/{name}\", media: \"{media}\", gz: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{gz_name}\")), size: {}, etag: \"\\\"{}\\\"\", immutable: true }},",
            data.len(),
            &hash[..16],
        );
    }
    assert!(
        !html.contains("{{"),
        "index.html has a placeholder for a file that is not in assets/"
    );
    println!("cargo:rerun-if-changed=assets/index.html");
    let hash = blake3::hash(html.as_bytes()).to_hex();
    fs::write(out.join("index.html.gz"), gzip(html.as_bytes())).expect("write");
    let _ = writeln!(
        table,
        "    Asset {{ path: \"/\", media: \"text/html; charset=utf-8\", gz: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/index.html.gz\")), size: {}, etag: \"\\\"{}\\\"\", immutable: false }},",
        html.len(),
        &hash[..16],
    );
    table.push(']');
    fs::write(out.join("assets.rs"), table).expect("write");
}
