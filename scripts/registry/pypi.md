# Qulight

Trace LLM calls, tool use and agent sessions with a self-hosted OpenTelemetry server.
Each wheel includes the native Qulight CLI, web UI and MCP server, plus the
standard-library Python tracing module. No Rust compiler or extra exporter is required.

```sh
python -m pip install qulight
qulight serve
```

Open <http://127.0.0.1:4318/>. Choose a dedicated directory for the server
or pass `--data-dir`. To try the CLI in isolation, run `uvx qulight serve`.

## Send a test trace

In a second terminal, use the Python environment where you installed the package.

```python
import qulight

qulight.init(service_name="example", endpoint="http://127.0.0.1:4318")
with qulight.span("example.turn"):
    print("Hello from Qulight")
qulight.flush()
```

The module can capture prompts, replies and tool data. To omit content, pass
`capture_content=False` to `init`. If your app already has a standalone
`qulight.py`, Python may load that copy first. Keep one copy on the import path.

For upgrades use `python -m pip install --upgrade qulight`. Leave automatic
binary replacement off for package-managed installs. The package version follows
the CLI release. The bundled tracing module has its own instrumentation version.

[Python guide](https://github.com/qualiloop/qulight/tree/main/sdk/python) · [Documentation](https://qulight.dev/docs/) · [Source](https://github.com/qualiloop/qulight)
