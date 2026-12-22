# Send data to Qulight Observability

Qulight Observability takes standard OpenTelemetry data (OTLP traces, logs and metrics, over
HTTP or gRPC, protobuf or JSON). Anything that can export OTLP can send to it. This page has
copy-paste setup for the common SDKs and coding agents.

## Capture settings

Keep existing instrumentation if it can export OTLP. With an existing Collector,
add a second exporter to the same pipeline to keep the original destination.
Send one test request and check that you have a single copy of each model call.

Message capture can include prompts, replies, tool arguments and results. To reduce
capture, set `QULIGHT_TRACE_CONTENT=false` for the bundled Python module,
`QULIGHT_HOOK_CAPTURE_CONTENT=false` for Qulight coding-agent
hooks or `TRACELOOP_TRACE_CONTENT=false` for the Python OpenLLMetry recipe.
For other SDKs change their capture setting or filter attributes in the Collector
before sending. Restart the instrumented process and verify with synthetic content.
Identifiers, attributes and error messages may still contain sensitive data. These
settings apply to future records. See [delete](delete.md) for existing data.

Below, the server runs on this machine with its defaults:

| | Value |
|---|---|
| OTLP/HTTP | `http://127.0.0.1:4318` (paths `/v1/traces`, `/v1/logs`, `/v1/metrics`) |
| OTLP/gRPC | `127.0.0.1:4317` |
| API key | not needed on `127.0.0.1`; needed on any other address (`qulight key create <project>`) |

For a remote server, change the address and add the key, as a header `x-api-key: ql_...` or
`Authorization: Bearer ql_...`. Requests without a key on loopback go to the `default`
project; with a key, to the key's project.

