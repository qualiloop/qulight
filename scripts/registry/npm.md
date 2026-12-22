# Qulight

Trace LLM calls, tool use and agent sessions with a self-hosted OpenTelemetry server.
The web UI, CLI and MCP server run from one Rust binary.

```sh
npx @qulight/cli serve
```

Open <http://127.0.0.1:4318/>. Start the server in a dedicated directory or
use `--data-dir` to choose where it stores traces.

For a project install, run `npm install --save-dev @qulight/cli` and then
`npx qulight serve`. Use `npm update @qulight/cli` for upgrades. Keep
automatic binary replacement off for package-managed installs.

The CLI includes the native executable for your platform through an optional
dependency. Keep optional dependencies enabled. No install scripts or Rust
toolchain are needed. Supports Linux and macOS on x64 and arm64, and Windows on x64.

[Send a first trace](https://qulight.dev/docs/first-trace/) · [Documentation](https://github.com/qualiloop/qulight/tree/main/docs) · [Source](https://github.com/qualiloop/qulight)
