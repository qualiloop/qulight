//! Finds the language, the LLM SDKs and any tracing library already in use from a project's
//! dependency files: `pyproject.toml`, `requirements*.txt`, `Pipfile`, `setup.py`,
//! `package.json`, `go.mod`, `pom.xml`, `build.gradle` and `build.gradle.kts`. Only names of
//! dependencies are read; nothing is run.

use std::path::Path;

/// SDK id and name, for every SDK a recipe can cover.
pub const SDKS: &[(&str, &str)] = &[
    ("openai", "OpenAI SDK"),
    ("anthropic", "Anthropic SDK"),
    ("langchain", "LangChain"),
    ("langgraph", "LangGraph"),
    ("llamaindex", "LlamaIndex"),
    ("bedrock", "Amazon Bedrock (boto3)"),
    ("strands", "Strands Agents"),
    ("gemini", "Google Gen AI SDK (Gemini)"),
    ("gemini-legacy", "Legacy google-generativeai"),
    ("mistral", "Mistral SDK"),
    ("litellm", "LiteLLM"),
    ("ollama", "Ollama Python library"),
    ("pydantic-ai", "Pydantic AI"),
    ("openai-agents", "OpenAI Agents SDK"),
    ("vercel-ai", "Vercel AI SDK"),
    ("spring-ai", "Spring AI"),
];

/// The name of an SDK id.
#[must_use]
pub fn sdk_name(id: &str) -> &str {
    SDKS.iter().find(|s| s.0 == id).map_or(id, |s| s.1)
}

/// (language, dependency name, SDK id). Names are compared lowercased, with `_` read as `-`.
const PACKAGES: &[(&str, &str, &str)] = &[
    ("python", "openai", "openai"),
    ("python", "anthropic", "anthropic"),
    ("python", "langchain", "langchain"),
    ("python", "langchain-core", "langchain"),
    ("python", "langchain-openai", "langchain"),
    ("python", "langchain-anthropic", "langchain"),
    ("python", "langchain-aws", "langchain"),
    ("python", "langchain-google-genai", "langchain"),
    ("python", "langchain-ollama", "langchain"),
    ("python", "langgraph", "langgraph"),
    ("python", "llama-index", "llamaindex"),
    ("python", "llama-index-core", "llamaindex"),
    ("python", "llama-index-llms-ollama", "llamaindex"),
    ("python", "boto3", "bedrock"),
    ("python", "strands-agents", "strands"),
    ("python", "google-genai", "gemini"),
    ("python", "google-generativeai", "gemini-legacy"),
    ("python", "mistralai", "mistral"),
    ("python", "litellm", "litellm"),
    ("python", "ollama", "ollama"),
    ("python", "pydantic-ai", "pydantic-ai"),
    ("python", "pydantic-ai-slim", "pydantic-ai"),
    ("python", "openai-agents", "openai-agents"),
    ("node", "openai", "openai"),
    ("node", "@anthropic-ai/sdk", "anthropic"),
    ("node", "ai", "vercel-ai"),
    ("node", "langchain", "langchain"),
    ("node", "@langchain/core", "langchain"),
    ("node", "@langchain/langgraph", "langchain"),
    ("node", "llamaindex", "llamaindex"),
    ("go", "github.com/openai/openai-go", "openai"),
    ("go", "github.com/sashabaranov/go-openai", "openai"),
    ("go", "github.com/anthropics/anthropic-sdk-go", "anthropic"),
    ("go", "github.com/tmc/langchaingo", "langchain"),
    ("go", "google.golang.org/genai", "gemini"),
    ("java", "openai-java", "openai"),
    ("java", "anthropic-java", "anthropic"),
    ("java", "langchain4j", "langchain"),
    ("java", "langchain4j-open-ai", "langchain"),
    ("java", "spring-ai-core", "spring-ai"),
    ("java", "spring-ai-openai", "spring-ai"),
    ("java", "spring-ai-starter-model-openai", "spring-ai"),
];

