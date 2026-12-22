# Qulight for Python

Trace your Python app without installing an exporter. The CLI
includes [one Python 3.9+ file](qulight.py). It uses only the standard library and
your existing model clients. It sends OTLP/HTTP JSON directly to your configured
trace destination. It does not change the model endpoint or send usage analytics.

## First request

Start Qulight once with `qulight serve` in a separate data directory. In the app
folder, preview the plan, confirm that `.env` is ignored and check for an existing
package named `qulight`. Keep the interpreter and launcher that already work.

```sh
qulight init
qulight init --install-python --write --check
```

The CLI creates `qulight.py` on the import path if run from the app directory,
keeps identical copies and refuses to replace a different file. The CLI never
runs pip. Include the file when packaging or deploying the app. With a src layout
you can place it in the source directory on the import path. Keep one copy.
Initialize before importing provider functions, using your service name.
References copied with `from ... import ...` before initialization may bypass tracing.

```python
import logging
from pathlib import Path
import qulight

env_path = Path(qulight.__file__).resolve().parent / ".env"
if not qulight.init(service_name="assistant", env_file=env_path):
    reason = qulight.stats().get("last_error")
    if reason:
        logging.getLogger(__name__).warning("Qulight tracing inactive (%s)", reason)
```

This finds the env file beside `qulight.py` from any launch directory. Adjust
the path if you keep it elsewhere. Intentional disablement leaves `last_error`
empty. With a custom settings loader, pass the resolved values
directly, for example `qulight.init("assistant", endpoint=settings.trace_url)`.
If the app should run untraced without a configured URL, pass
`enabled=bool(settings.trace_url)` too.

Run the usual startup command and exercise a request. Check the dashboard at
`server.ui_url` from `qulight init --json`. A storage check uses a synthetic
service. [Verify the application trace separately](../../docs/agents.md).
A short script can call `qulight.flush()` before exiting. It returns false if
the wait expired or the exporter has lost spans since initialization.

To upgrade an unchanged bundled copy run `qulight init --update-python`.
Restart the app and check a turn. The CLI verifies the old and new copies and
keeps a local backup for `qulight init --rollback-python`. It refuses modified
or unknown files. Keep the backup out of version control.

## Requests and tools

Wrap the entire turn so every model call and tool belongs to one trace.
Keep streaming iteration inside the span. Use the app's opaque conversation ID
as `session_id` across turns. Omit it if the app has no such ID. Skip decorators
for tools the framework already traces.

```python
@qulight.tool
def lookup(code):
    return {"status": "ready", "code": code}

with qulight.span("turn", agent="assistant", session_id="demo", route="/chat") as turn:
    turn.input("Check the job")
    result = lookup("job-42")
    # A model call here belongs to the same trace.
    turn.output(result)
```

Use `@qulight.trace` on an agent function or `@qulight.tool(capture=False)`
to record a tool's execution without its arguments or return value. Both support
sync and async functions and generators. Yielded items are passed through without
being collected. Use `with qulight.suppress_tracing():` around calls to omit.
Async tasks inherit the current context. For a trusted process boundary pass
`qulight.traceparent()` as a W3C header and supply it to `span(parent=...)` on
the other end. The SDK never adds headers to model requests.

Use a stable route template without query strings or personal identifiers.
Inside a decorated tool `qulight.current_span()` returns the active span, or
`None` when inactive. For example, if a tool returns a failed result instead
of raising, mark it explicitly.

```python
active = qulight.current_span()
if active:
    active.set_attribute("cache.hit", cached)
    if failed:
        active.error("tool_failed")
```

In metadata-only mode, custom attributes are omitted except a boolean
`cache.hit`. Never use it for user data. The client records exception
types and a limited set of safe summaries such as HTTP status or timeout.
Raw exception messages can contain keys or prompts and are excluded.
Use `active.error(exc, code="tool_failed")` to keep both the exception type
and a safe category. The accepted codes are `budget_exceeded`, `not_configured`,
`tool_failed`, `timeout`, `rate_limited` and `unavailable`. Unknown strings
become a generic error. HTTP status can come from the exception or its response.