> These snippets follow each tool's own documentation as of December 2026. Tools rename
> settings often: if one does not work, check the tool's current docs. The `qulight hook`
> commands are tested against Qulight in this repository, and the
> [quickstart](quickstart.md) runs the OpenAI (OpenTelemetry) and Anthropic (OpenLLMetry)
> setups end to end in CI with recorded replies. The [Amazon Bedrock](#amazon-bedrock)
> section was run for real against Bedrock in December 2026, with the versions it names, and
> the [Ollama](#local-models-ollama-and-lm-studio) example against a local Ollama; the other
> snippets here are not run.

## Any OpenTelemetry SDK

Every OpenTelemetry SDK (Python, Node.js, Java, Go, .NET, Ruby, ...) reads these variables:

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_SERVICE_NAME=my-app
# Remote server only:
export OTEL_EXPORTER_OTLP_HEADERS="x-api-key=ql_..."
```

PowerShell: `$env:OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318"`, and so on.

## Python

### Bundled Qulight module

Qulight can trace OpenAI, Azure OpenAI, Anthropic, Gemini (google-genai), Bedrock
(boto3), Ollama, LiteLLM, LangChain and LangGraph. Run the following from the
app folder. Keep your interpreter and installed client. Initialize before importing
the provider so that functions imported directly pick up the adapter.

```sh
qulight init --install-python --write --check
```

```python
from pathlib import Path
import qulight

env_path = Path(qulight.__file__).resolve().parent / ".env"
if not qulight.init(service_name="my-app", env_file=env_path) and qulight.stats()["last_error"]:
    print("Check your Qulight env file and QULIGHT_TRACE_ENDPOINT")
```

This reads only QULIGHT_TRACE_* settings from the file and environment. It needs no
third-party exporter. Pass `endpoint=settings.trace_url` if your app already loads
its own configuration. Group multi-step requests with `qulight.span` and
decorate untraced tools with `@qulight.tool`. Verify the expected model and
tool spans [with the CLI](agents.md) using the usual launcher. For tools,
async requests, streaming and other model libraries see the
[Python tracing guide](../sdk/python/README.md). Existing OTLP pipelines work
independently. Avoid instrumenting a single client twice.

### OpenTelemetry GenAI instrumentation (OpenAI)

The official OpenTelemetry instrumentation, following the GenAI semantic conventions.

```sh
pip install httpx opentelemetry-distro opentelemetry-exporter-otlp-proto-http opentelemetry-instrumentation-openai-v2 "opentelemetry-util-genai==1.1b0"
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_SERVICE_NAME=my-app
export OTEL_LOGS_EXPORTER=otlp
# Newest GenAI conventions, with prompts and answers on the spans:
export OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=SPAN_ONLY
opentelemetry-instrument python app.py
```

Keep `httpx` and the `opentelemetry-util-genai==1.1b0` pin: with `openai` 3, newer
`opentelemetry-util-genai` releases (and 1.1b0 without `httpx`) send nothing. See the
[quickstart](quickstart.md#3-openai-sdk-through-opentelemetry) for why.

### OpenLLMetry (Traceloop SDK)

Instruments OpenAI, Anthropic, Bedrock, Gemini, LangChain, LlamaIndex and many more.

```sh
pip install "traceloop-sdk==0.63.1" "opentelemetry-sdk<1.46" "opentelemetry-exporter-otlp-proto-http<1.46"
export TRACELOOP_BASE_URL=http://127.0.0.1:4318
# Remote server only:
export TRACELOOP_HEADERS="x-api-key=ql_..."
```

This optional recipe installs many integrations. Check the resolver plan with the
app requirements in a fresh virtual environment. Its OpenTelemetry pins can
downgrade `opentelemetry-api` 1.46 or later. Keep these dependencies optional.
With 0.63.1, the local fixture received traces and metrics for both values of
`telemetry_enabled`. Set `TRACELOOP_METRICS_ENABLED=false` to disable the metrics
exporter. If the app parses its own settings, pass `api_endpoint` to Traceloop.

On Windows, test the Python SDK imports in an isolated environment first. `aiohttp`
loads TLS certificates on import. If Python cannot read the Windows certificate store,
model SDK imports may fail even with tracing disabled. Try
`python -c "import ssl; ssl.create_default_context()"` with the same interpreter.
Fix the certificate configuration or use a working interpreter before installing the
recipe in the app environment. Keep TLS verification enabled.

```python
from traceloop.sdk import Traceloop

Traceloop.init(app_name="my-app")
```

It records prompts and answers by default; set `TRACELOOP_TRACE_CONTENT=false` to leave them out.

### OpenInference (Arize)

```sh
pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http openinference-instrumentation-openai
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

```python
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from openinference.instrumentation.openai import OpenAIInstrumentor

provider = TracerProvider()
provider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
OpenAIInstrumentor().instrument(tracer_provider=provider)
```

The same pattern works for the other OpenInference packages, for example
`openinference-instrumentation-langchain` (`LangChainInstrumentor`),
`openinference-instrumentation-anthropic` (`AnthropicInstrumentor`) and
`openinference-instrumentation-openai-agents` (`OpenAIAgentsInstrumentor`, for the OpenAI
Agents SDK).

### Pydantic AI and Logfire

```sh
pip install logfire
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

```python
import logfire

logfire.configure(send_to_logfire=False, service_name="my-app")
logfire.instrument_pydantic_ai()   # or instrument_openai(), instrument_anthropic(), instrument_openai_agents()
```

## Node.js and TypeScript

### Vercel AI SDK

The AI SDK makes spans when telemetry is on for a call; your OpenTelemetry setup sends them.

```sh
npm install @opentelemetry/sdk-node @opentelemetry/exporter-trace-otlp-proto
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

```ts
// instrumentation.ts: load before the rest of the app (node --import ./instrumentation.js app.js)
import { NodeSDK } from '@opentelemetry/sdk-node';
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-proto';

new NodeSDK({ serviceName: 'my-app', traceExporter: new OTLPTraceExporter() }).start();
```

```ts
import { generateText } from 'ai';

const { text } = await generateText({
  model,
  prompt: 'Hello',
  experimental_telemetry: { isEnabled: true }, // `telemetry` in newer AI SDK versions
});
```

With AI SDK 7, `qulight init` gives the checked setup instead (recipe `node-vercel-ai`):
add `@ai-sdk/otel` and call `registerTelemetry(new OpenTelemetry())` once after
`sdk.start()`, with `registerTelemetry` from `ai` and `OpenTelemetry` from `@ai-sdk/otel`.

In Next.js, `registerOTel({ serviceName: 'my-app' })` from `@vercel/otel` in
`instrumentation.ts` does the same and reads the same `OTEL_EXPORTER_OTLP_*` variables.

### OpenLLMetry for Node.js

```sh
npm install @traceloop/node-server-sdk
```

```ts
import * as traceloop from '@traceloop/node-server-sdk';

traceloop.initialize({
  appName: 'my-app',
  baseUrl: 'http://127.0.0.1:4318',
  // Keep headers set even on a server without keys: without them the SDK sends a wrong
  // Authorization header and the server refuses the spans.
  headers: { 'x-api-key': 'ql_...' },      // any header will do on a server without keys
  disableBatch: true,                      // send at once; drop for busy servers
});
```

Its OpenAI instrumentation (0.27.0) patches `openai` 4 to 6 only: calls through `openai` 7 are
not traced and nothing says so. Use `openai` 6 (checked with 6.49.0). With ES modules, pass
`instrumentModules` (for example `{ openAI: OpenAI }`) to `initialize`.

## Amazon Bedrock

For Python apps using boto3, the [bundled module](#bundled-qulight-module) supports
Converse and ConverseStream, plus selected InvokeModel response formats. This
adapter was tested with a local fixture. The live tests below cover the other
integrations named in this section.

Run for real against Bedrock (us-east-1, Amazon Nova Micro and Lite) in December 2026, each
path sending to a Qulight server on this machine. The Bedrock key is an API key in
`AWS_BEARER_TOKEN_BEDROCK`; the setups below only add the tracing. Every path was checked
for tokens, cost, model, errors, prompts and answers, tool calls and sessions. Fixtures made
from these runs are in the repository (`crates/qulight-normalise/tests/fixtures/real_*`).

### Python: boto3 with the OpenTelemetry botocore instrumentation

Tested with `boto3` 1.44.21, `opentelemetry-instrumentation-botocore` 0.67b1 and
`opentelemetry-sdk` 1.46.1. The instrumentation sends the span, the prompt and answer as log
records, and token metrics, so set up all three exporters. Both `converse` and
`converse_stream` work.

```sh
pip install boto3 opentelemetry-sdk opentelemetry-exporter-otlp opentelemetry-instrumentation-botocore
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318      # http/protobuf; gRPC also works
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true # prompts and answers
```

```python
from opentelemetry import trace, metrics, _logs
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import BatchLogRecordProcessor
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import PeriodicExportingMetricReader
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.exporter.otlp.proto.http._log_exporter import OTLPLogExporter
from opentelemetry.exporter.otlp.proto.http.metric_exporter import OTLPMetricExporter
from opentelemetry.instrumentation.botocore import BotocoreInstrumentor

res = Resource.create({"service.name": "my-app"})
tp = TracerProvider(resource=res); tp.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
trace.set_tracer_provider(tp)
lp = LoggerProvider(resource=res); lp.add_log_record_processor(BatchLogRecordProcessor(OTLPLogExporter()))
_logs.set_logger_provider(lp)
metrics.set_meter_provider(MeterProvider(resource=res, metric_readers=[PeriodicExportingMetricReader(OTLPMetricExporter())]))
BotocoreInstrumentor().instrument()   # before the first boto3 client is made
```

Call `tp.force_flush()` and `lp.force_flush()` before a short script exits. This version of the
instrumentation does not read `OTEL_SEMCONV_STABILITY_OPT_IN`: it always writes the
v1.28-style conventions (`gen_ai.system`, per-message log events), which Qulight reads.
Each model call is its own trace (the instrumentation makes no parent span), and it sets no
session id. A tool loop shows as one trace per call.

### OpenLLMetry (Traceloop SDK) on Bedrock

Tested with `traceloop-sdk` 0.63.1 (its `opentelemetry-instrumentation-bedrock` 0.63.1).
`traceloop-sdk` 0.63.1 does not import with `opentelemetry-sdk` 1.46: pin
`opentelemetry-sdk<1.46` and the OTLP exporter to the same range. The Bedrock runs used
1.39.1; `<1.40` no longer installs (its LiteLLM instrumentation now needs
`opentelemetry-semantic-conventions` 0.63b1), and 1.45.3 and 1.42.1 were checked with
OpenAI against the fake model server in December 2026.

```sh
pip install "traceloop-sdk==0.63.1" "opentelemetry-sdk<1.46" "opentelemetry-exporter-otlp-proto-http<1.46"
export TRACELOOP_BASE_URL=http://127.0.0.1:4318
```

```python
from traceloop.sdk import Traceloop

Traceloop.init(app_name="my-app", disable_batch=True)   # disable_batch: send at once
Traceloop.set_association_properties({"session_id": "chat-42", "user_id": "u-7"})
```

Prompts, answers, tool definitions, tool calls and results are on the spans, and the session id
groups the traces in Qulight. OpenLLMetry's Bedrock spans name the model without the region
prefix (`nova-micro-v1:0`); Qulight prices it all the same.

### Strands Agents

Tested with `strands-agents` 1.69.0. Strands sends spans over HTTP/protobuf only: do not set
`OTEL_EXPORTER_OTLP_PROTOCOL=grpc` for it.

```sh
pip install strands-agents
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental
```

```python
from strands import Agent
from strands.models import BedrockModel
from strands.telemetry import StrandsTelemetry

StrandsTelemetry().setup_otlp_exporter()
agent = Agent(model=BedrockModel(model_id="us.amazon.nova-micro-v1:0"), tools=[...],
              trace_attributes={"session.id": "chat-42", "user.id": "u-7"}, name="my-agent")
agent("...")
```

Qulight shows each agent as an agent span with its model calls and tool runs below it. A
planner that gives work to a worker through a tool shows both agents in the trace.

### Vercel AI SDK with the Bedrock provider

Tested with `ai` 7.1.3, `@ai-sdk/otel` 1.0.193 and `@ai-sdk/amazon-bedrock` 5.0.158. The AI SDK
makes no spans until an integration is registered. `OpenTelemetry` writes the current GenAI
conventions; `LegacyOpenTelemetry` writes the older `ai.*` spans. Both work; exporters tested
over HTTP/protobuf, HTTP/JSON (`@opentelemetry/exporter-trace-otlp-http`) and gRPC.

```sh
npm install ai @ai-sdk/amazon-bedrock @ai-sdk/otel @opentelemetry/sdk-node @opentelemetry/exporter-trace-otlp-proto
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

```js
import { NodeSDK } from '@opentelemetry/sdk-node';
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-proto';
import { registerTelemetry, generateText } from 'ai';
import { OpenTelemetry } from '@ai-sdk/otel';        // or LegacyOpenTelemetry
import { createAmazonBedrock } from '@ai-sdk/amazon-bedrock';

new NodeSDK({ serviceName: 'my-app', traceExporter: new OTLPTraceExporter() }).start();
registerTelemetry(new OpenTelemetry());
const bedrock = createAmazonBedrock({ region: 'us-east-1', apiKey: process.env.AWS_BEARER_TOKEN_BEDROCK });
await generateText({ model: bedrock('us.amazon.nova-micro-v1:0'), prompt: '...', telemetry: { functionId: 'my-agent' } });
```

Call `await sdk.shutdown()` before a short script exits. A session id reaches Qulight only
with `LegacyOpenTelemetry` (pass `runtimeContext: { sessionId }` and
`telemetry: { includeRuntimeContext: { sessionId: true } }`); the current integration does not
send runtime context.

### What Bedrock returned that these setups cannot fix

An unknown model id (`ValidationException`), no access to a model (`ResourceNotFoundException`
or `AccessDeniedException`) and a reply cut off by `maxTokens` all arrive as spans. The first
two have status error, the error type and message, and no tokens. The cut-off reply is not an
error: it has finish reason `max_tokens`.

## Checked against a fake model server

These setups were run in December 2026 against a local fake model server (no real model, no
cost), with known replies and token counts. Qulight's tokens (in, out, cached, cache write,
reasoning), cost, model, errors, finish reasons, prompts, replies, tool calls and results,
sessions and agent trees were compared with what the server answered: 56 runs, no mismatch in
Qulight. The [SDK tests](https://github.com/qualiloop/qulight/blob/main/crates/qulight-normalise/tests/it/sdk_coverage.rs)
check the [recorded payloads](https://github.com/qualiloop/qulight/tree/main/crates/qulight-normalise/tests/fixtures).

| Library | Version | OpenAI Chat | OpenAI Responses | Anthropic | Notes |
|---|---|---|---|---|---|
| OpenLLMetry (`traceloop-sdk`) | 0.63.1 | yes | yes | yes | Cached tokens on Chat need `opentelemetry-semantic-conventions` 0.63b1 or newer. Its LlamaIndex instrumentation made no spans with `llama-index-core` 0.14.26. |
| OpenTelemetry GenAI (`opentelemetry-instrumentation-openai-v2`) | 2.4b0 with `opentelemetry-util-genai` 1.1b0 or 0.4b0 | yes | no span is made | not applicable | Content on spans (`SPAN_ONLY`) and in log events (`EVENT_ONLY`) both work. It sends no cached or reasoning token counts. |
| OpenInference | openai 0.1.79, anthropic 3.4.1, langchain 0.1.92, llama-index 4.7.13 | yes | yes | yes | |
| LangChain and LangGraph (`langchain-openai` 1.8.8, `langchain-anthropic` 1.9.0, `langgraph` 1.3) | with OpenLLMetry and OpenInference | yes | | yes | Tool agent, planner and worker agents, errors. |
| LlamaIndex (`llama-index-core` 0.14.26) | with OpenInference (OpenLLMetry made no spans) | yes | | not run | RAG query engine, streamed query and chat engine. |

The SDKs were `openai` 3.66.0 and `anthropic` 2.19.0. The OpenTelemetry GenAI row used
`opentelemetry-util-genai` 0.4b0. The quickstart's install line (with the 1.1b0 pin) was
checked on its own against the same fake server, with `openai` 3.68.0 and `httpx` 0.29.0:
1.1b0 and 0.4b0 send the span (content on the span and in log events alike); 1.2b0 and 1.3b0
(what pip picks without a pin) and 1.1b0 without `httpx` send nothing and print no error.

What to know:

- The Anthropic SDK 2.x writes its own spans (scope `com.anthropic.sdk.python`). With
  OpenLLMetry, OpenInference or LangChain tracing on top, one call gives two records, in
  different traces. When both have the response id, Qulight counts one: in the same OTLP
  request (OpenLLMetry's batched exporter) and in separate ones (`disable_batch=True`) alike,
  as long as the second comes within a minute of the first and the server did not restart
  in between. LangChain's record has no response id (always with OpenInference, for streamed
  calls with OpenLLMetry), so such a call is counted twice: nothing tells it apart from a
  second call made at the same time. Set `ANTHROPIC_OPEN_TELEMETRY=false` to keep only the
  instrumentation's spans.
- OpenAI streams carry no token counts unless the client asks for them (`stream_options`
  `include_usage`). LlamaIndex does not, so its streamed answers show no tokens.
- OpenInference's LlamaIndex embedding spans carry no token count.
- Qulight Python was checked with local Gemini, Bedrock, Ollama, Azure OpenAI,
  LiteLLM and LangChain fixtures. See [the adapter matrix](../sdk/python/README.md)
  for SDK versions and supported methods. The legacy google-generativeai library
  and Go and Java integrations are outside this matrix.

## Local models: Ollama and LM Studio

Apps that call a model on your own machine are traced like any other. This example was run
in December 2026 against Ollama 0.40.22 in Docker with `qwen2.5:0.5b`, using `ollama` 0.6.5
and `traceloop-sdk` 0.63.1 (which installed `opentelemetry-instrumentation-ollama` 0.64.1):

```sh
docker run -d --name ollama -p 127.0.0.1:11434:11434 -v ollama:/root/.ollama ollama/ollama
docker exec ollama ollama pull qwen2.5:0.5b
pip install ollama "traceloop-sdk==0.63.1" "opentelemetry-sdk<1.46" "opentelemetry-exporter-otlp-proto-http<1.46"
export TRACELOOP_BASE_URL=http://127.0.0.1:4318
```

```python
from traceloop.sdk import Traceloop
import ollama

Traceloop.init(app_name="my-app", disable_batch=True)

reply = ollama.chat(
    model="qwen2.5:0.5b",
    messages=[{"role": "user", "content": "What is the capital of France?"}],
)
print(reply.message.content)
```

Each call is a span with model `qwen2.5:0.5b`, provider `ollama`, the token counts Ollama
returned (`prompt_eval_count` and `eval_count`), the prompt and the answer, and cost $0.
`qulight init` picks this setup for a project that uses the `ollama` package.

What was checked, with the same Ollama server and Qulight's numbers compared with Ollama's
answers:

| App | Tracing | Model, tokens, content | Provider | Cost |
|---|---|---|---|---|
| `ollama` library: chat, streamed chat, generate | OpenLLMetry | yes | `ollama` | $0 |
| LangChain `ChatOllama` (`langchain-ollama` 1.2.0) | OpenLLMetry | yes | `ollama` | $0 |
| LangChain `ChatOllama` | OpenInference (`openinference-instrumentation-langchain` 0.1.93) | yes | `ollama` | $0 |
| LlamaIndex `Ollama` (`llama-index-llms-ollama` 0.12.0) | OpenInference (`openinference-instrumentation-llama-index` 4.7.14) | yes | `ollama` | $0 |
| OpenAI SDK 3.69.1 with `base_url="http://127.0.0.1:11434/v1"` | OpenLLMetry and OpenInference (`openinference-instrumentation-openai` 0.1.80) | yes | `openai` | no price |

LM Studio was not run: it is a desktop app and was not installed. Its OpenAI-compatible
server (`http://127.0.0.1:1234/v1`) was checked with a fake server that answers in its shape
(model key such as `qwen2.5-0.5b-instruct`, usage on replies and in the last streamed chunk).
Through the OpenAI SDK with OpenLLMetry and OpenInference, the model, tokens, content and
streaming came through, with provider `openai` and no price, as for Ollama's `/v1` above.

What to know:

- Calls through Ollama's own API (the `ollama` library, LangChain, LlamaIndex) cost $0.
  Ollama's cloud models (names ending in `-cloud`) and calls to `ollama.com` run on Ollama's
  servers under a paid plan, so they get no price instead. A price entry you add
  ([`prices`](configuration.md)) for a local model wins over $0.
- Through the OpenAI SDK, the tracer reports provider `openai`, and Qulight shows "no price"
  for model names it does not know, never a hosted model's price. It cannot tell a local
  server from a proxy in front of a paid API.
- Streams through the OpenAI SDK carry token counts only with
  `stream_options={"include_usage": True}`; Ollama and LM Studio both send them then. The
  `ollama` library's streams always carry them.
- The `ollama` library's spans carry no finish reason: OpenLLMetry's instrumentation does not
  send `done_reason`.

## Setup recipes

`qulight init` picks one of these recipes for the SDK it finds in a project and prints its
packages, startup snippet and variables (see [Qulight for agents](agents.md)). "Fake model
server" means the setup was run against the fake model server above; "real model", against
the real service, with the versions named; "not run" means the recipe follows the library's
own documentation and was not run with Qulight. Generated from the code:

<!-- generated:recipes start -->
| Language | SDK or framework | Recipe | Checked with Qulight |
|---|---|---|---|
| python | OpenAI SDK | `python-qulight` | fake model server: OpenAI Python 3.66.0, Chat Completions and Responses, sync and async, local HTTP and SSE |
| python | Anthropic SDK | `python-qulight` | fake model server: Anthropic Python 2.19.0, Messages, local HTTP and SSE |
| python | Google Gen AI SDK (Gemini) | `python-qulight` | fake model server: google-genai 3.12.0, GenerateContent and streaming |
| python | Ollama Python library | `python-qulight` | fake model server: ollama 0.6.5, chat and generate with NDJSON streaming |
| python | Amazon Bedrock (boto3) | `python-qulight` | fake model server: boto3 1.44.22, Converse and ConverseStream |
| python | LiteLLM | `python-qulight` | fake model server: litellm 1.114.2, completion and acompletion |
| python | LangChain | `python-qulight` | fake model server: langchain-core 1.9.6, chat and tools |
| python | LangGraph | `python-qulight` | fake model server: langgraph 1.3.5, tool agent and nested planner |
| python | OpenAI SDK | `python-openllmetry` | fake model server: traceloop-sdk 0.63.1, OpenAI Chat and Responses; sdk-coverage runs, December 2026: openai 3.66.0; this install line with opentelemetry-sdk 1.45.3 and 1.42.1, openai 3.68.0 |
| python | Anthropic SDK | `python-openllmetry` | fake model server: traceloop-sdk 0.63.1; sdk-coverage runs, December 2026: anthropic 2.19.0 |
| python | LangChain | `python-openllmetry` | fake model server: traceloop-sdk 0.63.1, langchain-openai 1.8.8, langchain-anthropic 1.9.0; sdk-coverage runs, December 2026 |
| python | LangGraph | `python-openllmetry` | fake model server: traceloop-sdk 0.63.1, langgraph 1.3: tool agent, planner and worker; sdk-coverage runs, December 2026 |
| python | Amazon Bedrock (boto3) | `python-openllmetry` | real model: traceloop-sdk 0.63.1 on Amazon Bedrock (Nova Micro and Lite), December 2026 |
| python | Ollama Python library | `python-openllmetry` | real model: traceloop-sdk 0.63.1 with ollama 0.6.5 and langchain-ollama 1.2.0 on Ollama 0.40.22 in Docker (qwen2.5:0.5b): chat, streamed chat, generate; local-models runs, December 2026 |
| python | Google Gen AI SDK (Gemini) | `python-openllmetry` | not run |
| python | Legacy google-generativeai | `python-openllmetry` | not run |
| python | Mistral SDK | `python-openllmetry` | not run |
| python | LiteLLM | `python-openllmetry` | not run |
| python | OpenAI SDK | `python-otel-genai` | fake model server: opentelemetry-instrumentation-openai-v2 2.4b0 with opentelemetry-util-genai 1.1b0 or 0.4b0, OpenAI Chat only; sdk-coverage runs and the quickstart, December 2026 |
| python | LlamaIndex | `python-openinference-llamaindex` | fake model server: openinference-instrumentation-llama-index 4.7.13, llama-index-core 0.14.26 on OpenAI: RAG query engine, streamed query, chat engine; sdk-coverage runs, December 2026 |
| python | Strands Agents | `python-strands` | real model: strands-agents 1.69.0 on Amazon Bedrock (Nova Micro), December 2026 |
| python | Pydantic AI | `python-logfire` | not run |
| python | OpenAI Agents SDK | `python-openinference-openai-agents` | not run |
| node | Vercel AI SDK | `node-vercel-ai` | real model: ai 7.1.3, @ai-sdk/otel 1.0.193 with @ai-sdk/amazon-bedrock 5.0.158 (Nova Micro), December 2026 |
| node | OpenAI SDK | `node-openllmetry` | fake model server: @traceloop/node-server-sdk 0.27.0 with openai 6.49.0, OpenAI Chat, CommonJS; qulight-for-agents run, December 2026 |
| node | Anthropic SDK | `node-openllmetry` | not run |
| node | LangChain | `node-openllmetry` | not run |
| node | LlamaIndex | `node-openllmetry` | not run |
| go | OpenAI SDK | `go-otel` | not run |
| go | Anthropic SDK | `go-otel` | not run |
| go | LangChain | `go-otel` | not run |
| go | Google Gen AI SDK (Gemini) | `go-otel` | not run |
| java | OpenAI SDK | `java-otel-agent` | not run |
| java | LangChain | `java-otel-agent` | not run |
| java | Spring AI | `java-otel-agent` | not run |
| java | Anthropic SDK | `java-otel-agent` | not run |

| Recipe | Packages |
|---|---|
| `python-qulight` | `qulight init --install-python` |
| `python-openllmetry` | `pip install "traceloop-sdk==0.63.1" "opentelemetry-sdk<1.46" "opentelemetry-exporter-otlp-proto-http<1.46"` |
| `python-otel-genai` | `pip install httpx opentelemetry-distro opentelemetry-exporter-otlp-proto-http opentelemetry-instrumentation-openai-v2 "opentelemetry-util-genai==1.1b0"` |
| `python-openinference-llamaindex` | `pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http openinference-instrumentation-llama-index` |
| `python-strands` | `pip install strands-agents` |
| `python-logfire` | `pip install logfire` |
| `python-openinference-openai-agents` | `pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http openinference-instrumentation-openai-agents` |
| `node-vercel-ai` | `npm install @opentelemetry/sdk-node @opentelemetry/exporter-trace-otlp-proto @ai-sdk/otel` |
| `node-openllmetry` | `npm install @traceloop/node-server-sdk` |
| `go-otel` | `go get go.opentelemetry.io/otel/sdk go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp` |
| `java-otel-agent` | `download opentelemetry-javaagent.jar from the opentelemetry-java-instrumentation releases` |
<!-- generated:recipes end -->

## OpenTelemetry Collector

To forward from a Collector you already run:

```yaml
exporters:
  otlphttp/qulight:
    endpoint: http://127.0.0.1:4318
    headers:
      x-api-key: ql_...
service:
  pipelines:
    traces: { receivers: [otlp], exporters: [otlphttp/qulight] }
    logs: { receivers: [otlp], exporters: [otlphttp/qulight] }
    metrics: { receivers: [otlp], exporters: [otlphttp/qulight] }
```

### OTel Arrow (OTAP)

Qulight does not take the OpenTelemetry Arrow protocol (OTAP, the columnar transport
of the Collector's `otelarrow` exporter). A Collector set up with `otelarrow` still works:
Qulight answers its Arrow streams with gRPC `UNIMPLEMENTED`, and the exporter then sends
plain OTLP/gRPC on the same connection settings, unless `arrow.disable_downgrade` is
set. Point it at the gRPC port:

```yaml
exporters:
  otelarrow/qulight:
    endpoint: 127.0.0.1:4317
    tls: { insecure: true }
    headers:
      x-api-key: ql_...
```

Why not OTAP itself: its spec is a draft under an `experimental` protobuf package, the
`otelarrow` exporter (beta) and the OTel Arrow Rust engine are the only senders, and both
fall back to OTLP as above. On Qulight's synthetic corpus of AI traces and logs, OTAP was
larger than OTLP protobuf with zstd in the batches the SDKs make, and only a little
smaller in batches of 1,000 items; reading it back took more CPU, and an Arrow reader
would add a lot to a binary of 8.1 MB. This will be looked at again once the spec is
stable.

## Coding agents

Two ways, and you can use both:

- **Hooks**: `qulight hook install <agent>` adds hooks that turn each agent event into
  spans. Works for Claude Code, Codex CLI, Gemini CLI, Cursor, GitHub Copilot, Cline and
  OpenCode. Run with `--dry-run` first to see the change; `qulight hook --help` for details.
  Content capture is on by default (prompts, answers, tool data, error text, file paths);
  `QULIGHT_HOOK_CAPTURE_CONTENT=false` keeps only names, ids, timings and token counts.
  A plain `http://` server on another machine is refused unless `QULIGHT_ALLOW_INSECURE=true`.
- **Built-in OpenTelemetry**: many agents export OTLP themselves, set up as below.

### Claude Code

```sh
qulight hook install claude-code
```

or its own telemetry, in `~/.claude/settings.json` (or as environment variables):

```json
{
  "env": {
    "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
    "OTEL_LOGS_EXPORTER": "otlp",
    "OTEL_METRICS_EXPORTER": "otlp",
    "OTEL_EXPORTER_OTLP_PROTOCOL": "http/protobuf",
    "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:4318",
    "OTEL_LOG_USER_PROMPTS": "1",
    "OTEL_LOG_TOOL_DETAILS": "1"
  }
}
```

The prompt and tool lines are optional: without them Claude Code sends no prompt text or tool
input. Traces are a beta in Claude Code: add `"CLAUDE_CODE_ENHANCED_TELEMETRY_BETA": "1"` and
`"OTEL_TRACES_EXPORTER": "otlp"`. For a remote server add
`"OTEL_EXPORTER_OTLP_HEADERS": "x-api-key=ql_..."`.

### Codex CLI

```sh
qulight hook install codex
```

or its own telemetry, in `~/.codex/config.toml`:

```toml
[otel]
log_user_prompt = true

[otel.exporter.otlp-http]
endpoint = "http://127.0.0.1:4318/v1/logs"
protocol = "binary"

[otel.trace_exporter.otlp-http]
endpoint = "http://127.0.0.1:4318/v1/traces"
protocol = "binary"

# Remote server only:
# [otel.exporter.otlp-http.headers]
# "x-api-key" = "ql_..."
```

### Gemini CLI

```sh
qulight hook install gemini
```

or its own telemetry, in `~/.gemini/settings.json`:

```json
{
  "telemetry": {
    "enabled": true,
    "traces": true,
    "target": "local",
    "otlpEndpoint": "http://127.0.0.1:4317",
    "otlpProtocol": "grpc",
    "logPrompts": true
  }
}
```

### GitHub Copilot

```sh
qulight hook install copilot
```

VS Code Copilot Chat, in `settings.json`:

```json
{
  "github.copilot.chat.otel.enabled": true,
  "github.copilot.chat.otel.otlpEndpoint": "http://127.0.0.1:4318",
  "github.copilot.chat.otel.captureContent": true
}
```

Copilot CLI: `COPILOT_OTEL_ENABLED=true` and `OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318`.

### Cursor

```sh
qulight hook install cursor
```

Cursor's own OpenTelemetry export is an Enterprise feature sent from Cursor's servers, so it
needs Qulight on a public HTTPS address with a key.

### OpenCode

```sh
qulight hook install opencode
```

or its own telemetry: `export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318` before
starting OpenCode (for the background service: `opencode service set env ...`).

### Cline

```sh
qulight hook install cline
```

## Check that data arrives

```sh hidden background
qulight serve
```

```sh test
curl -fsS http://127.0.0.1:4318/health      # prints ok, then the write-ahead log state
```

A send that works gets `200 OK`, given only after the data is synced to disk. A missing or
wrong key gets `401 Unauthorized`.

## Batch sizes and request limits

Every OpenTelemetry SDK batches up to 512 spans or log records per export request by
default, and none compresses by default (sources below, read on 6 December 2026). With
large LLM spans (prompts and answers on the span, about 50 KB each) one default batch is
about 26 MB (24.4 MiB). Qulight's defaults take that: `max_body_bytes` and
`max_decoded_bytes` are 28 MiB. Sending such spans as fast as possible peaked at 38,912
and 44,172 KiB of memory (AWS `c7i.xlarge`, build 24c751f, see
[Benchmarks](benchmarks.md#ingest)). The SDKs' own exporters refuse to send a request over
64 MiB (Python OTLP/HTTP, Go, Java), which is also what the OTLP spec recommends for
servers; the OpenTelemetry Collector takes 20 MiB over HTTP and 4 MiB over gRPC by
default, so a Collector in front of Qulight needs its limits raised for batches this
large.

All requests together still hold at most `max_inflight_bytes` (28 MiB) in memory. A second
large batch that arrives while one is being written gets `429` and is sent again; with
many large batches at once, lower the exporter's batch size (`OTEL_BSP_MAX_EXPORT_BATCH_SIZE`,
`OTEL_BLRP_MAX_EXPORT_BATCH_SIZE`) or turn on gzip (`OTEL_EXPORTER_OTLP_COMPRESSION=gzip`).
A request over the limits gets `413` and is not retried by the exporter.

| SDK | Batch processor defaults (spans, log records) | Compression | Exporter size cap |
|---|---|---|---|
| Spec | 512 per export, queue 2048, every 5 s (spans) or 1 s (logs) ([env vars](https://github.com/open-telemetry/opentelemetry-specification/blob/7394f2119f3bf3708b202fda0b454b94c70c0136/specification/configuration/sdk-environment-variables.md#L159-L171)) | no default ([exporter.md](https://github.com/open-telemetry/opentelemetry-specification/blob/7394f2119f3bf3708b202fda0b454b94c70c0136/specification/protocol/exporter.md#L61-L62)) | |
| Python | 512 ([spans](https://github.com/open-telemetry/opentelemetry-python/blob/8a417402ac2d2e638798b74c57634d8dfcacea32/opentelemetry-sdk/src/opentelemetry/sdk/trace/export/__init__.py#L41-L44), [logs](https://github.com/open-telemetry/opentelemetry-python/blob/8a417402ac2d2e638798b74c57634d8dfcacea32/opentelemetry-sdk/src/opentelemetry/sdk/logs/_internal/export/__init__.py#L53-L56)) | none ([HTTP](https://github.com/open-telemetry/opentelemetry-python/blob/8a417402ac2d2e638798b74c57634d8dfcacea32/exporter/opentelemetry-exporter-otlp-proto-http/src/opentelemetry/exporter/otlp/proto/http/trace_exporter/__init__.py#L60)) | 64 MiB over HTTP ([source](https://github.com/open-telemetry/opentelemetry-python/blob/8a417402ac2d2e638798b74c57634d8dfcacea32/exporter/opentelemetry-exporter-otlp-proto-http/src/opentelemetry/exporter/otlp/proto/http/_common/__init__.py#L50)) |
| JavaScript | 512 ([spans](https://github.com/open-telemetry/opentelemetry-js/blob/e560e902af83c2a240461818e241199546d14a6b/packages/sdk-trace/src/export/BatchSpanProcessorBase.ts#L44-L47), [logs](https://github.com/open-telemetry/opentelemetry-js/blob/e560e902af83c2a240461818e241199546d14a6b/packages/sdk-logs/src/export/BatchLogRecordProcessorBase.ts#L156-L159)) | none ([source](https://github.com/open-telemetry/opentelemetry-js/blob/e560e902af83c2a240461818e241199546d14a6b/experimental/packages/otlp-exporter-base/src/configuration/shared-configuration.ts#L69-L73)) | none found |
| Go | 512 ([spans](https://github.com/open-telemetry/opentelemetry-go/blob/968ea1efa1df18bc2d8bab87e59c1e756076a22a/sdk/trace/batch_span_processor.go#L23-L28), [logs](https://github.com/open-telemetry/opentelemetry-go/blob/968ea1efa1df18bc2d8bab87e59c1e756076a22a/sdk/log/batch.go#L20-L28)) | none | 64 MiB ([source](https://github.com/open-telemetry/opentelemetry-go/blob/968ea1efa1df18bc2d8bab87e59c1e756076a22a/exporters/otlp/otlptrace/otlptracehttp/internal/otlpconfig/options.go#L37-L42)) |
| Java | 512 ([spans](https://github.com/open-telemetry/opentelemetry-java/blob/ddaf381198e4871ed9c35a01d87abd837c6479ee/sdk/trace/src/main/java/io/opentelemetry/sdk/trace/export/BatchSpanProcessorBuilder.java#L24-L30), [logs](https://github.com/open-telemetry/opentelemetry-java/blob/ddaf381198e4871ed9c35a01d87abd837c6479ee/sdk/logs/src/main/java/io/opentelemetry/sdk/logs/export/BatchLogRecordProcessorBuilder.java#L29-L35)) | none | 64 MiB ([HTTP](https://github.com/open-telemetry/opentelemetry-java/blob/ddaf381198e4871ed9c35a01d87abd837c6479ee/exporters/otlp/all/src/main/java/io/opentelemetry/exporter/otlp/internal/HttpExporterBuilder.java#L49), [gRPC](https://github.com/open-telemetry/opentelemetry-java/blob/ddaf381198e4871ed9c35a01d87abd837c6479ee/exporters/otlp/all/src/main/java/io/opentelemetry/exporter/otlp/internal/GrpcExporterBuilder.java#L50)) |
| Collector (receiver) | | | 20 MiB over HTTP ([source](https://github.com/open-telemetry/opentelemetry-collector/blob/9768c4adf52298e742fa509a7803f118facfde15/config/confighttp/server.go#L35)), 4 MiB over gRPC (grpc-go default) |

OpenLLMetry (Traceloop SDK) uses the Python `BatchSpanProcessor` with its defaults
([source](https://github.com/traceloop/openllmetry/blob/b870d8afabc40dc804cbdf3601be73cd20d5db3b/packages/traceloop-sdk/traceloop/sdk/tracing/tracing.py#L480-L483)).

When the write-ahead log is over its size limit the server answers `429` with
`Retry-After` (gRPC: `RESOURCE_EXHAUSTED` with retry info), and `503` while the disk is
full; exporters retry both. See
[Storage design](storage.md#when-the-log-grows-faster-than-the-store).