/// Tracing libraries: (language, dependency name). Finding one means tracing may already be
/// set up; the plan says so.
const TRACING: &[(&str, &str)] = &[
    ("python", "traceloop-sdk"),
    ("python", "opentelemetry-instrumentation-openai-v2"),
    ("python", "opentelemetry-instrumentation-openai"),
    ("python", "opentelemetry-instrumentation-anthropic"),
    ("python", "opentelemetry-instrumentation-ollama"),
    ("python", "openinference-instrumentation-openai"),
    ("python", "openinference-instrumentation-anthropic"),
    ("python", "openinference-instrumentation-langchain"),
    ("python", "openinference-instrumentation-llama-index"),
    ("python", "logfire"),
    ("python", "opentelemetry-sdk"),
    ("node", "@traceloop/node-server-sdk"),
    ("node", "@opentelemetry/sdk-node"),
    ("node", "@ai-sdk/otel"),
    ("node", "@vercel/otel"),
    ("go", "go.opentelemetry.io/otel/sdk"),
    ("java", "opentelemetry-sdk"),
];

/// What was found for one language.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Found {
    /// `python`, `node`, `go` or `java`.
    pub language: &'static str,
    /// Dependency files read, relative to the project folder.
    pub files: Vec<String>,
    /// SDK ids, in [`SDKS`] order.
    pub sdks: Vec<&'static str>,
    /// Tracing libraries already listed.
    pub tracing: Vec<&'static str>,
}

/// Files per language. A `requirements*.txt` pattern is matched by prefix and suffix.
const FILES: &[(&str, &str)] = &[
    ("python", "pyproject.toml"),
    ("python", "requirements*.txt"),
    ("python", "Pipfile"),
    ("python", "setup.py"),
    ("python", "setup.cfg"),
    ("node", "package.json"),
    ("go", "go.mod"),
    ("java", "pom.xml"),
    ("java", "build.gradle"),
    ("java", "build.gradle.kts"),
];

/// Largest dependency file read; larger ones are skipped.
const MAX_FILE: u64 = 2 * 1024 * 1024;

fn normal(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('_', "-")
}

/// Dependency names in a file: words made of letters, digits and `.-_/@`, cut at a
/// version, extras or marker, outside `#` and `//` comments. `package.json` is read as JSON (its dependency maps).
fn names(file: &str, text: &str) -> Vec<String> {
    if file == "package.json" {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for key in [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ] {
            if let Some(map) = v[key].as_object() {
                out.extend(map.keys().map(|k| normal(k)));
            }
        }
        return out;
    }
    let mut out = Vec::new();
    for line in text.lines() {
        // Comments name packages that are not used.
        let line = line.split('#').next().unwrap_or_default();
        let line = line.split("//").next().unwrap_or_default();
        out.extend(
            line.split(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/' | '@'))
            })
            .filter(|w| !w.is_empty())
            .map(normal),
        );
    }
    out
}

fn file_matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        Some((pre, post)) => name.starts_with(pre) && name.ends_with(post),
        None => pattern == name,
    }
}

/// Find nested projects without traversing symlinks, environments, build outputs or
/// an unbounded monorepo. Only return suggestions. Never change a nested project.
pub(crate) fn candidates(root: &Path) -> Vec<String> {
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0)]);
    let mut result = Vec::new();
    let mut remaining = 2500;
    while let Some((dir, depth)) = queue.pop_front() {
        if remaining == 0 || result.len() >= 20 {
            break;
        }
        let mut files = false;
        for entry in std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .take(remaining)
        {
            remaining -= 1;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || name.chars().any(char::is_control) {
                continue;
            }
            let Ok(t) = entry.file_type() else {
                continue;
            };
            if t.is_file() && FILES.iter().any(|(_, pat)| file_matches(pat, &name)) {
                files = true;
            }
            if depth < 3
                && t.is_dir()
                && !matches!(
                    name.as_str(),
                    "node_modules"
                        | "venv"
                        | "vendor"
                        | "target"
                        | "build"
                        | "dist"
                        | "__pycache__"
                        | "data"
                        | "site-packages"
                )
            {
                let path = entry.path();
                if path.join("pyvenv.cfg").exists() {
                    continue;
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt as _;
                    if entry
                        .metadata()
                        .map_or(true, |m| m.file_attributes() & 0x400 != 0)
                    {
                        continue;
                    }
                }
                queue.push_back((path, depth + 1));
            }
        }
        if depth > 0
            && files
            && detect(&dir).iter().any(|f| !f.sdks.is_empty())
            && let Ok(name) = dir.strip_prefix(root)
        {
            result.push(name.to_string_lossy().replace('\\', "/"));
        }
    }
    result.sort();
    result
}

