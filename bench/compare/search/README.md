# Substring search over 10 million short traces

The [results](../../../docs/benchmarks.md#text-search) cover one local HTTP client,
30 UTC days, no concurrent writers and synthetic data. All times are elapsed
HTTP request times from curl. Read the method for each backend before comparing
results. The [separate ingest test](../../../docs/compare.md) uses a different dataset.

To check the published numbers from the saved results, run this from the repository
root with Python 3. No server or third-party packages are needed.

```sh
python bench/compare/search/summarize.py
```

## Recreate the short prompts

Use a disposable Linux host. In this directory create a Python 3.12 virtual environment
and run these commands. No third-party Python packages are required.

```sh
python3 -m venv --without-pip venv
venv/bin/python corpus.py
cmp expected.txt results/queries.txt
sha256sum corpus.tsv
venv/bin/python summarize.py
```

The TSV SHA-256 is `b20dd4c3a6c517327b6ab34c9c296d8d1f10c92a78b415b715de925dd3b915c9`.
It has one row per span with trace ID, start in milliseconds and prompt. The span ID
is the last 16 hex characters of its trace ID. Each chat lasts 50 ms. There are no
children or additional messages. The order and IDs are reproducible from seed 4212121.
One in five messages contains the word error. The remaining messages use response.

## Qulight

The December 19 run used [generate.rs](generate.rs) to write directly to a fresh
store. To repeat it, copy the generator to `crates/qulight-store/examples/generate.rs`
in a clean checkout, creating that directory first. From the repository root use
a fresh output directory on a local disk with no existing Qulight configuration.
The third argument is UTC midnight on 19 December 2026. Keep the generated data
within retention when running later.

```sh
cargo run --locked --release -p qulight-store --example generate -- ./short-month 10000000 1797638400
cargo build --release --locked -p qulight
target/release/qulight serve --data-dir ./short-month --grpc-listen off --http-listen 127.0.0.1:18435
```

After startup, wait ten seconds. Use the API to verify 10,000,000 traces in
`/api/v1/usage?from=2026-11-19&to=2026-12-19&group_by=none` and record
`du -sk short-month`. For each term use a new curl process for each page of
`/api/v1/traces?from=2026-11-19&to=2026-12-19&limit=20&q=TERM`. Follow
`next_cursor` until exhausted. For the common control stop after five pages.
Reset the foreground server's RSS high-water mark through Linux
`/proc/PID/clear_refs` (value 5) per query and read `VmHWM` from its status file.

The original query sequence was error, OzXk7o6g, zqxjvkw, the remaining hits in
day order and OzXk7. The [log](results/qulight.log) contains compact-index excerpts
from two workloads. The idle line with 925940 KiB of disk starts the short traces.
The first section and the short-normal entries cover the mixed data. Each ids field
is the first 12 digits of the SHA-256 of matching trace_id JSON fields, one per
line with LF endings. The summary script checks these against the known IDs.
The separate [cache log](results/qulight-cache.log) records seconds and physical
read bytes for two pairs of searches. The main run allows the OS to cache files.

Only the 30 distinct one-hit fragments enter the reported median and nearest-rank
95th percentile. The maximum RSS across those queries differs from the peak across
all controls. Process RSS excludes separate filesystem cache. Storage is allocated
disk space for data and indexes, excluding executables and image layers.

## Other backends

These scripts are for a disposable Ubuntu 24.04 benchmark machine with Docker,
curl, GNU coreutils, OpenSSL and a cgroup v2 kernel. They create containers,
volumes and local credentials. Use an isolated host with no other workloads.
Inspect the scripts before running them. Elevated local access is needed to
sample container process memory and read Docker volume sizes. Use a filesystem
with at least 40 GiB free and a separate clean directory per study. Do not copy
an existing service database, credentials or application data into this folder.

Run one backend at a time after creating the TSV and Python environment above.
Inspect the search output in `raw/`, then stop that backend and remove only its
own containers and volumes. All loaders expect empty stores. Keep the
random local auth files private and dispose of them with the test environment.
The clocks need to be close enough to the test month for each retention setting.
Check the query date bounds before adapting this study to new data.

* **Phoenix** uses `flock ~/bench.lock bash run-phoenix.sh`. The fixture loads
  one synthetic span through OTLP, then stops Phoenix and fills two tables in
  the offline SQLite store. It copies the stored shape of that span, changing
  IDs, timestamps and prompt text. It recreates the secondary indexes from
  their original definitions and checks row counts and foreign keys. The
  SQLite journal changes apply only during offline generation. The service
  runs normally for queries. Search uses the Phoenix GraphQL API with a
  condition on `input.value`, requesting span name, time and context IDs.
  Stop and remove the qlc-phx container and qlc-phx-data volume after review.
* **Tempo** uses `flock ~/bench.lock bash run-tempo.sh`. The OTLP/HTTP
  driver sends batches of 1,000, capped at 20,000 spans/s. Allow the blocks
  to flush. The readiness test checks the total number of backend objects,
  ingestion counters, the listed blocks and the first and last trace IDs.
  The test uses TraceQL over `span.input.value` in a single binary with
  local storage. The config allows a month-long backfill and shortens local
  duplicate retention. The server has a 6,400 MiB container limit and 5 GiB
  Go runtime memory target. The qlc-tempo container uses qlc-tempo-data.
  After all results were saved, Docker forced a stop when the 80-second
  shutdown window elapsed. This study did not test recovery of that volume.
* **Langfuse** uses `flock ~/bench.lock bash lf-run.sh`. A control outside
  the measured range verifies the API and supplies the stored event shape.
  The script fills ClickHouse from the TSV, relies on the normal materialized
  view to populate the core table and checks counts and per-day inputs.
  The v4.94.0 Compose file ran app version 4.101.0. The replay
  script pins the image digests recorded during this run. In an exploratory
  check outside the timed series, we found a complete ID with the indexed matches
  operator, but returned zero hits for its eight-character interior. Using
  contains alone returned HTTP 400. To make the search work on this corpus,
  the client combines an input matches filter for the word request, which
  occurs in every generated prompt, with an input contains filter for the
  fragment. It follows every cursor. This requires a common indexed term
  and the exact case. The measurement applies to those conditions.
  This fixture excludes raw MinIO object uploads, so its
  disk use describes a query fixture only. The stack sampler collects the
  cgroup working set (current memory less inactive files) and aggregate process
  RSS roughly every 100 ms, starting before the first query and ending after
  the no-hit query. Shared pages can count more than once in summed RSS.
  Zeros in individual Langfuse memory fields mean no process sample. Use `source ./langfuse.sh noop` then `dc down -v` only
  for this disposable qlc-lf project.
* **OpenObserve** uses `flock ~/bench.lock bash run-oo.sh`. The server
  accepts OTLP/HTTP and maps the input to `gen_ai_input_messages`. Each
  span has fixed synthetic token counts of 38 input and zero output to
  avoid server-side estimation. The loader checks counts for every day,
  restarts the service and queries the traces API with ILIKE and result
  caching off. The qlc-oo container uses qlc-oo-data.

The loaders exercise different write paths. These experiments answer a read
question and give no ranking for ingest speed, ingest RAM or compression on
production data. For a query to count, the returned trace ID must match the
known answer for that exact fragment. One span corresponds to one trace. Each
engine uses its own native response fields and search operator. The client
requests up to 20 hits. Every answer should be a singleton, except for the
negative control. Each backend has a different amount of prior cache activity.

Phoenix and Langfuse use the case as written. Tempo uses a case-insensitive
regular expression and OpenObserve uses ILIKE. The fragment always has the
same case as its source. Phoenix first selected the project, Langfuse checked
all inputs, Tempo checked two trace IDs and OpenObserve restarted after checking
daily counts. The peers start with day indices 15, 0, 29 and then the remaining
days in order, followed by the no-hit control. The first Phoenix query took
68.18 s. Keep that sample in the series.

## Verify and export

Use `venv/bin/python summarize.py` to check the archived `results/` and
`venv/bin/python export.py` to write the matching CSV to stdout. Both reject
unexpected matches, missing fragments, duplicate samples and missing negative
controls. For Qulight the CSV expands the ID from the fixture after checking
its recorded digest. The other APIs return the ID directly.

A new run writes to `raw/` and leaves the archive intact. To check a fresh
backend in a scratch copy, replace that backend's files in `results/` with
its files from `raw/`. Set the version and disk KiB in `results/storage.json`
from that run. For Tempo use the first line of the disk file (total), followed
by backend and live storage for reference. For Langfuse leave disk blank and
copy the matching `stack.jsonl` as well. Never copy authentication files.
