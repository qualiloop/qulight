# Qulight Observability and Langfuse

Langfuse is an open source LLM observability platform (38,353 GitHub stars on
8 December 2026). It is MIT licensed outside its `ee/` folders, which are under a
commercial licence ([LICENSE](https://github.com/langfuse/langfuse/blob/main/LICENSE)).
ClickHouse, Inc. bought it in January 2026
([announcement](https://clickhouse.com/blog/clickhouse-acquires-langfuse-open-source-llm-observability)).
This page compares the self-hosted Langfuse (v4, the current major version) with Qulight
Observability. See the [ingest method](../compare.md#how-we-measured) and the
[separate 10 million trace search](../compare.md#search-across-10-million-traces).
The latter used version 4.101.0 and a word shared by every prompt alongside
the request ID fragment. Its ClickHouse fixture omitted raw uploads.

## Measured side by side

Measured by us on 15 and 16 December 2026 on an AWS EC2 `c7i.xlarge` server (4 vCPUs, 8 GB),
with the same 100,003 spans, three runs each. Middle value of the three runs, with the
lowest and highest in brackets ([method](../compare.md#how-we-measured), raw numbers in
[results/aws-c7i](../../bench/compare/results/aws-c7i/)).

| | Langfuse v4 | Qulight Observability |
|---|---|---|
| Containers | 7 | 1 |
| Images to pull | 998.3 MB | 4.0 MB |
| Start to ready, first start | 38.0 s (35.8 to 50.6) | 0.4 s (0.4 to 0.7) |
| RAM idle | 2,393 MiB (2,390 to 3,127) | 4.3 MiB (1.7 to 4.5) |
| RAM under load, peak | 4,375 MiB (4,288 to 4,768) | 15.1 MiB (11.7 to 16.4) |
| RAM under load, mean | 4,035 MiB (3,908 to 4,353) | 11.8 MiB (8.3 to 11.9) |
| CPU under load, mean (100% is one core) | 162% (160 to 164) | 10% (9 to 10) |
| RAM in the 15 minutes after | 3,082 MiB (3,075 to 3,781) | 8.5 MiB (5.0 to 8.6) |
| Spans taken (request accepted) | all 100,003 in 200 s, the 500 a second we offered | all 100,003 in 200 s |
| Spans stored | 100,003 | 100,003 |
| Disk, all volumes | 9,418 bytes a span (9,401 to 9,469) | 395 bytes a span (all three runs) |

**Langfuse kept up on less than it asks for.** It asks for at least 4 cores and 16 GiB; this
server has 4 vCPUs and 8 GB. It still took every span at the rate we sent, with no retries,
using about 162% of one core across its containers. Its numbers may look different on a
server of the size it asks for. Its idle memory was measured over 5 minutes, starting 10
minutes after its health check, when it had settled.

**Where the disk goes.** In the first run: object storage (MinIO) 592 MB, ClickHouse's
data volume 271 MB, Postgres 67 MB, ClickHouse's log files 12 MB. The two tables with the
spans (`events_full` and `events_core`) are 123.8 MB of the ClickHouse volume, or 1,238
bytes a span. That is the fairer number for long-term growth of the database alone; the
total is what the disk held 15 minutes after the load.

## Setup

Langfuse's own guide ([Docker Compose](https://langfuse.com/self-hosting/deployment/docker-compose),
read 8 December 2026) has 6 steps: check the requirements, `git clone` the repository,
write a `.env` file with new secrets, `docker compose up -d`, wait for
`/api/public/health` ("usually takes 2 to 3 minutes"), then open the UI and sign up. The
guide says the Compose setup "is for local use and for a single test VM", without high
availability, scaling or backups. Production setups use Kubernetes (Helm) or the cloud
guides for AWS, Azure and GCP.

The Compose file starts 7 containers: the web app, a worker, an AI gateway, ClickHouse,
MinIO (S3 storage), Redis and Postgres
([docker-compose.yml](https://github.com/langfuse/langfuse/blob/main/docker-compose.yml)).
Langfuse asks for a machine with "at least 4 cores, 16 GiB memory, 100 GiB disk", and
lists ClickHouse alone at 2 CPUs and 8 GiB at minimum
([scaling](https://langfuse.com/self-hosting/configuration/scaling)).

Qulight Observability is one binary, or one container from a 4.0 MB image, started with
one command ([install](../install.md)).

## Data in and out

| | Langfuse | Qulight Observability |
|---|---|---|
| OTLP | HTTP (protobuf and JSON) at `/api/public/otel/v1/traces`; no gRPC; metrics are accepted and dropped, no logs ([OpenTelemetry](https://langfuse.com/integrations/native/opentelemetry), [FAQ](https://langfuse.com/faq/all/opentelemetry-logs-metrics-span-links)) | HTTP (protobuf and JSON) and gRPC at the standard paths and ports; traces, logs (Claude Code puts prompts in log records) and metrics |
| Conventions | "aims to be compliant with the OpenTelemetry GenAI semantic conventions"; maps `gen_ai.*`, OpenInference style `llm.*` and `input.value`, MLflow; its own `langfuse.*` attributes win ([OpenTelemetry](https://langfuse.com/integrations/native/opentelemetry)) | GenAI conventions (newest, with the older names), OpenLLMetry, OpenInference, Vercel AI SDK, Langfuse SDK, Logfire and LangSmith shapes ([import](../import.md#from-other-observability-tools)) |
| Own SDKs | Python and JS/TS SDKs, many framework integrations | none: any OpenTelemetry SDK |
| Read API | REST public API, Observations API v2, Metrics API v2, MCP server ([API overview](https://langfuse.com/docs/api-and-data-platform/overview)) | REST API with an OpenAPI document, live tail, and a [Langfuse-compatible read subset](../query-api.md#langfuse-compatible-subset) |
| Export | CSV and JSON from the UI; scheduled export to S3, Azure or GCS as Parquet, CSV, JSON or JSONL ([blob export](https://langfuse.com/docs/api-and-data-platform/features/export-to-blob-storage)) | streamed JSON Lines, OTLP/JSON or Parquet from the API; Markdown transcripts of sessions ([export](../query-api.md#export)) |

## Where Langfuse is stronger

- **Much more than tracing.** Prompt management, datasets, experiments, evaluations
  (LLM as a judge and code), a playground, annotation queues, and an AI gateway. Qulight
  Observability leaves all of these out on purpose; it only traces.
- **Scale and operations.** Horizontal scaling, Helm charts, cloud guides, and a hosted
  cloud. Qulight is one process on one machine, without high availability.
- **Maturity and ecosystem.** Years in production use, a large community, its own SDKs and
  many framework integrations. Qulight is at version 0.1.
- **Teams.** Organizations, projects, users and roles in the UI. Qulight has projects and
  API keys, no user accounts.

## Where Qulight Observability is stronger

- One process instead of seven containers; it runs on a 512 MB machine.
- Less memory and disk for the same spans (table above).
- Full OTLP: gRPC, logs and metrics too, so coding agents that put prompts in log records
  (Claude Code) are covered.
- Standard formats out: OTLP/JSON and Parquet straight from the API, no object storage
  needed.
- Apache-2.0 for all of it, no paid edition.

## Moving from Langfuse

Langfuse SDKs export OpenTelemetry, so they can point their OTLP exporter at Qulight
([send data](../send-data.md)); Qulight reads the `langfuse.*` attributes. Tools that
read the Langfuse public API can read single traces and sessions from Qulight's
compatible subset. There is no importer for data already stored in Langfuse.