/// Reads the dependency files at the top of `dir`.
#[must_use]
pub fn detect(dir: &Path) -> Vec<Found> {
    inspect(dir, |_, _| {})
}

/// Reuse the same manifest pass to check the recipe's package names.
pub(crate) fn inspect(dir: &Path, mut visit: impl FnMut(&'static str, &[String])) -> Vec<Found> {
    let mut entries: Vec<String> = std::fs::read_dir(dir).map_or_default(|rd| {
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
    });
    entries.sort();
    let mut found: Vec<Found> = Vec::new();
    for (language, pattern) in FILES {
        for name in entries.iter().filter(|n| file_matches(pattern, n)) {
            let path = dir.join(name);
            if std::fs::metadata(&path).map_or(true, |m| m.len() > MAX_FILE) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let words = names(name, &text);
            visit(language, &words);
            let at = if let Some(i) = found.iter().position(|f| f.language == *language) {
                i
            } else {
                found.push(Found {
                    language,
                    ..Found::default()
                });
                found.len() - 1
            };
            let f = &mut found[at];
            f.files.push(name.clone());
            for (lang, package, sdk) in PACKAGES {
                if lang == language && words.iter().any(|w| w == package) && !f.sdks.contains(sdk) {
                    f.sdks.push(sdk);
                }
            }
            for (lang, package) in TRACING {
                if lang == language
                    && words.iter().any(|w| w == package)
                    && !f.tracing.contains(package)
                {
                    f.tracing.push(package);
                }
            }
        }
    }
    for f in &mut found {
        f.sdks.sort_by_key(|s| {
            SDKS.iter()
                .position(|(id, _)| id == s)
                .unwrap_or(usize::MAX)
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_python_and_node_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("requirements-dev.txt"),
            "openai>=1.0\nLangChain_OpenAI==1.8 ; python_version>'3.9'\n# anthropic is not used\nllama-index-core[extra]~=0.14\ntraceloop-sdk\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"openai-demo","dependencies":{"ai":"^7","@anthropic-ai/sdk":"1"},"devDependencies":{"@opentelemetry/sdk-node":"0.3"}}"#,
        )
        .unwrap();
        let found = detect(tmp.path());
        assert_eq!(found.len(), 2, "{found:?}");
        let py = &found[0];
        assert_eq!(py.language, "python");
        assert_eq!(py.files, ["requirements-dev.txt"]);
        assert_eq!(py.sdks, ["openai", "langchain", "llamaindex"]);
        assert_eq!(py.tracing, ["traceloop-sdk"]);
        let node = &found[1];
        assert_eq!(node.sdks, ["anthropic", "vercel-ai"]);
        assert_eq!(node.tracing, ["@opentelemetry/sdk-node"]);
    }

    #[test]
    fn reads_go_and_java() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("go.mod"),
            "module x\n\nrequire (\n\tgithub.com/openai/openai-go v1.2.0\n)\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("build.gradle.kts"),
            "dependencies { implementation(\"dev.langchain4j:langchain4j-open-ai:1.0\") }\n",
        )
        .unwrap();
        let found = detect(tmp.path());
        assert_eq!(found[0].language, "go");
        assert_eq!(found[0].sdks, ["openai"]);
        assert_eq!(found[1].language, "java");
        assert_eq!(found[1].sdks, ["langchain"]);
    }

    #[test]
    fn reads_ollama_packages() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[project]\ndependencies = [\"ollama>=0.6\", \"langchain-ollama\", \"llama-index-llms-ollama\"]\n",
        )
        .unwrap();
        let found = detect(tmp.path());
        assert_eq!(found[0].sdks, ["langchain", "llamaindex", "ollama"]);
    }

    #[test]
    fn empty_folder_finds_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(detect(tmp.path()).is_empty(), "not empty");
        assert!(detect(&tmp.path().join("missing")).is_empty(), "not empty");
    }
}
