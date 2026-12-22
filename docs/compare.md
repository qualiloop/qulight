# How Qulight Observability compares

This page puts Qulight Observability next to self-hosted LLM observability tools
and next to general OpenTelemetry tracing backends. Every number is
either measured by us in the studies below or published by the
other project (linked, read on 8 December 2026). Anything else is marked "not measured" or
"not published".

Qulight Observability does one thing: it stores and shows traces of LLM calls and AI
agents, with as little memory and disk as we can manage. Most of the tools below do more
(evaluations, prompt management, datasets, dashboards for all your services). If you need
those, they are the better choice, and each page says so plainly.

One page per tool: [Langfuse](compare/langfuse.md), [Arize Phoenix](compare/phoenix.md),
[Opik, Helicone, OpenLIT and Lunary](compare/llm-tools.md),
[Jaeger, Tempo, SigNoz and OpenObserve](compare/otel-backends.md).

[Jump to the 10 million trace search results](#search-across-10-million-traces)
for query latency, peak process memory and disk. The first table covers ingest.

## Measured

Measured by us on 15 and 16 December 2026 on one cloud server: an AWS EC2 `c7i.xlarge` (4
vCPUs, 8 GB of memory, network SSD disk, Ubuntu 24.04, Docker 29.1.3), with nothing else
running on it. Each tool ran three times, one at a time, with the same spans. The table
shows the middle value of the three runs; the [spread](#spread-over-three-runs) is below.

| | Qulight Observability | Langfuse v4 | Arize Phoenix 22 | Jaeger 2.23 (in memory) | Tempo 3.0 with Prometheus and Grafana |
|---|---|---|---|---|---|
| Containers | 1 | 7 | 1 | 1 | 3 |
| Images to pull | 4.0 MB | 998.3 MB | 331.6 MB | 56.7 MB | 663.4 MB |
| Start to ready | 0.4 s | 38.0 s | 24.4 s | 0.9 s | 1.2 s |
| RAM idle | 4.3 MiB | 2,393 MiB | 600 MiB | 64.8 MiB | 646 MiB |
| RAM under load, peak | 15.1 MiB | 4,375 MiB | 981 MiB | 825 MiB | 909 MiB |
| RAM under load, mean | 11.8 MiB | 4,035 MiB | 948 MiB | 536 MiB | 774 MiB |
| CPU under load, mean (100% is one core) | 10% | 162% | 79% | 3% | 7% |
| RAM in the 15 minutes after, mean | 8.5 MiB | 3,082 MiB | 974 MiB | 714 MiB | 658 MiB |
| Spans taken (request accepted), of 100,003 | all | all | all | all | all |
| Spans stored | 100,003 | 100,003 | 99,987 | not counted | not counted |
| Spans a second taken (500 offered) | 500 | 500 | 171 | 500 | 500 |
| Disk per span, all volumes | 395 bytes | 9,418 bytes | 7,972 bytes | none, lost on restart | 289 bytes, long values cut |

Read these with the numbers:

- **Langfuse** ran on less than it asks for (at least 4 cores and 16 GiB; this server has 4
  vCPUs and 8 GB) and still kept up with the 500 spans a second we sent. Its numbers may
  look different on a server of the size it asks for. Its disk number includes the raw
  events it keeps in object storage and ClickHouse's own logs; its two span tables alone
  are about 1,240 bytes a span ([details](compare/langfuse.md)).
- **Phoenix** ran on SQLite, its default. It took every span, but at about 171 a second:
  it answered `503` until it caught up, and our driver retried. On Postgres it was
  a little faster and used more disk (see [other setups](#other-setups)).
- **Jaeger** kept everything in memory, its quickstart default, so it has no disk number.
  With Badger, the disk store from its own examples, see [other setups](#other-setups).
- **Tempo** cut attribute values over 2,048 bytes, its default, so it stored less text than
  the others: 23,424 span attributes and 552 event attributes in every run. That is why it
  uses less disk per span than Qulight here. With the limit off, it used 620 bytes a span
  ([other setups](#other-setups)). Most of the memory is Grafana
  ([details](compare/otel-backends.md#grafana-tempo)).
- **Phoenix stored 99,987 of the 100,003 spans** in every run, while every request was
  answered `200`. We did not save its log in these runs. In a separate run on an AWS
  `m7i.2xlarge` on 9 December, also 16 short, its log had 16 "Span insertion failed" errors
  ([log lines](../bench/compare/results/ec2/phoenix-2-insert-errors.txt)).
- **CPU** is the mean of what `docker stats` reports during the load, summed over the
  tool's containers; 100% is one full core, and the server has 4. Jaeger in memory and
  Tempo used less CPU than Qulight under this load (3% and 7% against 10%).

### Spread over three runs

Lowest to highest value of the three runs.

| | Qulight Observability | Langfuse v4 | Arize Phoenix 22 | Jaeger 2.23 (in memory) | Tempo 3.0 with Prometheus and Grafana |
|---|---|---|---|---|---|
| Start to ready (s) | 0.4 to 0.7 | 35.8 to 50.6 | 18.7 to 24.5 | 0.9 | 1.2 to 1.4 |
| RAM idle (MiB) | 1.7 to 4.5 | 2,390 to 3,127 | 478 to 602 | 63.8 to 65.5 | 518 to 662 |
| RAM under load, peak (MiB) | 11.7 to 16.4 | 4,288 to 4,768 | 855 to 982 | 811 to 842 | 750 to 914 |
| RAM under load, mean (MiB) | 8.3 to 11.9 | 3,908 to 4,353 | 824 to 949 | 531 to 538 | 637 to 794 |
| CPU under load, mean (%) | 9 to 10 | 160 to 164 | 78 to 79 | 3 | 7 to 8 |
| RAM in the 15 minutes after (MiB) | 5.0 to 8.6 | 3,075 to 3,781 | 855 to 977 | 712 to 715 | 526 to 670 |
| Spans stored | 100,003 | 100,003 | 99,987 | not counted | not counted |
| Spans a second taken | 500 | 500 | 168 to 172 | 500 | 500 |
| Disk per span (bytes) | 395 | 9,401 to 9,469 | 7,970 to 7,989 | none | 289 |

Round one differed from rounds two and three for Qulight, Phoenix and Tempo (lower memory)
and for Langfuse (higher). The load and images were the same; we did not find why. The
three Qulight peaks were 11.7, 15.1 and 16.4 MiB.

### Other setups

The same load, one run each, on the same server. Next to each, the default setup from the
table above (middle value).

| | Tempo, attribute limit off | Tempo, default | Jaeger with Badger | Jaeger, in memory | Phoenix on Postgres | Phoenix on SQLite |
|---|---|---|---|---|---|---|
| Containers | 3 | 3 | 1 | 1 | 2 | 1 |
| Start to ready | 2.4 s | 1.2 s | 1.1 s | 0.9 s | 24.9 s | 24.4 s |
| RAM idle | 661 MiB | 646 MiB | 68.7 MiB | 64.8 MiB | 676 MiB | 600 MiB |
| RAM under load, peak | 1,617 MiB | 909 MiB | 2,178 MiB | 825 MiB | 1,171 MiB | 981 MiB |
| RAM under load, mean | 1,261 MiB | 774 MiB | 1,455 MiB | 536 MiB | 1,100 MiB | 948 MiB |
| CPU under load, mean | 9% | 7% | 14% | 3% | 93% | 79% |
| RAM in the 15 minutes after, mean | 728 MiB | 658 MiB | 914 MiB | 714 MiB | 1,144 MiB | 974 MiB |
| Spans a second taken | 500 | 500 | 500 | 500 | 176 | 171 |
| Disk per span | 620 bytes | 289 bytes, long values cut | 6,465 bytes | none | 9,561 bytes | 7,972 bytes |

- **Tempo with the limit off** (`max_attribute_bytes: 0` in its settings) cut nothing: its
  metrics showed no cut attributes. This is the like for like disk number: 62.0 MB in all,
  620 bytes a span received, against Qulight's 39.5 MB, 395 bytes a span stored. Its
  memory under load went up, mostly in Tempo itself.
- **Jaeger with Badger** uses Jaeger's own Badger example (a 48 hour retention, as in the
  example) with its folders on a volume. Badger sets aside large files up front: they
  add up to 5.2 GB as `ls` sees them, but only 647 MB are in use on the disk. The disk row
  counts what is in use, divided by the 100,003 spans taken.
- **Phoenix on Postgres** follows the compose file in Phoenix's repository (Postgres 16),
  which Phoenix recommends for production.

## Data in and out

For the measured tools, from each project's docs (links on each tool's page).

| | Qulight Observability | Langfuse v4 | Arize Phoenix | Jaeger v2 | Grafana Tempo |
|---|---|---|---|---|---|
| Licence | Apache-2.0 | MIT, `ee/` folders commercial | Elastic License 2.0 | Apache-2.0 | AGPL-3.0 |
| OTLP/HTTP | protobuf and JSON | protobuf and JSON, own path | protobuf only, on the UI port | protobuf and JSON | protobuf and JSON |
| OTLP/gRPC | yes | no | yes | yes | yes |
| Logs and metrics | both taken | metrics accepted and dropped, no logs | no | no | no (other Grafana tools) |
| GenAI conventions (`gen_ai.*`) | read | read | converted to OpenInference at ingest | stored as plain attributes | stored as plain attributes |
| OpenLLMetry (`traceloop.*`) | read | not listed | not found | plain attributes | plain attributes |
| OpenInference | read | read (`llm.*`, `input.value`) | its own format | plain attributes | plain attributes |
| Read API | REST with OpenAPI, live tail, Langfuse-compatible subset | REST, Observations and Metrics APIs, MCP | REST, Python client | api_v3 (OTLP JSON or protobuf), MCP | trace by id (OTLP), TraceQL search, MCP |
| Export formats | JSON Lines, OTLP/JSON, Parquet, Markdown transcripts | CSV and JSON from the UI; scheduled Parquet, CSV, JSON or JSONL to a bucket | dataframes through the client | OTLP per trace | OTLP per trace; Parquet blocks in storage |
| Evaluations, prompts, datasets | no | yes | yes | no | no |

## Search across 10 million traces

How quickly can you find one request when you have only the middle of its ID?
We searched 30 days of short, single-span traces on an AWS `c7i.xlarge`
on 19 December 2026. Each prompt contained a random 24-character ID. We used
30 eight-character fragments, one from each day, and checked each answer
against the expected trace ID. A separate absent term had to return no hits.

| System | Median (ms) | p95 (ms) | Peak RSS (MiB) | Disk (MiB) |
|---|---|---|---|---|
| Qulight f1c033b | 43.75 | 46.19 | 35.96 | 904.24 |
| OpenObserve 1.2.0 | 664.67 | 762.96 | 998.65 | 1,392.54 |
| Grafana Tempo 3.0.0 | 12,073.91 | 16,706.02 | 5,139.26 | 1,114.04 |
| Arize Phoenix 23.2.0 | 29,944.75 | 30,777.45 | 545.95 | 6,539.09 |
| Langfuse 4.101.0 | 553.84 | 704.60 | See below | See below |

One client made local HTTP requests with no concurrent ingestion. Each system
ran once. Times cover only the 30 hits. The p95 is the 29th sorted time.
The OS could cache files. Preparation and query operators differed, so these
results apply to this particular lookup. The earlier ingest study uses a
different workload. The memory column gives the largest process RSS during the
hit queries, excluding separate filesystem cache. Disk covers allocated space
in the data directory or volume, excluding binaries and container images.

- **Qulight** used the existing compact-index run. A common-term query preceded
  the first fragment. Including other queries raised peak RSS to 188.12 MiB.
  Two reads after requesting file-cache eviction took 999 and 860 ms.
- **OpenObserve** received the prompts over OTLP with synthetic token counts.
  We checked daily counts and time bounds, restarted the service and used
  `ILIKE` on `gen_ai_input_messages` with the result cache disabled. Disk
  use was 1,392.54 MiB before the first query and 1,398.64 MiB afterward.
- **Tempo** ran as a single binary with local storage, without Prometheus or
  Grafana. We sent OTLP and verified 10 million objects across 41 blocks.
  The same process ran the searches after temporary block copies expired.
  TraceQL used a case-insensitive regular expression on `span.input.value`.
- **Phoenix** used GraphQL to check whether `input.value` contained the fragment.
  We loaded the SQLite store offline using a span accepted over OTLP, restored
  the original indexes and checked keys and counts. The first query took 68.18 s.
- **Langfuse** used the v2 observations API with case-sensitive `contains`.
  The endpoint also needed an indexed filter. We supplied `matches` for
  `request`, a word present in every generated prompt. This requires knowing
  a shared word in advance. We populated ClickHouse directly and checked the
  inputs before timing. The server was below the project's recommended memory.

**Langfuse resource scope.** Across seven containers, the peak sampled sum of
process RSS was 3,034.68 MiB and the peak sampled working set was 2,901.50 MiB.
Sampling included the absent term. Summed RSS can count shared pages twice.
The five Docker volumes occupied 11,891.21 MiB including database logs and
system data. Active parts for the two event tables accounted for 1,596.64 MiB.
The fixture omitted raw uploads to object storage, so these figures cannot
predict production storage for an OTLP deployment.

See the [reproduction steps](../bench/compare/search/README.md),
[recorded results](../bench/compare/search/results/) and
[Qulight common-term and cold reads](benchmarks.md#text-search).

## Published

For the tools outside the ingest study. Images are the compressed `linux/amd64` sizes the registry
reports for the tags the default setup uses, summed over the stack.

| Tool | Licence | Containers in the default setup | Images | Hardware the project asks for | OTLP in | GenAI conventions |
|---|---|---|---|---|---|---|
| [Opik](compare/llm-tools.md#opik) | Apache-2.0 | 12 (8 long-running) | about 1,586 MB | not published | HTTP, traces only | yes, and OpenInference |
| [Helicone](compare/llm-tools.md#helicone) | Apache-2.0, in maintenance mode | 1 all-in-one | 3,490 MB | not published | no standard OTLP receiver found; proxy first | not found |
| [OpenLIT](compare/llm-tools.md#openlit) | Apache-2.0 plus an Enterprise build | 3 | about 435 MB | not published | HTTP and gRPC; traces, metrics, logs | yes, built on them |
| [Lunary](compare/llm-tools.md#lunary) | self-hosting needs an Enterprise licence | not public | not public | not published | not published | not published |
| [SigNoz](compare/otel-backends.md#signoz) | MIT plus `ee/` | 5 | about 764 MB | 4 GB for Docker | HTTP and gRPC; traces, metrics, logs | AI view reads them |
| [OpenObserve](compare/otel-backends.md#openobserve) | AGPL-3.0 plus an Enterprise build | 1 | 180 MB | not published | HTTP (own path) and gRPC; traces, metrics, logs | yes |

Sources are on each tool's page. These rows describe the published setups only.

## How we measured

Runs of 15 and 16 December 2026, Qulight built from commit 24c751f. Scripts and raw results:
[bench/compare/](../bench/compare/) (`run.sh` per tool, `series.sh` for the repeated runs,
`spread.py` for the spread, results in `results/aws-c7i/`).

**Machine.** An AWS EC2 `c7i.xlarge` server: 4 vCPUs (2 cores with 2 threads each, Intel
Xeon Platinum 8488C), 8 GB of memory (7.6 GiB usable), no swap, an EBS network SSD, Ubuntu
24.04 (Linux 7.0), Docker 29.1.3 (Ubuntu's package) with the containerd image store,
Compose v5.8.1 and buildx v0.39.1. Nothing else ran on it during the runs; each run started
after the one before had removed its containers and volumes.

**Order.** Three rounds, each running every tool once in the same order (Qulight, Jaeger,
Tempo, Phoenix, Langfuse), then the three other setups once each.

**Setup.** Each tool runs its own default self-host setup, from its quickstart, with the
images listed in [images.json](../bench/compare/results/ec2/images.json), pulled by digest.
What we changed, and why:

- No ports published on the host: the load and the probes run inside the tool's network.
- Langfuse: a project with fixed local keys at first start (its documented `LANGFUSE_INIT_*`
  variables), so spans can be sent without the UI.
- Arize Phoenix: a volume on its working folder, so the SQLite file can be measured (the
  quickstart keeps it inside the container); a local admin secret as the bearer token,
  because version 22 turns authentication on by default; its usage telemetry off.
- Grafana Tempo: its single-binary example with Tempo, Prometheus and Grafana, without the
  example's demo load generator, Alloy pipeline and test client.
- Jaeger: the getting started command as is, which keeps spans in memory only.
- Qulight Observability: the install page's `docker run`, with a key (`qulight key
  create`), since a container listens on all interfaces and keys are then required. Built
  from this repository's source at the time of the runs.

**Load.** The same 100,003 spans for every tool and every run: generated by
`qulight-corpus` (seed 11, the realistic mix of LLM calls, agents and coding agents, with
prompts and answers on the spans), sent as OTLP/HTTP protobuf by our driver (`plbench
send`), 4 connections paced at 500 spans a second, 21,577 requests and 408,468,156 bytes on
the wire (about 4.1 KB per span). Timestamps spread over the 3 days before the run. That is
about 3 days of a project with 1 million spans a month, sent in about 3 minutes. Spans
only: log records and metrics were left out because Langfuse, Phoenix, Jaeger and Tempo do
not take them. The driver retries `429` and `503` answers like an OpenTelemetry exporter
does, up to 60 times 50 ms apart.

**Taken and stored.** "Taken" counts the spans in requests the tool accepted. "Stored" is
the tool's own count afterwards. For Jaeger and Tempo we only read how many spans were
received, not how many were stored. Every span in the load has its own id.

**Memory and CPU** are what `docker stats` reports for each container (memory is the
cgroup's memory less its inactive file cache; CPU is in percent of one core), summed over
the tool's containers and sampled every 2 to 3 seconds. "Idle" is 60 seconds starting 2
minutes after the tool answered its health check, with no data; for Langfuse, 5 minutes starting 10 minutes after, since it keeps
working for some minutes after its first start. "Under load" runs from the first span sent
until the tool's stored count has not changed for 60 seconds. "After load" is the 15
minutes after that, with no traffic.

**Disk** is `du -sb` of each data volume at the end of those 15 minutes (for Qulight,
once its past days were sealed; for Jaeger with Badger, the blocks in use, `du -sk`, see
above), divided by the spans the tool reports as stored (for Tempo,
as received; for Jaeger, as taken). **Start to ready** is from `docker run` or `docker compose
up -d` (images already pulled) to the first `200` from the tool's health endpoint, polled
through `docker exec` about five times a second; it includes creating the containers and,
on a first start, the database setup.

**Image sizes** are the compressed sizes of the pulled images (what a pull downloads), read
from Docker for the same digests ([images.json](../bench/compare/results/laptop/images.json));
Docker Engine on the server reports the unpacked size instead. Qulight's image was built on
the server; the table shows the gzip of `docker save` (4,017,142 bytes).

The numbers for Qulight here come from `docker stats`, like the others. The
[benchmarks](benchmarks.md) page reads the process's own resident memory instead, in a
512 MB container, so its numbers differ a little.

## What Qulight Observability does not do

So that nobody has to find out the hard way:

- No evaluations, prompt management, datasets, experiments or playground. These are out of
  scope.
- No user accounts or roles: projects and API keys only.
- One process on one machine. No clustering or high availability; old days can be tiered
  to S3-compatible storage ([storage](storage.md#retention-and-tiering)).
- Traces of AI usage only. It is not a general tracing, logging or metrics backend for
  your services.
- Qulight is at version 0.1. Its APIs and storage format may still change.
