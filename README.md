# Qulight

[Website](https://qulight.dev/) · [Docs](https://qulight.dev/docs/) · [PyPI](https://pypi.org/project/qulight/) · [npm](https://www.npmjs.com/package/@qulight/cli) · [Releases](https://github.com/qualiloop/qulight/releases)

Follow a request from prompt to tool call to reply. Qulight is an open-source,
self-hosted trace viewer for LLM apps and coding agents. One Rust binary receives
OpenTelemetry data, stores it on your disk and serves the web UI, query API and
MCP server. Apache-2.0, no paid edition.

**15.1 MiB peak RAM** in our ingest comparison. **43.75 ms median search**
for a rare ID fragment across 10 million short traces in a separate test.
[Workloads and results](#benchmarks) · [First trace](docs/quickstart.md#2-send-a-free-sample-trace) · [Sample data](examples/sample-traces/)

![The Qulight web UI: the trace list, a trace as a span tree, its conversation, and cost per model and day](docs/images/qulight-ui.gif)

Qulight is at version 0.1. Settings, APIs and the storage format may still change between
releases.

## Quickstart

Qulight runs on your own computer or on a server. The quickest way: paste this into your
coding agent (Claude Code, Codex, Cursor or any other) in the folder of your AI project:

```text
Set up Qulight tracing in this project, following https://github.com/qualiloop/qulight/blob/main/skills/qulight-setup/SKILL.md
```

Install Qulight once per machine and connect each app to the same server.
Your agent can reuse a running server or ask to install and start one.
It checks storage first, then looks for a fresh trace from your app.
Ask it to report both results. [Setup and removal](docs/agents.md#let-your-coding-agent-set-it-up)

### Try it from the terminal

Pick either command to start the server, then open <http://127.0.0.1:4318/>.

| Package | Run without a global install |
| --- | --- |
| [`qulight` on PyPI](https://pypi.org/project/qulight/) | `uvx qulight serve` |
| [`@qulight/cli` on npm](https://www.npmjs.com/package/@qulight/cli) | `npx @qulight/cli serve` |

To install the CLI and tracing module in your Python environment, run
`python -m pip install qulight`, then `qulight serve`.

### Install it yourself

The installers below use the [latest GitHub release](https://github.com/qualiloop/qulight/releases).
If binaries are unavailable, [build from source](#build-from-source).

On Linux or macOS, install the binary and start the server.

```sh
curl -fsSL https://github.com/qualiloop/qulight/releases/latest/download/install.sh | sh
qulight serve
```

On Windows, install from PowerShell.

```powershell
irm https://github.com/qualiloop/qulight/releases/latest/download/install.ps1 | iex
```

Open a new terminal and run `qulight serve`. For containers, follow the
[Docker instructions](docs/install.md#container-image), including both project keys.

Open <http://127.0.0.1:4318/>. To explore the UI without a model account,
[load 128 sample traces](examples/sample-traces/) on a separate
port. The sample is an optional download.

### Connect an app

**A Python app.** Qulight includes adapters for OpenAI, Azure OpenAI, Anthropic,
Gemini, Bedrock, Ollama, LiteLLM, LangChain and LangGraph.

From your app directory, run `qulight init --install-python --write --check` to
copy the tracing module into your project and add missing settings to `.env`.
If you already installed `qulight` with pip in the app's environment, run
`qulight init --write --check` instead.

In a Python file next to `.env`, add these lines before importing your model client.

```python
from pathlib import Path
import qulight

env_path = Path(__file__).resolve().parent / ".env"
if not qulight.init(service_name="my-app", env_file=env_path) and qulight.stats()["last_error"]:
    print("Check your Qulight env file and QULIGHT_TRACE_ENDPOINT")
```

The bundled module captures prompts, replies and tool data by default. Set
`QULIGHT_TRACE_CONTENT=false` before starting your app for metadata only.
For a multi-step request, group the turn with `qulight.span` and wrap
untraced tools with `@qulight.tool`.

`--check` sends a synthetic span to test storage. Restart your app, run one
request and look for a **new trace under your service name**. Open it to
confirm the model calls and tools appear together. You can also
[verify a turn from the CLI](docs/agents.md) with a local fake model.
[Python tracing guide](sdk/python/README.md)

**An app with existing tracing.** Any OpenTelemetry exporter works. Set the endpoint and run your app as usual:

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

Keep your existing instrumentation. Run `qulight init` in the app directory to
inspect the recommended setup. See [supported SDKs and frameworks](docs/send-data.md).

**A coding agent.** Hooks capture prompt and tool content by default. Set
`QULIGHT_HOOK_CAPTURE_CONTENT=false` in the agent's environment to omit it.
The installer preserves existing hooks and makes a backup.

```sh
qulight hook install claude-code
```

Codex CLI, Gemini CLI, Cursor, GitHub Copilot, Cline and OpenCode work the same way
(`qulight hook --help`). To let the agent read its own traces, add the MCP server:
`claude mcp add qulight -- qulight mcp`.

The longer walk-through, with the OpenAI and Anthropic SDKs: [docs/quickstart.md](docs/quickstart.md).

## Benchmarks

### Searching 10 million traces

On 19 December 2026 we searched 30 sealed days of synthetic, single-span traces
on an AWS EC2 `c7i.xlarge`. Each of 30 eight-character ID fragments matched one
trace. One client sent HTTP requests with file caching available and no writes.
Qulight used the default compact index in build `f1c033b`.

| Measure | Result |
|---|---:|
| Median / p95 search time | 43.75 / 46.19 ms |
| Peak process RAM during those 30 queries | 35.96 MiB |
| Full data directory, including the index | 904.24 MiB |

Two searches after requesting cache eviction took 999 and 860 ms. A common
term (`error`, first 100 hits across five pages) took 8.97 s. Peak process RAM
across the wider query suite reached 188.12 MiB. These figures exclude the OS file cache.
[Search methodology](docs/benchmarks.md#text-search) · [Five backends](docs/compare.md#search-across-10-million-traces) · [Raw results and scripts](bench/compare/search/)

### Ingest footprint

Peak RAM under the same load, on one AWS EC2 `c7i.xlarge` (4 vCPUs, 8 GB), each tool run
three times with the same 100,003 spans at 500 a second (middle run shown, 15 and 16
December 2026, Qulight build 24c751f):

| | Peak RAM under load |
|---|---|
| **Qulight** | **15.1 MiB** |
| Jaeger 2.23, in memory | 825 MiB |
| Tempo 3.0, with Prometheus and Grafana | 909 MiB |
| Arize Phoenix 22 | 981 MiB |
| Langfuse v4 | 4,375 MiB |

In the same runs Qulight was a 4.0 MB image, ready in 0.4 s, used 4.3 MiB idle and 395
bytes of disk per span. Every tool's numbers, how we measured and where the others are
stronger: [docs/compare.md](docs/compare.md).

All data in these tests is synthetic. No model was called.
[More workloads and measurements](docs/benchmarks.md)

## What you get

- **Every AI source.** OTLP traces, logs and metrics over HTTP or gRPC. It reads the
  OpenTelemetry GenAI conventions (every version in use), OpenLLMetry, OpenInference, the
  Vercel AI SDK, Logfire, Pydantic AI and common agent frameworks. `qulight hook` and
  `qulight import` cover coding agents, live or from the session files they leave on disk.
- **A web UI** built into the binary: traces and sessions with filters and search, each
  trace as a span tree with its conversation, coding-agent sessions as turns, usage and
  cost per model, and a live view. See [docs/web-ui.md](docs/web-ui.md).
- **Your data, readable.** A query API with an OpenAPI document, export as JSON Lines,
  OTLP/JSON or Parquet, sessions as Markdown, the same reads on the command line and as MCP
  tools. See [docs/query-api.md](docs/query-api.md) and [docs/agents.md](docs/agents.md).
- **Small on disk by design.** Each message, system prompt and tool definition is stored
  once and referenced, so a long conversation does not store its history again on every
  turn. Days are sealed into compressed column files. See [docs/storage.md](docs/storage.md).
- **Safe writes.** A request is answered only after it is synced to disk, so what you sent
  can be read back at once.

![A trace of a coding agent as a conversation, in the dark theme](docs/images/qulight-conversation.png)

## Security

- Post-quantum TLS in and out, with any client that supports it. TLS on `qulight serve` is
  built in and optional (off by default; give it a certificate to turn it on), and the
  hook, import and S3 tiering connect with the same key exchange.
- Signed releases with an SBOM. Installers check SHA-256 and use `cosign` to verify
  the checksum signature or a signed-in GitHub CLI to verify build provenance.
  Without either, they warn and check only the checksum.
- With no settings it listens only on this machine. On any other address every request
  needs a per-project key.

See [docs/security.md](docs/security.md) and [docs/security/cryptography.md](docs/security/cryptography.md).
Report security problems as described in [SECURITY.md](SECURITY.md).

## Docs

- [Install](docs/install.md): install script, container image, systemd, building from source.
- [Deployment](docs/deployment.md): Docker, systemd, built-in TLS, a reverse proxy.
- [Configuration](docs/configuration.md): every setting.
- [Import from other tools](docs/import.md): past coding-agent sessions.

## Build from source

You need [rustup](https://rustup.rs); the toolchain version is pinned in
`rust-toolchain.toml`.

```sh
cargo build --release
./target/release/qulight serve
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## Licence

Apache-2.0. See [LICENSE](LICENSE).
