# Quickstart

From nothing to traces of OpenAI, Anthropic and coding-agent calls on your own machine.
You need a terminal, `curl`, and Python 3.9 or newer for the SDK examples.

## 1. Install and start

Install the binary (Linux, macOS; see [Install](install.md) for Windows, containers and
building from source):

```sh
curl -fsSL https://github.com/qualiloop/qulight/releases/latest/download/install.sh | sh
```

Start it. This is the one command:

```sh test background
qulight serve
```

With no settings it listens for OTLP/HTTP on `127.0.0.1:4318` and OTLP/gRPC on
`127.0.0.1:4317`. Local-only listeners accept data without a key by default.
New stores inside Git checkouts use per-user storage when available. Elsewhere
the default is `./data`. Check the startup message for the actual location.
Leave it running and use a second terminal for the rest.

```sh test
curl -fsS http://127.0.0.1:4318/health
```

It prints `ok`. The web UI is at <http://127.0.0.1:4318/>.

## 2. Send a free sample trace

This example uses synthetic data. You only need curl. Open Traces and look for
`chat gpt-4o` or search for `Hello` after sending it.

Any program can send spans shaped by the
[OpenTelemetry GenAI semantic conventions](https://opentelemetry.io/docs/specs/semconv/gen-ai/)
directly: Qulight reads the attributes, not the library that wrote them. This sends one
model call as OTLP/JSON with `curl`:

```sh test
now=$(date +%s)
cat > span.json <<EOF
{"resourceSpans":[{
  "resource":{"attributes":[{"key":"service.name","value":{"stringValue":"genai-demo"}}]},
  "scopeSpans":[{"scope":{"name":"manual"},"spans":[{
    "traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174",
    "name":"chat gpt-4o","kind":3,
    "startTimeUnixNano":"${now}000000000","endTimeUnixNano":"${now}900000000",
    "attributes":[
      {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
      {"key":"gen_ai.provider.name","value":{"stringValue":"openai"}},
      {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
      {"key":"gen_ai.usage.input_tokens","value":{"intValue":"120"}},
      {"key":"gen_ai.usage.output_tokens","value":{"intValue":"40"}},
      {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}]}]"}},
      {"key":"gen_ai.output.messages","value":{"stringValue":"[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hi there\"}],\"finish_reason\":\"stop\"}]"}}
    ]}]}]}]}
EOF
curl -fsS -X POST -H 'Content-Type: application/json' --data @span.json \
  http://127.0.0.1:4318/v1/traces
```

The answer is `{}` with `200 OK`, sent only after the data is synced to disk, so you can
read it back at once, here as a Markdown transcript:

```sh test
curl -s "http://127.0.0.1:4318/api/v1/traces/5b8efff798038103d269b633813fc60c?format=markdown"
```

```sh hidden
curl -s "http://127.0.0.1:4318/api/v1/traces/5b8efff798038103d269b633813fc60c?format=markdown" | grep -q 'Hi there'
curl -s "http://127.0.0.1:4318/api/v1/usage?service=genai-demo" | grep -q '"input_tokens":120'
```

Qulight reads every live generation of these conventions (v1.26 `gen_ai.prompt`, the
per-message events of v1.28 to v1.36, the JSON-string messages of v1.37 and later, and the
structured messages of `semantic-conventions-genai` v0.1.0), plus OpenLLMetry,
OpenInference, the Vercel AI SDK, Logfire, Pydantic AI, LangSmith and common agent
frameworks. Token counts become cost from a bundled price table unless the sender reports
its own cost.

## Trace an existing Python app

If the app uses OpenAI, Azure OpenAI, Anthropic, Gemini, Bedrock, Ollama,
LiteLLM, LangChain or LangGraph and has no tracing yet, work in its folder and
keep your current Python environment. Start with `qulight init` to
preview the plan. Check that `.env` is ignored and the name `qulight` is free.

```sh
qulight init --install-python --write --check
```

Add the snippet from the plan before importing the client. This example reads
the env file beside the module even when the launcher changes directories.

```python
from pathlib import Path
import qulight

env_path = Path(qulight.__file__).resolve().parent / ".env"
if not qulight.init(service_name="my-app", env_file=env_path) and qulight.stats()["last_error"]:
    print("Check your Qulight env file and QULIGHT_TRACE_ENDPOINT")
```

This copies one file and adds missing settings. Set `QULIGHT_TRACE_CONTENT=false`
in `.env` to omit messages and tool data. Use your usual command, exercise a request
and check the new trace in the dashboard. The CLI check tests storage separately.
For multiple calls, wrap the full turn in `qulight.span` and decorate untraced
tools with `@qulight.tool`. See [Python tracing](../sdk/python/README.md).
If the app already exports traces, keep its exporter and point it at Qulight.
The integrations below are alternatives. Pick one per model client.

## 3. OpenAI SDK, through OpenTelemetry

The official OpenTelemetry instrumentation for the OpenAI SDK records each call as a span
in the [OpenTelemetry GenAI conventions](#2-send-a-free-sample-trace). Install it
next to the SDK (a virtual environment is a good idea):

```sh test needs=python
pip install openai httpx opentelemetry-distro opentelemetry-exporter-otlp-proto-http   opentelemetry-instrumentation-openai-v2 "opentelemetry-util-genai==1.1b0"
```

The last two names are there on purpose. When this page was last tested (December 2026,
`openai` 3.68.0), `opentelemetry-instrumentation-openai-v2` 2.4b0 sent no spans next to
`opentelemetry-util-genai` 1.2b0 or 1.3b0 (what pip picks without the pin), and it needs
`httpx`, which `openai` 3 no longer installs. It fails without a message: the program runs
and no spans are sent. Drop the pin once a newer instrumentation release fixes this.

A plain OpenAI program, with no tracing code in it:

```python test file=openai_app.py
from openai import OpenAI

client = OpenAI()  # reads OPENAI_API_KEY
reply = client.chat.completions.create(
    model="gpt-4o-mini",
    messages=[{"role": "user", "content": "Say hello in five words."}],
)
print(reply.choices[0].message.content)
```

Run it under `opentelemetry-instrument`, pointed at Qulight:

```sh test needs=python
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_SERVICE_NAME=quickstart-openai
# The newest GenAI conventions, with prompts and answers on the spans:
export OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=SPAN_ONLY
opentelemetry-instrument python openai_app.py
```

List what arrived:

```sh test needs=python
curl -s "http://127.0.0.1:4318/api/v1/traces?service=quickstart-openai"
```

```sh hidden needs=python
wait_for "http://127.0.0.1:4318/api/v1/traces?service=quickstart-openai" '"gpt-4o-mini'
wait_for "http://127.0.0.1:4318/api/v1/traces?service=quickstart-openai&provider=openai" '"trace_id"'
```

## 4. Anthropic SDK, through OpenLLMetry

[OpenLLMetry](https://github.com/traceloop/openllmetry) (the Traceloop SDK) instruments the
Anthropic SDK and many others with one line:

```sh test needs=python
pip install anthropic "traceloop-sdk==0.63.1" "opentelemetry-sdk<1.46" "opentelemetry-exporter-otlp-proto-http<1.46"
```

```python test file=anthropic_app.py
from anthropic import Anthropic
from traceloop.sdk import Traceloop

Traceloop.init(app_name="quickstart-anthropic", disable_batch=True)

client = Anthropic()  # reads ANTHROPIC_API_KEY
message = client.messages.create(
    model="claude-haiku-5-5",
    max_tokens=200,
    messages=[{"role": "user", "content": "Say hello in five words."}],
)
print(message.content[0].text)
```

```sh test needs=python
export TRACELOOP_BASE_URL=http://127.0.0.1:4318
python anthropic_app.py
```

```sh hidden needs=python
wait_for "http://127.0.0.1:4318/api/v1/traces?service=quickstart-anthropic" 'claude-haiku-5-5'
```

OpenLLMetry records prompts and answers by default; `TRACELOOP_TRACE_CONTENT=false` leaves
them out. For a remote server, add `TRACELOOP_HEADERS="x-api-key=ql_..."`.

## 5. Coding agents, through `qulight hook`

`qulight hook <agent>` turns each hook event of a coding agent into spans: one trace per
turn, with tool calls and sub-agents nested under it. Install it into Claude Code (it keeps
your own hooks and makes a backup):

```sh test
qulight hook install claude-code --dry-run   # print the change, write nothing
qulight hook install claude-code
```

From then on Claude Code runs `qulight hook claude-code` on each event. To see what that
does without Claude Code, feed it events by hand:

```sh test
echo '{"session_id":"demo-1","hook_event_name":"UserPromptSubmit","cwd":"/work/app","prompt":"Fix the failing test."}' | qulight hook claude-code
echo '{"session_id":"demo-1","hook_event_name":"PreToolUse","cwd":"/work/app","tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"cargo test"}}' | qulight hook claude-code
echo '{"session_id":"demo-1","hook_event_name":"PostToolUse","cwd":"/work/app","tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"cargo test"},"tool_response":{"stdout":"test result: ok"}}' | qulight hook claude-code
echo '{"session_id":"demo-1","hook_event_name":"Stop","cwd":"/work/app"}' | qulight hook claude-code
curl -s "http://127.0.0.1:4318/api/v1/sessions/demo-1?format=markdown"
```

```sh hidden
curl -s "http://127.0.0.1:4318/api/v1/sessions/demo-1?format=markdown" | grep -q 'Fix the failing test'
grep -q 'qulight' "$HOME/.claude/settings.json"
```

The hook never blocks or breaks the agent: it always exits 0, has a 2 s network budget, and
keeps data in a local spool when the server cannot be reached. Content capture is on by
default; `QULIGHT_HOOK_CAPTURE_CONTENT=false` keeps only names, ids, timings and token
counts. The same works for Codex CLI, Gemini CLI, Cursor, GitHub Copilot, Cline and
OpenCode (`qulight hook --help`); [Send data](send-data.md#coding-agents) has each agent's
built-in OpenTelemetry setup too.

## Next

- Put it on a server: [Deployment](deployment.md).
- Read and export the data: [Query and export](query-api.md).
- Send past sessions: [Import from other tools](import.md).
