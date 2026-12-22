# Jaeger, Tempo, SigNoz and OpenObserve

General OpenTelemetry tracing backends take any OTLP spans, LLM spans included. They are
built for service traces: they store and search spans, but they do not read prompts,
answers, tokens or cost out of them (SigNoz and OpenObserve now do some of this, see below).
Qulight Observability is narrower: it only handles AI telemetry, and turns the GenAI
attributes into conversations, sessions, usage and cost.

We ran Jaeger and Tempo on an AWS EC2 `c7i.xlarge` with 4 vCPUs and 8 GB
on 15 and 16 December 2026. The [ingest comparison](../compare.md#how-we-measured)
shows the middle of three runs and the range. The SigNoz and OpenObserve feature
tables use information the projects published, read on 8 December 2026.
We also tested Tempo and OpenObserve on a separate search workload.

## Jaeger

Apache-2.0, a graduated CNCF project. 23,496 GitHub stars. We ran version 2.23.0.

| | Jaeger (quickstart) | Qulight Observability |
|---|---|---|
| Setup | 1 `docker run` command ([getting started](https://www.jaegertracing.io/docs/latest/getting-started/)) | 1 command |
| Containers | 1 | 1 |
| Image | 56.7 MB | 4.0 MB |
| Start to ready | 0.9 s (all three runs) | 0.4 s (0.4 to 0.7) |
| RAM idle | 64.8 MiB (63.8 to 65.5) | 4.3 MiB (1.7 to 4.5) |
| RAM under load, peak | 825 MiB (811 to 842) | 15.1 MiB (11.7 to 16.4) |
| RAM under load, mean | 536 MiB (531 to 538) | 11.8 MiB (8.3 to 11.9) |
| CPU under load, mean (100% is one core) | 3% (all three runs) | 10% (9 to 10) |
| RAM in the 15 minutes after | 714 MiB (712 to 715) | 8.5 MiB (5.0 to 8.6) |
| Spans taken | all 100,003 at 500 a second | all 100,003 at 500 a second |
| Disk per span | none: the quickstart keeps spans in memory and loses them on restart | 395 bytes (all three runs) |
| OTLP | gRPC 4317 and HTTP 4318, Protobuf or JSON; also Zipkin. Traces only ([APIs](https://www.jaegertracing.io/docs/latest/architecture/apis/)) | traces, logs and metrics on the same ports |
| Conventions | none; spans are shown as generic spans | GenAI conventions, OpenLLMetry, OpenInference and others |
| Read and export | API v3 over gRPC and HTTP, returns OTLP; an MCP endpoint when configured ([APIs](https://www.jaegertracing.io/docs/latest/architecture/apis/)) | REST API, JSON Lines, OTLP/JSON, Parquet, Markdown transcripts |

The quickstart is not how Jaeger is meant to keep data: its memory grows with every span.
For storage it supports Elasticsearch, OpenSearch and Cassandra, and ClickHouse as an
early option ([storage](https://www.jaegertracing.io/docs/latest/storage/)); we did not
run those. We did run Badger, the embedded store from Jaeger's own examples, once, with its
folders on a volume ([config](../../bench/compare/jaeger/config-badger.yaml)):

| | Jaeger with Badger | Qulight Observability |
|---|---|---|
| RAM idle | 68.7 MiB | 4.3 MiB |
| RAM under load, peak (mean) | 2,178 MiB (1,455 MiB) | 15.1 MiB (11.8 MiB) |
| CPU under load, mean | 14% | 10% |
| RAM in the 15 minutes after | 914 MiB | 8.5 MiB |
| Spans taken | all 100,003 at 500 a second | all 100,003 at 500 a second |
| Disk per span | 6,465 bytes in use | 395 bytes |

Badger sets aside large files up front (a 2 GB value log and a 128 MB file for its
in-memory table, for the main store and again for the archive store), so the volume looks
like 5.2 GB to `ls`; the blocks actually in use on the disk are 647 MB, which is what the
table counts. The example keeps spans for 48 hours.

A Jaeger maintainer reports 10 million spans in about 722 MiB with the
ClickHouse backend, which works out to about 76 bytes a span
([CNCF blog, June 2026](https://www.cncf.io/blog/2026/06/23/building-jaegers-clickhouse-backend-8-6x-compression-on-10-million-spans/));
that test used different spans from ours, so the two numbers do not compare directly.

Where Jaeger is stronger: it traces whole systems, not just AI calls, and scales out on
storage you may already run. It has a mature trace view, service maps, Zipkin support and
a large user base. In memory, it used less CPU than Qulight under our load (3% of one
core against 10%). If you already run Jaeger and only need to see LLM
spans next to service spans, sending them there works.

## Grafana Tempo

For a TraceQL fragment query with Tempo alone, see the
[10 million trace search study](../compare.md#search-across-10-million-traces).
The ingest test below also includes Prometheus and Grafana.

AGPL-3.0; Grafana Enterprise Traces is the commercial build. 5,611 GitHub stars. We ran
version 3.0.0 in single binary mode, with the Prometheus and Grafana from its own Docker
Compose example ([example](https://github.com/grafana/tempo/blob/main/example/docker-compose/readme.md)).
We left out the example's load generator, test client and Alloy agent, since our own load
replaced them.

| | Tempo, Prometheus and Grafana | Qulight Observability |
|---|---|---|
| Setup | 2 steps: go to the example folder and run `docker compose up`, then open Grafana | 1 command |
| Containers | 3 (the full example has 6) | 1 |
| Images | 663.4 MB: Tempo 38.9, Prometheus 116.1, Grafana 508.4 | 4.0 MB |
| Start to ready | 1.2 s (1.2 to 1.4) | 0.4 s (0.4 to 0.7) |
| RAM idle | 646 MiB (518 to 662); Tempo alone 97 MiB | 4.3 MiB (1.7 to 4.5) |
| RAM under load, peak | 909 MiB (750 to 914); Tempo alone 386 MiB | 15.1 MiB (11.7 to 16.4) |
| RAM under load, mean | 774 MiB (637 to 794); Tempo alone 253 MiB | 11.8 MiB (8.3 to 11.9) |
| CPU under load, mean (100% is one core) | 7% (7 to 8) | 10% (9 to 10) |
| RAM in the 15 minutes after | 658 MiB (526 to 670); Tempo alone 137 MiB | 8.5 MiB (5.0 to 8.6) |
| Spans taken | all 100,003 at 500 a second | all 100,003 at 500 a second |
| Disk per span | 289 bytes per span received (all three runs), but with long values cut (see below) | 395 bytes per span stored, long values not cut |
| OTLP | gRPC and HTTP, also Jaeger and Zipkin. Traces only; logs and metrics go to Loki and Prometheus or Mimir ([API](https://grafana.com/docs/tempo/latest/api_docs/)) | traces, logs and metrics |
| Conventions | none; spans are shown as generic spans | GenAI conventions, OpenLLMetry, OpenInference and others |
| Read and export | trace by id as OTLP JSON or Protobuf, TraceQL search and metrics, a trace format "optimized for LLM consumption", an MCP endpoint ([API](https://grafana.com/docs/tempo/latest/api_docs/)) | REST API, JSON Lines, OTLP/JSON, Parquet, Markdown transcripts |

The default disk number is not like for like. By default Tempo cuts any attribute value
longer than 2,048 bytes. In our load it cut 23,424 span attributes and 552 event attributes,
in every run (its own counters, in the `disk` line of each
[result file](../../bench/compare/results/aws-c7i/)). In this load the long values are mostly
prompts and answers, so part of that text was not kept.

So we also ran it once with the limit off (`max_attribute_bytes: 0`), which cut nothing:

| | Tempo, limit off | Tempo, default | Qulight Observability |
|---|---|---|---|
| RAM under load, peak (mean) | 1,617 MiB (1,261 MiB); Tempo alone 1,095 MiB (726 MiB) | 909 MiB (774 MiB); Tempo alone 386 MiB (253 MiB) | 15.1 MiB (11.8 MiB) |
| RAM in the 15 minutes after | 728 MiB; Tempo alone 203 MiB | 658 MiB; Tempo alone 137 MiB | 8.5 MiB |
| Disk per span | 620 bytes | 289 bytes, long values cut | 395 bytes |

With the whole text kept, Tempo used more disk per span than Qulight. With its default,
it used less.

With the default limit, most of the memory is Grafana. Under load, Tempo on its own used less than Jaeger in
memory, but you need Grafana or another client to look at the traces.

Where Tempo is stronger: it stores blocks in object storage and scales out to very large
volumes, has TraceQL for search and metrics from traces, and fits into Grafana's
dashboards and alerts next to your logs and metrics. With its default limit it used less
disk per span than Qulight, and less CPU under our load (7% of one core against 10%). If
your team already runs the Grafana stack, it is the natural place for LLM spans as plain
traces.

## SigNoz

MIT outside its `ee/` folders, which are under a commercial licence
([LICENSE](https://github.com/SigNoz/signoz/blob/main/LICENSE)). 32,802 GitHub stars.

| | SigNoz | Qulight Observability |
|---|---|---|
| Setup | 4 steps: install the `foundryctl` tool with a `curl \| bash` script, write `casting.yaml`, run `foundryctl cast`, open the UI ([install with Docker](https://signoz.io/docs/install/docker/)) | 1 command |
| Containers | 5: ClickHouse, ClickHouse Keeper, Postgres, the SigNoz collector, SigNoz | 1 |
| Images | about 764 MB in all | 4.0 MB |
| Hardware | "At least 4GB of memory allocated to Docker" ([install with Docker](https://signoz.io/docs/install/docker/)) | runs in 512 MB ([benchmarks](../benchmarks.md)) |
| OTLP | gRPC 4317 and HTTP 4318; traces, metrics and logs | the same |
| Conventions | its AI view "reads these values from the OpenTelemetry GenAI attributes"; a custom collector needs two SigNoz processors for it ([AI observability](https://signoz.io/docs/ai-observability/)) | GenAI conventions, OpenLLMetry, OpenInference, Vercel AI SDK and others |
| Read and export | query API (`/api/v5/query_range`) with a service key; trace export as CSV or JSONL from the UI ([changelog](https://signoz.io/changelog/2026-03-25-export-trace-data-dn0fusvqan6bmj8i2ba7upqz/)) | REST API, JSON Lines, OTLP/JSON, Parquet, Markdown transcripts |

Where SigNoz is stronger: it is a full observability product. Logs, metrics and traces of
all your services in one place, dashboards, alerts, an MCP server, and a hosted cloud.
If you already run SigNoz, its AI view may be all you need.

## OpenObserve

The [10 million trace search study](../compare.md#search-across-10-million-traces)
uses OpenObserve 1.2.0 with OTLP uploads and a restart. It measures a fragment
search on the field containing the prompt, with result caching disabled.

AGPL-3.0; an Enterprise build under its own licence is free up to 50 GB a day
([downloads](https://openobserve.ai/downloads/)). 23,340 GitHub stars.

| | OpenObserve | Qulight Observability |
|---|---|---|
| Setup | 1 `docker run` command; the getting started page uses the Enterprise image ([getting started](https://openobserve.ai/docs/getting-started/)) | 1 command |
| Containers | 1 | 1 |
| Images | 180.1 MB (open source image) | 4.0 MB |
| Hardware | not published; the README claims "~1/4 the resources" of Elasticsearch ([README](https://github.com/openobserve/openobserve/blob/main/README.md)) | runs in 512 MB |
| Disk | "140x lower storage cost" than Elasticsearch, a vendor claim ([README](https://github.com/openobserve/openobserve/blob/main/README.md)); Parquet files on disk or object storage ([architecture](https://openobserve.ai/docs/architecture/)) | measured, see the [overview](../compare.md) |
| OTLP | HTTP at `/api/<org>/v1/traces` on 5080 and gRPC on 5081; traces, metrics and logs ([traces](https://openobserve.ai/docs/ingestion/traces/)) | HTTP on 4318 and gRPC on 4317, standard paths |
| Conventions | ingests GenAI spans "natively", and its code also maps OpenLLMetry, OpenInference, Langfuse and Vercel AI SDK keys ([blog](https://openobserve.ai/blog/opentelemetry-for-llms), [code](https://github.com/openobserve/openobserve/blob/main/src/core/src/traces/otel/attributes.rs)) | GenAI conventions and the others above |
| Read and export | SQL search API, PromQL ([API](https://openobserve.ai/docs/api/)) | REST API, JSON Lines, OTLP/JSON, Parquet |

Where OpenObserve is stronger: logs, metrics, traces and real user monitoring in one
binary, SQL over everything, dashboards, alerts, pipelines and a cluster mode for high
availability. It is the closest general backend to Qulight's one-binary setup.
