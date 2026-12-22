# Opik, Helicone, OpenLIT and Lunary

These four were not run by us. Everything below is what each project publishes,
read on 8 December 2026, with links. Image sizes are the compressed `linux/amd64` sizes the
registry reports for the tag the default setup uses. Where a project publishes nothing on
a point, the page says "not published". See the [overview](../compare.md) for how this
fits with the tools we did measure.

## Opik

Apache-2.0, from Comet. 23,584 GitHub stars on 8 December 2026.

| | Opik | Qulight Observability |
|---|---|---|
| Setup | 3 steps: `git clone`, `cd opik`, `./opik.sh` ([local deployment](https://www.comet.com/docs/opik/self-host/local_deployment)) | 1 command (install script or `docker run`) |
| Containers | 12 started by `./opik.sh`, 8 of them long-running: MySQL, Redis, ClickHouse, ZooKeeper, MinIO, backend, Python backend, frontend ([compose file](https://github.com/comet-ml/opik/blob/main/deployment/docker-compose/docker-compose.yaml)) | 1 |
| Images | about 1,586 MB in all (backend 482.5 MB, Python backend 459.9 MB) | 4.0 MB |
| Hardware | not published; the compose setup "is not meant for production deployments" ([local deployment](https://www.comet.com/docs/opik/self-host/local_deployment)) | runs in 512 MB ([benchmarks](../benchmarks.md)) |
| OTLP | HTTP only (protobuf and JSON), traces only, at `/api/v1/private/otel/v1/traces`; no gRPC ([OpenTelemetry overview](https://www.comet.com/docs/opik/tracing/opentelemetry/overview)) | HTTP (protobuf and JSON) and gRPC; traces, logs and metrics |
| Conventions | GenAI conventions (`gen_ai.*`), OpenInference and several framework shapes ([OpenTelemetry overview](https://www.comet.com/docs/opik/tracing/opentelemetry/overview)) | GenAI conventions, OpenLLMetry, OpenInference, Vercel AI SDK and others |
| Read and export | REST API, SDK search, CSV from the UI (up to 100 rows at a time), `opik export` CLI to JSON or CSV ([export data](https://www.comet.com/docs/opik/tracing/advanced/export-data)) | REST API, JSON Lines, OTLP/JSON, Parquet, Markdown transcripts |

Where Opik is stronger: evaluations, guardrails, prompt optimization, experiments and
datasets, a hosted cloud from Comet, and a Helm chart with replicated ClickHouse for larger
installs ([Kubernetes](https://www.comet.com/docs/opik/self-host/kubernetes)). Qulight
Observability has none of these; it only traces.

## Helicone

Apache-2.0. Helicone was acquired by Mintlify on 3 March 2026 and "will continue operating
in maintenance mode" ([Mintlify](https://mintlify.com/blog/mintlify-acquires-helicone)).
Its last GitHub release and image push are from 21 August 2025.

| | Helicone | Qulight Observability |
|---|---|---|
| Setup | 1 all-in-one container, then sign-up steps through `docker exec` and `psql` ([Docker](https://docs.helicone.ai/getting-started/self-host/docker)) | 1 command |
| Containers | 1 all-in-one (web, API, Postgres, ClickHouse, MinIO inside); the repository's compose file has 18 services behind profiles ([compose file](https://github.com/Helicone/helicone/blob/main/docker/docker-compose.yml)) | 1 |
| Images | all-in-one 3,490.1 MB | 4.0 MB |
| Hardware | not published | runs in 512 MB |
| Ingest | proxy or gateway first; the async path uses the Traceloop SDK posting to a Helicone route ([OpenLLMetry integration](https://docs.helicone.ai/getting-started/integration-method/openllmetry)). A standard OTLP `/v1/traces` receiver: not found | standard OTLP |
| Conventions | GenAI conventions: not found | GenAI conventions and the others above |
| Read and export | REST query routes, SQL over its analytics data, datasets, an MCP server ([docs index](https://docs.helicone.ai/llms.txt)) | REST API, JSON Lines, OTLP/JSON, Parquet |

Where Helicone is stronger: an AI gateway with routing and fallbacks across many model
providers, a playground, prompt management and cost tracking. It sees calls by sitting in
the request path, which needs no tracing SDK at all.

## OpenLIT

Apache-2.0, with a separate Enterprise build. 3,140 GitHub stars.

| | OpenLIT | Qulight Observability |
|---|---|---|
| Setup | 2 steps: `git clone`, `docker compose up -d` ([installation](https://docs.openlit.io/latest/openlit/installation)) | 1 command |
| Containers | 3: OpenLIT, ClickHouse, NATS ([compose file](https://github.com/openlit/openlit/blob/main/docker-compose.yml)) | 1 |
| Images | about 435 MB in all (OpenLIT 242.6 MB, ClickHouse 182.5 MB, NATS 10.4 MB) | 4.0 MB |
| Hardware | not published | runs in 512 MB |
| OTLP | HTTP (protobuf and JSON) on 4318 and gRPC on 4317; traces, metrics and logs ([OTLP receiver](https://docs.openlit.io/latest/openlit/otlp-receiver.md)) | the same |
| Conventions | built on the GenAI conventions (`gen_ai.*`) ([README](https://github.com/openlit/openlit/blob/main/README.md)) | GenAI conventions and the others above |
| Read and export | REST APIs for prompts, secrets, rules and prices; a trace export API: not found | REST API, JSON Lines, OTLP/JSON, Parquet |

Where OpenLIT is stronger: its own instrumentation SDKs for many providers, evaluations,
guardrails, a prompt hub, a secrets vault, GPU monitoring, threshold alerts and full
metrics in ClickHouse.

## Lunary

The `lunary-ai/lunary` repository returned 404 on 8 December 2026. Self-hosting "is
available only with Lunary Enterprise Edition" and needs a licence key and a registry login
([Docker](https://docs.lunary.ai/more/self-hosting/docker)). There is no open source
server to compare against today.
