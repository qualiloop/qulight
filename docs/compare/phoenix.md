# Qulight Observability and Arize Phoenix

Arize Phoenix is a source-available LLM tracing and evaluation tool from Arize AI (12,580
GitHub stars on 8 December 2026). It is under the Elastic License 2.0
([LICENSE](https://github.com/Arize-ai/phoenix/blob/main/LICENSE)), which allows self
hosting but is not an OSI open source licence; Arize says it has "no feature gates"
([self-hosting](https://arize.com/docs/phoenix/self-hosting)). Arize AX is its commercial
sibling. See the [ingest method](../compare.md#how-we-measured) and the
[separate 10 million trace search](../compare.md#search-across-10-million-traces).
That search used Phoenix 23.2.0 on SQLite with the original indexes.

## Measured side by side

Measured by us on 15 and 16 December 2026 on an AWS EC2 `c7i.xlarge` server (4 vCPUs, 8 GB),
with the same 100,003 spans sent at 500 a second, three runs each. Middle value of the
three runs, with the lowest and highest in brackets ([method](../compare.md#how-we-measured),
raw numbers in [results/aws-c7i](../../bench/compare/results/aws-c7i/)).

| | Arize Phoenix 22.2.0 (SQLite) | Qulight Observability |
|---|---|---|
| Containers | 1 (SQLite inside) | 1 |
| Image | 331.6 MB | 4.0 MB |
| Start to ready, first start | 24.4 s (18.7 to 24.5), creates its database | 0.4 s (0.4 to 0.7) |
| RAM idle | 600 MiB (478 to 602) | 4.3 MiB (1.7 to 4.5) |
| RAM under load, peak | 981 MiB (855 to 982) | 15.1 MiB (11.7 to 16.4) |
| RAM under load, mean | 948 MiB (824 to 949) | 11.8 MiB (8.3 to 11.9) |
| CPU under load, mean (100% is one core) | 79% (78 to 79) | 10% (9 to 10) |
| RAM in the 15 minutes after | 974 MiB (855 to 977) | 8.5 MiB (5.0 to 8.6) |
| Spans a second it took | 171 (168 to 172) | 500 (the rate sent) |
| Spans taken (request accepted) | all 100,003, in 585 s (580 to 595), after retrying `503` "Server is at capacity" answers | all 100,003 in 200 s |
| Spans stored | 99,987 | 100,003 |
| Disk | 7,972 bytes per stored span (7,970 to 7,989) | 395 bytes per stored span (all three runs) |

Phoenix took spans at about 171 a second on this server, so many requests got
`503` until it caught up; our driver retries each `503` up to 60 times, 50 ms apart, and in
these runs that was always enough. A slower or steadier load fits Phoenix better: 171
spans a second is still about 440 million a month.

Phoenix stored 99,987 of the 100,003 spans, 16 fewer than it took, in every run and on
both databases. We did not save its log in these runs. In a separate run on an AWS
`m7i.2xlarge` on 9 December, where it was also 16 short, we read it: it has 16 "Span
insertion failed" errors (an error while turning a span's attributes into JSON for the
database), while the requests carrying those spans were answered `200`, so a client would
not know ([log lines](../../bench/compare/results/ec2/phoenix-2-insert-errors.txt)). We
did not look into which attribute it could not encode.

**On Postgres** (Phoenix's compose file, Postgres 16, one run): 176 spans a
second, 1,171 MiB peak under load for both containers,
1,144 MiB after, and 9,561 bytes a span on disk. It stored
the same 99,987 spans ([all numbers](../compare.md#other-setups)).

## Setup

Phoenix's Docker guide ([Docker](https://arize.com/docs/phoenix/self-hosting/deployment-options/docker),
read 8 December 2026) is two commands: `docker pull arizephoenix/phoenix` and
`docker run -p 6006:6006 -p 4317:4317 -i -t arizephoenix/phoenix:latest`. That is one
container with SQLite inside it. For production Phoenix recommends Postgres
([architecture](https://arize.com/docs/phoenix/self-hosting/architecture)), which makes
two containers. Phoenix publishes no hardware requirements.

Note that the quickstart command keeps the SQLite file inside the container: it is lost
when the container is removed, unless you mount a volume on the working folder (we did,
to measure it).

Phoenix and Qulight Observability are the closest of the tools here in setup: one
command, one container. The difference is the size of what runs: a 331.6 MB Python image
against a 4.0 MB one.

## Data in and out

| | Arize Phoenix | Qulight Observability |
|---|---|---|
| OTLP | HTTP `/v1/traces` on port 6006 (the UI port), protobuf only; gRPC on 4317; traces only ([configuration](https://arize.com/docs/phoenix/self-hosting/configuration), [code](https://github.com/Arize-ai/phoenix/blob/main/src/phoenix/server/api/routers/v1/traces.py)) | HTTP (protobuf and JSON) on 4318 and gRPC on 4317; traces, logs and metrics |
| Conventions | OpenInference is its own format; GenAI conventions (`gen_ai.*`) are converted to OpenInference at ingest since version 15.10.0 ([release note](https://arize.com/docs/phoenix/release-notes/05-2026/05-15-2026-otel-semconv-conversion)). OpenLLMetry (`traceloop.*`): not found | GenAI conventions, OpenLLMetry, OpenInference, Vercel AI SDK and others |
| Own instrumentation | the OpenInference instrumentation packages for many providers and frameworks | none: uses any OpenTelemetry instrumentation, OpenInference included ([send data](../send-data.md#openinference-arize)) |
| Read API | REST API, including spans in OTLP shape; a Python client that returns spans as dataframes ([REST API](https://arize.com/docs/phoenix/sdk-api-reference/rest-api/overview), [extract data](https://arize.com/docs/phoenix/tracing/how-to-tracing/importing-and-exporting-traces/extract-data-from-spans)) | REST API with an OpenAPI document, live tail |
| Export | through the Python client and REST API; a file export (CSV, JSONL, Parquet): not found | streamed JSON Lines, OTLP/JSON or Parquet; Markdown transcripts ([export](../query-api.md#export)) |

## Where Phoenix is stronger

- **Evaluations, datasets, experiments, prompt management and a playground**, all in the
  self-hosted build. Qulight Observability only traces.
- **Notebooks.** Phoenix runs inside a Jupyter notebook and hands spans to pandas
  directly; it fits a data science workflow well.
- **Instrumentation.** The OpenInference packages are maintained by the same team and
  cover many frameworks.
- **Postgres option** for a shared, backed-up database.

## Where Qulight Observability is stronger

- Less memory and disk for the same spans (table above).
- Full OTLP: OTLP/JSON, logs and metrics too, on the standard port 4318.
- Reads OpenLLMetry and the GenAI conventions directly, not by converting to another
  format.
- Standard file exports (OTLP/JSON, Parquet) from the API.
- Apache-2.0.