The `qulight` logger warns when export fails and when delivery recovers.
Check `qulight.stats()` for cumulative drops and the last error. Recovery
does not replay lost spans. Leave the endpoint unset for ordinary tests and
start tracing only when the application's settings explicitly enable it.
For OpenAI and Anthropic clients that expose the retry scheduler, retry events
show the planned delays within the same logical call.

OpenAI-compatible requests record the host without credentials, port, path
or query. Recognized Azure and Bedrock hosts select the corresponding provider.
For a gateway use `provider_overrides={"gateway.example": "aws.bedrock"}`
in `qulight.init`. Set it only when all calls to that host use the same
provider. A custom price entry for the host or provider can supply its rates.
The dashboard labels computed costs as estimates and shows the table and
applicable input, output and cache rates saved at ingestion.

To group HTTP requests in FastAPI or Starlette, add the optional middleware once
during app creation. It records status and the route template when available.
It skips raw URLs, request bodies and headers. Only enable `trust_parent=True`
behind a trusted caller that controls incoming trace IDs and sampling.

```python
app.add_middleware(qulight.ASGI)
```

For a model library without automatic support, pass `providers=()` to `init`
and wrap its calls. Record actual usage reported by the provider. Input totals
include cache tokens. Output totals include reasoning tokens.

```python
with qulight.span("generate", kind="llm", provider="local", model="example") as call:
    call.input(prompt)
    response = generate(prompt)
    call.output(response.text)
    call.usage(input_tokens=response.input_tokens, output_tokens=response.output_tokens)
```

## Controls

Explicit arguments win over process variables, then values from `env_file`.
Only the names below are read. Simple single-line assignments and quoted values
work. Shell expansions are never evaluated. The module never updates the process
environment. An explicitly requested file needs a configured endpoint there,
in the environment or in the call. Invalid configuration disables tracing and
`init` returns false. Use a separate small file for settings over 128 Ki characters.

| Variable | Argument | Default |
|---|---|---|
| `QULIGHT_TRACE_ENDPOINT` | `endpoint` | `http://127.0.0.1:4318` when no file is requested. Use HTTPS for remote destinations. |
| `QULIGHT_TRACE_HEADERS` | `api_key` | None. In the environment use `x-api-key=<ingest key>`. Pass just the key in code. |
| `QULIGHT_TRACE_SERVICE` | `service_name` | `python` |
| `QULIGHT_TRACE_CONTENT` | `capture_content` | `true` |
| `QULIGHT_TRACE_ENABLED` | `enabled` | `true` |
| `QULIGHT_TRACE_SAMPLE_RATE` | `sample_rate` | `1` for every new trace. Set `0.1` for about one in ten. |

Content can contain prompts, responses, system instructions, tool definitions,
arguments and results. Named secret fields and common media fields are filtered
on a best-effort basis. Text and serialized JSON strings can still contain
secrets. Use `QULIGHT_TRACE_CONTENT=false` to omit messages, tool data and custom
attributes. Keep names, identifiers, model names and route templates free of
sensitive data. These metadata, usage, timing and error classes remain visible.
Restart after changing settings. Existing traces are unaffected.

## Coverage and delivery

By default the module observes supported SDK imports and wraps their methods
in memory. It does not import an unused SDK. `qulight.stats()["instrumented"]`
lists attached adapters after import. Restrict tracing with
`providers=("gemini", "bedrock")`, for example. Set `providers=()` for manual
spans only. Avoid installing another exporter for the same operation.

