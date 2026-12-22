//! Hints for repeat setup. Inspect names and bounded local source files only.
//! Neither dependency metadata nor a matching line proves the program runs.
use super::Step;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.is_symlink())
}
fn children(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten().take(4096)
}

type PythonEnv = HashMap<String, String>;

fn python_packages(dir: &Path) -> Vec<PythonEnv> {
    let mut result = Vec::new();
    for root in children(dir)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            (name == "venv" || name == ".venv" || name.starts_with(".venv-")).then(|| e.path())
        })
        .take(12)
    {
        if !directory(&root) {
            continue;
        }
        for library in [root.join("Lib"), root.join("lib")] {
            if !directory(&library) {
                continue;
            }
            let mut paths = vec![library.join("site-packages")];
            for child in children(&library) {
                if child.file_name().to_string_lossy().starts_with("python")
                    && directory(&child.path())
                {
                    paths.push(child.path().join("site-packages"));
                }
            }
            for path in paths.iter().filter(|p| directory(p)) {
                let packages = children(path)
                    .filter_map(|e| {
                        let name = e.file_name().into_string().ok()?;
                        let (name, version) = name.strip_suffix(".dist-info")?.rsplit_once('-')?;
                        directory(&e.path()).then(|| {
                            (
                                name.to_ascii_lowercase().replace('_', "-"),
                                version.to_owned(),
                            )
                        })
                    })
                    .collect();
                result.push(packages);
            }
            if cfg!(windows) {
                break;
            }
        }
    }
    result
}

// Compare only the simple == and < constraints in our pip recipes. Let the
// project's resolver handle all transitive constraints and platform markers.
fn meets_pins(recipe: &crate::recipes::Recipe, env: &PythonEnv) -> bool {
    recipe.install.split_whitespace().skip(2).all(|spec| {
        let spec = spec.trim_matches('"');
        if let Some((name, pin)) = spec.split_once("==") {
            return env.get(name).is_some_and(|v| v == pin);
        }
        if let Some((name, limit)) = spec.split_once('<') {
            let pair = |v: &str| -> Option<(u32, u32)> {
                let mut parts = v.split('.');
                Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
            };
            return env
                .get(name)
                .and_then(|v| pair(v))
                .zip(pair(limit))
                .is_some_and(|(v, max)| v < max);
        }
        true
    })
}

fn node_installed(dir: &Path, name: &str) -> bool {
    let mut base = dir.join("node_modules");
    if !directory(&base) {
        return false;
    }
    for part in name.split('/') {
        base.push(part);
        if !directory(&base) {
            return false;
        }
    }
    fs::symlink_metadata(base.join("package.json")).is_ok_and(|m| m.is_file())
}

fn startup(id: &str) -> &'static str {
    match id {
        "python-qulight" => "qulight.init(",
        "python-openllmetry" => "Traceloop.init(",
        "python-openinference-llamaindex" => "LlamaIndexInstrumentor().instrument(",
        "python-openinference-openai-agents" => "OpenAIAgentsInstrumentor().instrument(",
        "python-logfire" => "logfire.instrument_pydantic_ai(",
        "python-strands" => "StrandsTelemetry().setup_otlp_exporter(",
        "node-vercel-ai" => "newNodeSDK(",
        "node-openllmetry" => "traceloop.initialize(",
        "go-otel" => "otel.SetTracerProvider(",
        _ => "",
    }
}

fn sources(dir: &Path, depth: u8, budget: &mut usize, paths: &mut Vec<PathBuf>) {
    for item in children(dir) {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let name = item.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.')
            || matches!(
                name,
                "venv"
                    | "node_modules"
                    | "tests"
                    | "test"
                    | "vendor"
                    | "target"
                    | "build"
                    | "dist"
                    | "__pycache__"
            )
        {
            continue;
        }
        let path = item.path();
        if depth > 0 && directory(&path) {
            sources(&path, depth - 1, budget, paths);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("py" | "js" | "ts" | "mjs" | "cjs" | "go")
        ) && fs::symlink_metadata(&path)
            .is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024)
        {
            paths.push(path);
        }
    }
}

