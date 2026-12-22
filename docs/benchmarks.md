# Footprint benchmarks

What Qulight uses in memory, disk and time, measured on an AWS EC2 `c7i.xlarge` (4 vCPUs,
8 GB) on 15, 16 and 19 December 2026. The tests used synthetic data and made no
model calls. See the [comparison](compare.md) for other tools.

The [search experiment](#text-search) used the default index from f1c033b on 19 December.
The short IDs on this page identify development builds that predate the public Git history.
To check the published search numbers, run `python bench/compare/search/summarize.py`
from the repository root. The [search guide](https://github.com/qualiloop/qulight/tree/main/bench/compare/search)
also shows how to repeat the workload with a current build.

Other measurements come from three dated builds.

- **24c751f:** size, start, disk per span, 50 KB spans and lists over 7 days.
- **d8827ce:** live workload and the [word index](storage.md#word-index).
- **68e5bbd:** adds [deleting stored data](delete.md). The newest figures at 1M.

All are the plain release build (`[profile.release]`: opt-level "s", fat LTO, one codegen
unit). The Linux and Apple silicon release binaries are also built with profile-guided
optimisation ([install](install.md#build-from-source)), which was not measured on this
server.

The footprint suite counts spans plus log records. The separate ID search test counts distinct traces.
Memory is the resident set of the `qulight` process. Ranges are the lowest to the highest
run.

## Results at a glance

| Measure | Value | Build |
|---|---|---|
| Binary (`qulight`, stripped, x86_64 musl) | 8,107,184 bytes | d8827ce |
| Image (`docker save`, gzip) | 4,017,142 bytes | 24c751f |
| Cold start to `/health`, p50: empty, 1M sealed, 10M sealed | 2.29, 5.64, 6.9 ms | 24c751f |
| Idle, empty store | 5,312 to 5,316 KiB | 24c751f |
| Idle, 1M sealed | 6,220 to 6,224 KiB | 68e5bbd |
| Idle, 10M sealed | 6,324 to 6,328 KiB | d8827ce |
| Live phase peak, 1M, 2 runs | 20,488 and 20,664 KiB | d8827ce |
| Live phase peak, 10M, 2 runs | 44,952 and 45,472 KiB | d8827ce |
| Sealed month on disk, 1M | 211,416 KiB | 68e5bbd |
| Sealed month on disk, 10M | 2,063,872 and 2,063,876 KiB | d8827ce |
| Disk per span, about 5 KB spans | 240.6 and 240.8 B | 24c751f |
| Disk per span, about 50 KB spans | 1,138.0 and 1,139.7 B | 24c751f |
| Peak taking in 50 KB spans as fast as possible | 38,912 and 44,172 KiB | 24c751f |
| Ingest, 8 connections | 7,424 and 7,478 spans/s | 68e5bbd |
| Ingest, 32 connections | 22,129 and 22,163 spans/s | 68e5bbd |
| 1M, 31-day lists, usage and "error" search, p99 | 26 to 91 ms | 68e5bbd |
| 10M, 31 days, usage by day and model, p50 / p99 | 731 to 771 / 863 to 990 ms | d8827ce |
| 10M, 31 days, sessions (200 rows), p50 / p99 | 364 to 382 / 554 to 574 ms | d8827ce |
| 10M short traces, 30 rare ID fragments, median / p95 | 43.75 / 46.19 ms | f1c033b |
| 10M short traces, data directory on disk | 904.24 MiB | f1c033b |
| 10M mixed records, data directory on disk | 2,155.51 MiB | f1c033b |

## Good to know before you size a server

- **Search time depends on the text and the file cache.** [ID fragments](#text-search)
  usually rule out many blocks. Common terms can require reading much more content.
  See [how the index works](storage.md#text-search-index).
- **Lists over a whole sealed month at 10M take up to about 1 s** (usage by day and model
  863 to 990 ms p99). At 1M they stay under 0.1 s. While a month of past days is being
  sealed, the slowest take longer: sessions 2.2 to 3.9 s p99 at 1M, usage by day and model
  1.1 to 1.2 s p99 at 10M ([live phase](#live-phase)).
- **Large spans take more memory while they come in:** 38,912 and 44,172 KiB for 50 KB
  spans sent as fast as possible. Up to 28 MiB of requests may be in memory at once
  (`max_inflight_bytes`), on top of the process and the store's buffers.
- **After a large backfill, lists over a month can answer `503 busy`** until each past day
  has its digest ([why](query-api.md#busy-and-cancelled-queries)). In the 10M live phase 31 to
  33 answers in 845 to 848 rounds of queries were refused this way.

Not measured on this server: a restart after `kill -9` with queries running, OTLP/JSON
ingest, gRPC ingest on its own, a full disk and other faults (automated tests cover what
happens to the data then), and the PGO build.

## Machine and method

AWS EC2 `c7i.xlarge`: 4 vCPUs (Intel Xeon Platinum 8488C, 2 cores with 2 threads each),
7.6 GiB of usable memory, no swap, EBS gp disk, Ubuntu 24.04 (Linux 7.0), Docker 29.1.3.
Static musl binaries built in `rust:1.100.1-alpine3.23` on a second server.

The December 15 and 16 footprint runs used an `alpine:3.23` container with a 512 MB memory limit, no swap and no CPU
limit, one step at a time, with nothing else running on the server. The load driver ran in
the same container, so its memory counts towards the 512 MB too. Peaks are the `VmHWM` of
the `qulight` process, reset at the start of each step.

For that suite, a month is 30 past days backfilled at 2,500 spans a second (1,000,118 or 10,000,090 span
equivalents, seed 11), then sealed. The [parts](#parts) section says what each step does.

## Size, start and idle

| Measure | Value | Build |
|---|---|---|
| Binary (`qulight`, stripped, x86_64 musl) | 8,107,184 bytes | d8827ce |
| Image (`docker save`, gzip) | 4,017,142 bytes | 24c751f |
| Cold start to `/health`, empty folder, p50 of 20, 3 runs | 2.29 ms (first start 15.2 to 17.5 ms) | 24c751f |
| Cold start to `/health`, 1M sealed, p50 of 5 | 5.64 ms (slowest 6.00) | 24c751f |
| Cold start to `/health`, 10M sealed, p50 of 5 | 6.9 ms (slowest 8.87) | 24c751f |
| Idle, empty store, 60 s after start, 3 runs | 5,312 to 5,316 KiB | 24c751f |
| Idle 10 s after a cold start, 1M sealed, 2 runs | 6,220 and 6,224 KiB | 68e5bbd |
| Idle 10 s after a cold start, 10M sealed, 3 runs | 6,324 to 6,328 KiB | d8827ce |

## Seal and disk

| | 1M (68e5bbd) | 10M (d8827ce) |
|---|---|---|
| Seal of the month, 2 runs | 70 and 72 s | 612 and 614 s |
| Seal peak | 20,448 and 20,592 KiB | 34,488 and 34,500 KiB |
| Store | 211,416 KiB | 2,063,872 and 2,063,876 KiB |
| Sealed files | 184,220 KiB | 1,799,460 and 1,799,468 KiB |
| Text index (`.pli`) | 6,620 KiB | 65,552 KiB |
| Word index (`.plw`) | 2,884 KiB | 27,880 KiB |

Disk per span, for two corpora of one span size each, sealed, store only, per span
equivalent sent (24c751f, so without the word index, 2 runs):

| Corpus | Disk per span |
|---|---|
| About 5 KB per span (100,193 span equivalents) | 240.6 and 240.8 B |
| About 50 KB per span (20,007 span equivalents) | 1,138.0 and 1,139.7 B |

The synthetic text compresses differently from real prompts, so real numbers will differ.

## Ingest

150,101 span equivalents of about 3.5 KB (the `burst` corpus) as fast as the server takes
them, 68e5bbd, 2 runs:

| Connections | Spans/s | Request p50 / p99 | Peak | Server CPU until the store took it all in |
|---|---|---|---|---|
| 8 | 7,424 and 7,478 | 6.5 to 6.6 / 11.7 to 11.9 ms | 20,272 and 20,428 KiB | 20.3 to 20.4 s |
| 32 | 22,129 and 22,163 | 8.9 to 9.0 / 17.3 to 20.0 ms | 21,216 and 22,096 KiB | 19.1 to 19.3 s |

At 8 connections the server uses about one of the four vCPUs; the rate is set by the wait
for the log's `fdatasync`, not by the CPU. More connections share each sync and take three
times the rate for the same CPU.

50 KB spans (20,007 span equivalents, requests up to 19,398,391 bytes) over 8 connections
as fast as possible, at the default request limits, 24c751f: peak 38,912 and 44,172 KiB
ingesting and 22,348 KiB sealing (2 runs). No request failed; 2 and 5 were sent again after
a `429` or `503`.

## Lists and usage

31-day views on the sealed month, 30 requests each, p50 / p99 in ms (1M: 2 runs, 10M: 3
runs). The last two columns are the [live phase](#live-phase), where the same queries run
while new spans come in and 30 past days are sealed (d8827ce, 2 runs each).

| Query | 1M (68e5bbd) | 10M (d8827ce) | 1M, live phase | 10M, live phase |
|---|---|---|---|---|
| Traces, 50 rows | 24 / 27 | 42 to 45 / 94 to 101 | 24 to 27 / 46 to 73 (7 days) | 75 to 79 / 109 to 123 (7 days) |
| Traces with `status=error` | 27 to 28 / 29 | 176 to 185 / 255 to 266 | 26 to 29 / 27 to 35 | 248 to 254 / 299 to 326 |
| Sessions, 200 rows | 24 to 25 / 26 | 364 to 382 / 554 to 574 | 23 to 25 / 2,158 to 3,906 | 103 to 104 / 778 to 848 |
| Usage by day and model | 87 to 88 / 90 to 91 | 731 to 771 / 863 to 990 | 84 to 93 / 90 to 285 | 823 to 825 / 1,114 to 1,173 |
| Text search "error", 20 rows | 52 to 54 / 54 to 56 | 45 to 48 / 48 to 51 | 52 to 57 / 60 to 67 (7 days) | 93 to 94 / 140 to 142 (7 days) |
| Text search "error", sealed days only | 46 / 48 | 45 to 47 / 46 to 49 | | |

Peak memory of these views on the sealed month (d8827ce): 7,932 to 9,412 KiB at 1M and
11,740 to 25,132 KiB at 10M for lists and usage (sessions of 200 rows the highest), 11,104 to
11,176 and 12,280 to 12,436 KiB for the text search.

The [query mix](#parts) alone on the sealed month (a round a second for 180 s) had no failed
answers and peaked at 14,272 and 14,404 KiB at 1M (68e5bbd, 2 runs) and at 25,032 to
25,256 KiB at 10M (d8827ce, 3 runs). The single views in it, p50 / p95 in ms:

| View | 1M (68e5bbd) | 10M (d8827ce) |
|---|---|---|
| A trace | 1.6 / 8.7 to 9.0 | 1.3 to 1.5 / 4.0 to 4.3 |
| A session as Markdown | 4.8 to 4.9 / 13.2 to 13.4 | 8.4 to 9.0 / 25.4 to 27.2 |
| A session as JSON | 6.8 to 6.9 / 20.8 to 20.9 | 8.6 to 9.2 / 39.0 to 41.3 |
| A session exported as JSON Lines | 5.7 / 20.4 to 20.8 | 7.8 to 8.4 / 41.0 to 42.6 |

### Lists over 7 days

100,014 span equivalents over 7 days, each query 10 times in a row, 24c751f, 2 runs. "Not
sealed" is the same data with sealing held back, read from its rows.

| Request (7 days) | Sealed, p50 / slowest (ms) | Not sealed, p50 / slowest (ms) | Highest peak, sealed / not sealed (KiB) |
|---|---|---|---|
| Traces, 50 rows | 8 / 10 | 57 / 59 | 7,148 / 8,548 |
| Traces with `status=error` | 18 / 19 | 18 to 19 / 687 | 7,084 / 10,116 |
| Traces with a model no span has | 31 / 32 | 28 to 29 / 31 | 7,068 / 7,156 |
| Sessions, 50 rows | 17 / 18 | 17 to 18 / 18 | 7,236 / 7,380 |
| Sessions, 200 rows | 21 / 21 | 20 / 21 | 8,184 / 8,248 |
| Sessions with `status=error` | 13 / 13 | 13 to 14 / 14 | 7,436 / 7,392 |
| Usage | 10 / 10 | 10 / 11 | 6,648 / 6,608 |
| Usage by model | 10 / 11 | 10 / 10 | 6,584 / 6,556 |
| Usage by day and model | 11 / 11 | 11 to 12 / 12 | 6,592 / 6,600 |
| Usage by session | 33 / 34 | 33 to 35 / 35 | 7,788 / 7,728 |
| Text search "error" | 156 to 159 / 163 | 125 / 130 | 11,308 / 9,888 |

## Text search

**How long does it take to find one request in 10 million traces?** In 30 searches
for eight-character fragments of random request IDs, the median was **43.75 ms** and
the 95th percentile was **46.19 ms**. Each search returned the one expected trace in a
single request. This measures rare fragments with the OS file cache available.

[Compare the same searches on other backends](compare.md#search-across-10-million-traces).
The comparison lists the versions, query operators, preparation steps and storage scope.

### A month of short traces

We generated 10,000,000 distinct single-span traces over 30 UTC days. Each prompt
included a random 24-character alphanumeric ID. We sampled an interior fragment from
the middle trace of each day (seed 4212121) and searched all 30 days each time.
The median averages the middle pair. The percentile is observation 29 in sorted order.

| Text | Results requested | Elapsed |
|---|---|---|
| `OzXk7o6g` | One match | 45.96 ms |
| `zqxjvkw` | No matches | 42.26 ms |
| `OzXk7` | Six matches | 179.11 ms |
| `error` | First 100, five pages | 8.97 s |

We also asked Linux to evict sealed data, digest and search index files from the page
cache before two passes with `OzXk7o6g`. They took 999 and 860 ms. Immediate repeats
took 45.83 and 44.87 ms. The storage device could still cache data.

The data directory occupied 904.24 MiB including indexes. Process RSS was 5.93 MiB
ten seconds after startup. It reached 35.76 MiB on the example one-hit request,
35.96 MiB across the 30 one-hit queries and 188.12 MiB across the entire suite, including the common term. RSS excludes the
separate OS file cache. Leave room for concurrent requests when sizing a server.

### Mixed requests

A second generator (seed 11) produced 10,000,090 spans and log records across
1,174,617 traces. Some messages repeat or span multiple chunks. The sealed data
directory occupied 2,155.51 MiB. Idle RSS was 6.13 MiB.

| Text | Results requested | Elapsed |
|---|---|---|
| `3rkLf3VO` | One match | 84.52 ms |
| `zqxjvkw` | No matches | 85.80 ms |
| `3rkLf` | Six matches | 949 ms |
| `3rkL` | First 20 | 1.43 s |
| `zqx` | First 20 | 517 ms |
| `error` | First 100, five pages | 2.08 s |

Each row is an individual observation. A single client used loopback HTTP on the
dedicated c7i.xlarge with gRPC off and no new writes. The December 19
search server ran directly on Ubuntu. Its memory readings are independent of the
512 MB container runs. We added curl request times
across cursor pages, excluding the gaps between commands. The server checks content,
retrieves summaries and sorts the results. The two common-term queries stop after
100 results. Each query starts with a reset Linux RSS high-water mark. Disk figures
come from allocated blocks for the full data directory.

See the [generator and query procedure](../bench/compare/search/README.md),
[query timings and memory](../bench/compare/search/results/qulight.log),
[cache passes](../bench/compare/search/results/qulight-cache.log) and
[expected matches](../bench/compare/search/results/queries.txt).

## Live phase

The unsealed backfilled month, new spans at 4 times the month's average rate and a round of
queries every 2 s, while the 30 past days are sealed. d8827ce, 2 runs each (about 185 s at
1M, 1,840 s at 10M).

| | 1M | 10M |
|---|---|---|
| Peak | 20,488 and 20,664 KiB | 44,952 and 45,472 KiB |
| Highest 1 s sample | 19,724 KiB | 43,332 to 44,212 KiB |
| 1 s samples over 40 MiB | 0 | 6 and 9 of 1,840 to 1,842 |
| 30 past days sealed | 66 to 72 s | 1,718 to 1,719 s |
| Failed answers (all `503 busy`) | 1 in 91 to 93 rounds | 31 to 33 in 845 to 848 rounds |
| Ingest latency, p50 / p95 | 3.1 / 104 ms | 3.6 to 3.7 / 6.2 to 6.3 ms |
| Query mix afterwards, peak | 15,236 to 15,332 KiB | 22,876 to 23,072 KiB |
| Idle 60 s after that | 8,108 to 8,284 KiB | 14,488 to 14,528 KiB |

## Recorded traffic

Recorded requests of demo agents built with several SDKs (scrubbed), repeated 100 times with
new ids, 3 days back: 25,900 requests, 212,915,900 bytes, 65,000 spans, over OTLP/HTTP and
gRPC, sealed after 1 minute. Then 20 runs of each list over 30 days. d8827ce, 2 runs.

| | |
|---|---|
| Sent (requests per s), failed | 191.4 and 191.5, 0 |
| Store after the seal | 3,776 and 3,784 KiB |
| Peak | 20,132 and 20,176 KiB |
| Traces, p50 | 8.1 to 8.5 ms |
| Error traces, p50 | 6.9 to 7.0 ms |
| Sessions, p50 | 2.6 ms |
| Usage by day and model, p50 | 2.3 to 2.4 ms |

The client sends one request at a time, which sets the rate.

## Raw results

In [bench/footprint/results/](../bench/footprint/results/):

- 24c751f: [size, start and idle](../bench/footprint/results/aws-headline-short.jsonl),
  [1M, disk per span and 7-day lists](../bench/footprint/results/aws-headline-1m.jsonl),
  [10M](../bench/footprint/results/aws-headline-10m.jsonl).
- d8827ce (the lines with `"build":"after"` or `build=after`):
  [1M](../bench/footprint/results/word-index-aws-ab-1m.jsonl),
  [10M](../bench/footprint/results/word-index-aws-ab-10m.jsonl),
  [recorded traffic](../bench/footprint/results/word-index-aws-replay.log).
- 68e5bbd (the lines with `"build":"after"`; `before` there is d8827ce):
  [1M](../bench/footprint/results/deletes-aws-1m.jsonl), with the runs behind the
  [delete measurements](delete.md#measurements).

The other files there are from development runs on other machines; no figure on this page
comes from them.

## How to run

The suite lives in `bench/footprint/`. It needs Docker and bash (Linux, macOS, or Git Bash
on Windows) and installs nothing on the host.

```sh
bench/footprint/run.sh                          # everything (several hours)
bench/footprint/run.sh binary cold disk burst   # the short parts, about 20 minutes
bench/footprint/run.sh month1m                  # one part
KEEP=1 bench/footprint/run.sh month1m           # keep the Docker volumes afterwards
CPUS=1 bench/footprint/run.sh burst             # limit the container to one CPU
```

`run.sh` builds static musl release binaries of `qulight`, `qulight-corpus` and the
driver `plbench` in the pinned Rust image, builds the container image from that binary
(`BINARY=prebuilt`), then runs `suite.sh` in the 512 MB container. It writes
`bench/footprint/results/<name>.json`: the machine, then one object per step. It removes
its containers, image and volumes at the end (`KEEP=1` keeps the volumes).

| File | What it does |
|---|---|
| `run.sh` | Host side: build, image size, the measurement container, results, clean up |
| `build.sh` | In the Rust image: static musl builds into a Docker volume |
| `suite.sh` | In the 512 MB container: the parts below |
| `ci.sh` | The short regression gate CI runs |
| `driver/` | `plbench` (own Cargo workspace): load, queries, memory sampling, timing |

`plbench send` sends OTLP protobuf, read from corpus files or generated on the fly
(`qulight_corpus::volume::stream`, so a 36 GB month never touches the disk), at a fixed
rate in span equivalents (spans plus log records) per second or as fast as the server
takes it. It retries 429 and 503 answers like an OTLP exporter does. Requests go without a
key to `127.0.0.1`, which `qulight serve` takes in its default `auth = auto` mode.
With `--proto grpc` it sends the same requests as OTLP/gRPC over HTTP/2 (one connection
per sender) and retries `RESOURCE_EXHAUSTED` and `UNAVAILABLE` the same way. The `grpc`
part runs the same loads over both protocols; the `faults` part also has the steps `crash`
(kill -9 during ingest) and `torn` (a cut-short frame at the end of the log), picked with
`FAULT_PARTS`.

## Parts

- `binary`: size of the static binary and of the container image built from it.
- `cold`: 20 starts on an empty data folder, timed from `exec` to the first `200` from
  `/health`, and to the log line saying the span store is open (`to_store_open`: the day
  folders open in the background after `/health` answers, and queries wait for them);
  then a server left alone for 60 s. The month parts' cold starts record the same two
  times.
- `disk`: the two storage bake-off corpora (about 5 KB and 50 KB of OTLP protobuf per
  span, 100,193 and 20,007 span equivalents over 3 and 1 days), sent with 8 connections,
  sealed (`QULIGHT_SEAL_AFTER_MINUTES=0`, `QULIGHT_SEAL_IDLE_MINUTES=0`), then the
  bytes in `store/` divided by the spans the store holds (from `/api/v1/usage`).
- `burst`: the realistic mix (text scale 25, about 3.5 KB of protobuf per span
  equivalent): 5,000 span equivalents per second for 60 s on disk and 30 s on tmpfs, then
  as fast as possible with 8 and 32 connections (150,000 on disk, 60,000 on tmpfs).
- `lists`: 100,014 span equivalents over the 7 past days. Each list and usage query 10
  times in a row (traces, with `status=error`, with a model no span has; sessions with 50
  and 200 rows and with `status=error`; usage in total, by model, by day and model and by
  session; a text search, and the same search with `to` set to today, so over past days
  only), once on the sealed days (read from their digests) and once on the same data with
  sealing held back (read from the rows). Peak memory per query.
- `month1m`, `month10m`: a month at 1M or 10M span equivalents, in three phases:
  1. Backfill: 30 past days at up to 2,500 span equivalents per second, with sealing held
     back (`QULIGHT_SEAL_IDLE_MINUTES=100000`), then wait until the store has caught up
     with the write-ahead log.
  2. Live: restart with default settings. Today's traffic at 4 times the monthly average
     rate (1.54 and 15.4 spans/s), the query mix below every 2 s, while the 30 past days
     seal (default: one hour after the day ends and 10 minutes after its last write). This
     phase gives the live phase peaks. It ends 120 s after every past day is
     sealed, or after `SEAL_TIMEOUT` seconds (default 7,200). A past day that keeps
     getting late spans seals `seal_max_wait` (60 minutes) after the first of them.
  3. After: 300 sessions as Markdown and as JSON, 60 s idle, the query mix alone for
     180 s, a 20 s burst, `kill -9`, a restart that replays the log while the query mix
     runs for 90 s, 5 cold starts with the month stored, and the size on disk.

  `MONTH_TEMPLATE=make` (with `KEEP=1`) stops after the backfill and keeps the store in
  the disk volume; `MONTH_TEMPLATE=use` starts the live phase from a copy of it, so two
  builds are measured on the same backfilled month and the long backfill runs once.
  `MONTH_LISTS=1` adds each list and usage query over 31 days, once, after the idle step.

- `encodings` (not in the default run): a burst corpus (60,016 span equivalents) and a
  50 KB span corpus (2,038), written as protobuf and OTLP/JSON, each sent as protobuf,
  protobuf with gzip, protobuf with zstd, JSON and JSON with gzip (`ENCODINGS`), 8
  connections, as fast as possible, each on a new data folder (`plbench send --body json
  --encoding gzip`; the driver compresses in its feeder thread).
- `iso10m` (not in the default run): the 10M month taken apart. Backfill with sealing
  held back, 5 cold starts with nothing sealed, the query mix alone with sealing held back
  (`ISO_QUERY_SECS`, default 600 s), then sealing alone with no queries, then cold starts,
  idle, the list part and the query mix on the sealed month. `ISO_REUSE=1` starts from the
  store an earlier `iso10m` run left in the disk volume (with `KEEP=1`) instead of filling
  a new one, and keeps it.

The query mix, one round at a time (each request waits for the one before): traces of the
last 7 days (50 rows), a trace, a session as Markdown, the same session as JSON, its JSONL
export; every 5th round also traces with errors over 31 days, sessions over 31 days
(200 rows) and usage per day and model over 31 days; every 10th round a text search over
7 days. The driver gives up on a request after 120 s.

## CI gate

When **Footprint benchmarks** is selected, `ci.sh` runs in the `packaging` job of
`.github/workflows/ci.yml` on the static binary
taken out of the image (a few minutes on a GitHub Linux runner). It fails the build when a
number goes over its limit:

| Measure | Limit |
|---|---|
| Binary size | 9 MiB (9,437,184 B) |
| Cold start to `/health`, p50 of 10 | 100 ms |
| Idle RSS after 5 s | 6,144 KiB |
| Peak RSS, 30,000 span equivalents at full speed, 8 connections | 32,768 KiB |
| Sealed store per span, 10,000 span equivalents of about 4 KB | 300 B |
| Session as Markdown, p95 of 100 | 250 ms |

It also fails when a day is not sealed within 300 s, when the server refuses a request, or
when a step fails. The table goes to the job summary and the JSON is uploaded as the
`footprint-ci` artifact. Run it locally with
`bench/footprint/ci.sh <qulight> <plbench> [out.json]` (needs `curl` and `jq`).