| Adapter | Exercised Python client | Coverage with local model fixtures |
|---|---|---|
| `openai` | OpenAI 2.15.0 and 3.66.0 | Chat Completions and Responses, sync, async and streaming |
| `azure` | OpenAI 3.74.1 | AzureOpenAI and AsyncAzureOpenAI Chat Completions, including sync streaming. The OpenAI adapter also handles these clients. |
| `anthropic` | Anthropic 0.79.0 and 2.19.0 | Messages, sync, async and streaming |
| `gemini` | google-genai 3.12.0 | Generate content, sync, async and streaming. The legacy google-generativeai package uses a separate recipe. |
| `bedrock` | boto3 1.44.22 | Converse and ConverseStream, plus Claude-style InvokeModel bodies. Read the response or consume the event stream. Custom model schemas may have missing content or usage. |
| `ollama` | ollama 0.6.5 | Chat and generate, sync, async and streaming |
| `litellm` | litellm 1.114.2 | completion and acompletion over an OpenAI-compatible endpoint, including streams |
| `langchain` | langchain-core 1.9.6 | Chat model invoke, ainvoke, stream and astream. Tool run and arun. |
| `langgraph` | langgraph 1.3.5 | Graph execution, tool calls and nested agents. Enables LangChain instrumentation too. |

A framework call wraps its model client once. An agent that makes several model
calls gets several child spans. Direct OpenAI-compatible requests through the
OpenAI SDK use the same adapter. Existing exporters work for unrelated calls.
For unsupported frameworks and other languages see
[other integrations](../../docs/send-data.md).

- Adapters depend on SDK internals. Test after SDK updates. Raw response
  helpers and custom transports can omit parsed fields. Consume streams to the
  end or close them explicitly. Token counts depend on the provider and stream
  options. Qulight estimates prices only for recognized models with usage.
- Delivery is best effort. One background worker batches up to 64 spans at a
  time. The queue holds at most 512 waiting spans or 4 MiB of encoded span data,
  plus a batch in flight. Large content can be truncated or omitted. Overload
  drops spans without blocking model calls. There is no disk spool. Network
  errors, process termination and partial rejections can lose data.
- Inspect `qulight.stats()` for instrumented client methods, pending, sent and
  dropped spans and the last error. `qulight.shutdown()` drains and removes
  wrappers. Repeating identical initialization is safe. Reconfigure between
  requests because in-progress spans from an old configuration are discarded.

## Update or remove

The app copy stays pinned until you deliberately replace it. To update, install
into an empty temporary directory and review the diff against the project copy.
To remove, undo startup calls, decorators and middleware, then remove only this
app's settings and the unchanged module you added. Preserve shared exporters,
environments, the server and historical traces. Run the original smoke test.

## Local checks

Run from the repository root in a disposable virtual environment. The first
command needs only the standard library. The last exercises OpenAI and Anthropic clients
against local model fixtures and a temporary Qulight server.

```sh
python -I -m unittest discover -s sdk/python/tests
python -m pip install openai==3.66.0 anthropic==2.19.0
python -I scripts/test-native-qa.py target/debug/qulight
```

For the provider matrix use a fresh Python 3.12 environment. LiteLLM's tokenizer
uses data files, so populate its cache before starting the network-isolated
fixture. This is test setup only. The app does not need these packages or files
unless it uses the corresponding providers.

```sh
python -m pip install google-genai==3.12.0 ollama==0.6.5 boto3==1.44.22 litellm==1.114.2 openai==3.74.1 anthropic==2.23.0 langchain-core==1.9.6 langchain-openai==1.8.11 langchain-anthropic==1.9.2 langgraph==1.3.5
export TIKTOKEN_CACHE_DIR="$PWD/target/fixture-tokens"
python -c 'import tiktoken; [tiktoken.get_encoding(k) for k in ("cl100k_base","o200k_base","r50k_base")]'
python -I scripts/test-providers.py target/debug/qulight
```

The runner starts temporary loopback servers, uses dummy credentials and
compares actual fixture requests with stored model spans. It checks both
full content and metadata-only tracing. Additional demo agents can be run
with `--agents` and a trusted local fixture directory.