// Only pip and npm recipes have a list of package specifications after "install".
fn packages(recipe: &crate::recipes::Recipe) -> impl Iterator<Item = &'static str> {
    recipe
        .install
        .strip_prefix("pip install ")
        .or_else(|| recipe.install.strip_prefix("npm install "))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|spec| spec.trim_matches('"').split(['<', '>', '=', '[']).next())
}

#[derive(Default)]
pub(super) struct Declarations(HashSet<(&'static str, &'static str)>);

impl Declarations {
    pub(super) fn observe(&mut self, language: &'static str, words: &[String]) {
        for recipe in crate::recipes::RECIPES
            .iter()
            .filter(|r| r.language == language)
        {
            for name in packages(recipe) {
                if words.iter().any(|word| word == name) {
                    self.0.insert((language, name));
                }
            }
        }
    }
}

fn local_versions<'a>(python: &'a [PythonEnv], package: &str) -> Vec<&'a str> {
    let mut versions: Vec<_> = python
        .iter()
        .filter_map(|env| env.get(package))
        .map(String::as_str)
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 48
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
        })
        .collect();
    versions.sort_unstable();
    versions.dedup();
    versions
}

pub(super) fn inspect(dir: &Path, steps: &[Step], declared: &Declarations) -> Vec<Value> {
    if steps.is_empty() {
        return vec![];
    }
    let python = python_packages(dir);
    let mut paths = Vec::new();
    let mut budget = 600;
    sources(dir, 2, &mut budget, &mut paths);
    let mut seen = HashSet::new();
    for path in paths.into_iter().take(100) {
        let Ok(code) = fs::read_to_string(path) else {
            continue;
        };
        for line in code
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with(['#', '/', '*']))
        {
            let compact = line.split_whitespace().collect::<String>();
            for step in steps {
                let needle = startup(step.recipe.id);
                if !needle.is_empty() && compact.contains(needle) {
                    seen.insert(step.recipe.id);
                }
            }
        }
    }
    steps
        .iter()
        .map(|step| {
            let names: Vec<_> = packages(step.recipe).collect();
            let mut local = python
                .iter()
                .filter(|env| names.iter().all(|p| env.contains_key(*p)))
                .peekable();
            let status = if step.recipe.id == "python-qulight" {
                "not_required"
            } else if step.language == "python" && !names.is_empty() && local.peek().is_some() {
                if local.any(|env| meets_pins(step.recipe, env)) {
                    "installed"
                } else {
                    "conflict"
                }
            } else if step.language == "node"
                && !names.is_empty()
                && names.iter().all(|p| node_installed(dir, p))
            {
                "installed"
            } else if !names.is_empty()
                && names
                    .iter()
                    .all(|p| declared.0.contains(&(step.language, *p)))
            {
                "declared"
            } else {
                "unknown"
            };
            let startup = if seen.contains(step.recipe.id) {
                "detected"
            } else {
                "unknown"
            };
            let mut sdks = serde_json::Map::new();
            if step.recipe.id == "python-qulight" {
                for &sdk in &step.sdks {
                    let package = match sdk {
                        "langchain" => "langchain-core",
                        "gemini" => "google-genai",
                        "bedrock" => "boto3",
                        name => name,
                    };
                    let local = local_versions(&python, package);
                    if !local.is_empty() {
                        sdks.insert(sdk.to_owned(), json!(local));
                    }
                }
            }
            let otel = if step.language == "python" {
                local_versions(&python, "opentelemetry-api")
            } else {
                Vec::new()
            };
            let mut state =
                json!({"packages":status,"startup":startup,"opentelemetry_api_versions":otel});
            if !sdks.is_empty() {
                state["sdk_versions"] = Value::Object(sdks);
            }
            state
        })
        .collect()
}
