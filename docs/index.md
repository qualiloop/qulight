# Qulight Observability

Qulight Observability is an open source tracing tool for LLM calls and AI agents. It is one
small binary: it takes in OpenTelemetry data (traces, logs and metrics over OTLP) from LLM
SDKs, agent frameworks and coding agents, stores it compactly on disk, and lets you read it
through a web UI, a query API and exports in standard formats. Apache-2.0, no paid edition.

These pages describe Qulight 0.1. Settings, APIs and the storage format may
change between releases.

## Start here

- [Quickstart](quickstart.md): one command to a running server, then data from the OpenAI
  and Anthropic SDKs, from raw OpenTelemetry GenAI spans and from a coding agent.
- [Install](install.md): install script, container image, systemd service, build from source.
- [Send data](send-data.md): setup for SDKs, frameworks, the OpenTelemetry Collector and
  coding agents.
- [For agents](agents.md): `qulight init` sets up tracing for a project, the read commands
  and the MCP server (`qulight mcp`) let a coding agent read traces.
- [Deployment](deployment.md): Docker, systemd, built-in post-quantum TLS, and a reverse
  proxy with keys required.

## Reference

- [Configuration](configuration.md): every setting of `qulight serve`, `qulight hook` and
  `qulight import`, generated from the code.
- [Query and export](query-api.md) and the [API reference](api.md), a page the docs site
  makes from [openapi.json](openapi.json).
- [Deleting data](delete.md): by trace, session, user or time, gone from disk within the
  hour, with an audit log.
- [Web UI](web-ui.md), [import from other tools](import.md).
- [Storage design](storage.md), [security](security.md), [cryptography](security/cryptography.md).
- [Benchmarks](benchmarks.md): memory, disk and query times, measured on an AWS server.
- [Comparisons](compare.md): Qulight next to Langfuse, Arize Phoenix, Jaeger, Tempo and
  other tools, measured on one machine with the same load, and where each is stronger.

## About these docs

Each code block says whether it runs in CI. "Tested in CI" blocks run in the docs workflow
against a freshly built `qulight` binary; SDK calls go to a local stand-in server that
answers with fixed, synthetic replies, so no API key is used and nothing is spent. "Not run
in CI" blocks (install scripts, proxy configs, other tools' settings) are not checked by us.

The site is built by `crates/qulight-docs` from the Markdown files in `docs/`: plain HTML,
one style sheet, a small search script and a prebuilt search index. It loads nothing from
other hosts and works offline.

```sh
cargo run -p qulight-docs -- build             # into target/site
cargo build -p qulight
cargo run -p qulight-docs -- test --bin target/debug/qulight
```
