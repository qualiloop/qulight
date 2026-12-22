**Recipes with external dependencies only**

Use the project's package manager. Never create a venv over an existing path.
Test the app and pinned packages in a new disposable environment first. For
pip, run `python -m pip install --dry-run ...` and `python -m pip check`.
Respect OpenTelemetry bounds and review transitive downgrades. Prefer optional
dependencies. Use the app's configuration loader when needed.

For Python OpenLLMetry on Windows, first run
`python -c "import ssl; ssl.create_default_context()"`. Test aiohttp,
Traceloop and the model SDK imports. If they fail, stop that install.
Preserve TLS verification. Offer the bundled recipe or a separately tested
interpreter in a fresh environment. Traceloop 0.63.1's `telemetry_enabled`
flag has no verified effect. `TRACELOOP_METRICS_ENABLED=false` disables metrics.
