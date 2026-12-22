# Query and export API

`qulight serve` answers a read API on the same port as OTLP/HTTP (4318 by default). It is
open and documented: the OpenAPI 3.1 document is served at `/api/v1/openapi.json` and kept
in the repository as [openapi.json](openapi.json). Both are built from the route table the
server dispatches from, and a test fails when the checked-in copy is out of date
(`QULIGHT_WRITE_OPENAPI=1 cargo test -p qulight-api --test it api::` rewrites it).

All routes answer `GET` only, except the two that delete data (`DELETE /api/v1/traces` and
`POST /api/v1/purge`, see [deleting data](delete.md)).

| Route | What it returns |
|---|---|
| `/api/v1/traces` | Traces, newest first, filtered, paged |
| `/api/v1/traces/{trace_id}` | One trace: spans, content, conversation (`format=markdown` for a transcript) |
| `/api/v1/sessions` | Sessions, newest first, filtered, paged |
| `/api/v1/sessions/{session_id}` | One session: traces, spans, content, full message history (`format=markdown`) |
| `/api/v1/usage` | Token and cost totals, grouped by model, provider, service, source, kind, agent, user, session, day or hour, or by two of them (`group_by=day,model`) |
| `/api/v1/export` | Spans as JSON Lines, OTLP/JSON or Parquet, streamed |
| `/api/v1/tail` | New spans as they are stored, as Server-Sent Events ([live tail](#live-tail)) |
| `/api/v1/me` | The project the key reads, server version and cached [update status](install.md#updates) |
| `/api/v1/openapi.json` | The OpenAPI document (no key) |
| `/api/public/health`, `/api/public/traces/{traceId}`, `/api/public/sessions/{sessionId}` | A Langfuse-compatible read subset |
| `DELETE /api/v1/traces` | Deletes traces by id, by the list filters, or all of the project ([deleting data](delete.md)) |
| `POST /api/v1/purge` | Removes deleted traces from disk now instead of within the hour |

## Keys

Keys have a scope:

| Scope | Send data | Read | Delete |
|---|---|---|---|
| `ingest` (default) | yes | no | no |
| `read` | no | yes | no |
| `full` | yes | yes | no |
| `admin` | yes | yes | yes |

```sh
qulight key create my-app --scope read
curl -H "Authorization: Bearer ql_..." http://127.0.0.1:4318/api/v1/traces
```

Keys made before scopes existed are `ingest` keys, so a key in an application config cannot
read the data back. A key reads only its own project. Send it as `Authorization: Bearer`,
`x-api-key`, or HTTP Basic with the key as user name or password (what Langfuse clients
send). Reads without a key follow the same rule as sending: allowed only when the server
takes data without a key (`auth = auto` with loopback listeners, or `auth = none`), and in
`auto` mode only from this machine. They read the `default` project. Deletes without a key
are allowed only in `auto` mode from this machine, never with `auth = none`; see
[who may delete](delete.md#who-may-delete). A server from before the `admin` scope reads an
`admin` key as an `ingest` key, so it can neither read nor delete with it.

## Filters

Lists, usage and export take the same filters. Repeat a parameter or separate values with
commas to match any of them; write a comma that is part of a value as `\,`
(`model=a\,b`, as `model=a%5C,b` in a URL).

| Parameter | Matches |
|---|---|
| `from`, `to` | Span start time in RFC 3339, a date (`2026-12-05`, UTC midnight) or Unix milliseconds. By default, `to` is 24 hours ahead of the server clock and `from` is seven days before `to`. To match the UI's **7d** view, set `from` to seven days ago or use `--range 7d` in the CLI. |
| `model`, `provider`, `source`, `kind` | Case-insensitive exact match |
| `service`, `name`, `agent`, `user`, `session_id` | Exact match |
| `status` | `error` or `ok` |
| `min_cost`, `max_cost` | USD |
| `min_tokens`, `max_tokens` | Input plus output tokens |
| `q` | Text in the content (messages, tool calls, inputs, outputs). ASCII letters match in any case. |
| `q_all` | More text that must be found too. Each value is its own condition: `q_all=refund&q_all=late` needs both. |
| `q_not` | Text that must not be found. Each value is its own condition. |
| `q_regex` | A regular expression the content must match (Rust `regex` syntax, at most 1,000 characters, no look-around or back-references, so a match takes linear time; `(?i)` ignores case). It is matched against each content item as stored: JSON text of the message, so a quote in a message is `\"`. Each value is its own condition. |
| `q_match` | How `q` matches: `contains` (default) or `word` (see below) |

With `q_match=contains`, `q` matches anywhere, also inside a word: `err` finds `TypeError`.
With `q_match=word`, `q` matches whole words in the same order, with anything that is not a
letter or digit between them ignored: `error` finds `error:` and `Error` but not `errors` or
`TypeError`, and `failed with` finds `failed, with`. A word is a run of ASCII letters and
digits and non-ASCII characters; `_`, `-`, `.` and escapes such as a line break end a word.
Sealed days have separate indexes for word and substring searches.
A `q` with no letters or digits is searched as contains. `q_match` applies to `q`
only: `q_all` and `q_not` always match as contains.

In lists, a trace or session matches when one of its spans matches the span fields
(`model` to `session_id`), and `status`, cost and token bounds apply to its totals. In usage
and export, every filter applies to single spans.

`q_all`, `q_not` and `q_regex` stack on `q` (at most 8 values each). In lists, each condition
holds for the trace or session as a whole: every `q_all` and `q_regex` value is found in one of
its spans (not necessarily the same one), and no span has a `q_not` value. A trace list runs
`q` (or, without `q`, the other filters) as before and then checks each page's rows against the
extra conditions, including spans on later UTC days. A page that drops rows says
`partial: true`, and `next_cursor` goes on as usual, so keep asking until `partial` is `false`.
In export, each condition applies to single spans. Usage does not take text conditions (400).

Tokens and cost count billable spans only, so usage that a span and its parent both report
is counted once. For a trace, the start time determines the range, even if a later span matches the search.

`cost_usd` sums known costs. It is `null` when all billable calls lack a price or usage. Known free calls cost zero. `cost_call_count` includes unpriced calls, and `unpriced_count` counts those missing a price or usage. Check the span flags for the reason. `pricing_incomplete` is true for partial or missing costs and for older summaries without coverage counts.

The `error_count` field counts failed spans. A trace with an explicitly successful root and a failed child has `recovered: true`. The `status=error` filter includes these traces so you can still find the failed steps.

## Lists and cursors

Lists return `{"data": [...], "next_cursor": "...", "partial": false, "search_path": null}`.
`search_path` says how a text search found its rows: `word_index` (a word search of a trace
list), `read` (a contains search, a word search with no words in it, or a session list,
which reads the content of its candidates) or `null` (no `q`). Pass `next_cursor`
back as `cursor` for the next page; `limit` is 1 to 500 (default 50). A cursor names a time and an id, not
an offset, so a page does not shift when new data arrives. Ids are the trace ids (32 hex
characters) and session ids as sent.

A trace list with `q` reads the newest day first. A [sealed local day](storage.md#text-search-index)
can rule out a match or identify a small set of matching traces before Qulight reads
their summaries. Otherwise the search checks the newest 64 candidates first, then
the rest of the day if the page still needs rows. Results stay in time order.

The search stops when the page fills or after about 2 seconds. When the time runs
out, `partial` is `true`, the page may hold fewer
rows than `limit` (even none), and `next_cursor` goes on from where the search stopped,
which may be inside a day: after the last trace read, or at a place inside the files of
the rest of a day. A cursor of the second kind also carries the matches found so far in
that part of the day (at most `limit` plus one), so it is longer, and a key of the search
text: used with another `q`, the page goes on from the cursor's time and id and searches
the rest of that day again for the new text, without the old matches. Used with a smaller
`limit`, a cursor that carries more than `limit` plus one matches drops them and the rest
of the day is searched again. Keep asking until
`partial` is `false` to see every match, in time order and each once; the web UI does this
by itself. A page can advance past a whole day without reading any trace summaries
when the index rules out every match.

A trace is listed under its earliest span. When its spans are stored on more than one UTC
day (a trace running over midnight), the list reads the whole trace so its totals are whole.
Session totals cover the requested range.

A span that arrives in several requests (fragments, or the same span sent again) is listed
and counted once, in lists, views, usage and exports alike, whether its day is sealed or
not. That holds when a fragment is stored on another day than its span (its time falls
after midnight): usage counts the trace again from its rows merged over all days. A usage
range that leaves out the fragment's day counts the span with its own fields only.

### Day digests

When a day is sealed, the store also writes a small digest of it: for each trace its time
range, name and session, and per combination of span fields (session, name, service,
source, kind, provider, model, agent, user), UTC hour and error status the number of spans
and model calls, billable tokens and cost. Lists and usage read sealed days from their
digests, a few bytes per trace, and only the days not sealed yet (today, and late data)
from the span rows. Answers are the same either way; a span whose fields a filter cannot
tell from the digest (a time range that cuts through one hour of one trace, or cost and
token bounds on single spans in usage) is read from the rows.

Each sealed day also has totals: the digest summed per combination of span fields, hour
and error status, with the list of traces that have such spans (see
[storage](storage.md#digests-and-totals)). Usage and session lists read those instead of
every trace: a month of usage reads 31 small files. Traces are still counted once per
group: within a day by their position in the digest, and by id for the few traces stored
on more than one day. Trace lists with span field filters (a model, `status=error`) read
only the digest blocks that hold matching traces. Totals are used when the range takes
whole hours of the day and the day has nothing besides its sealed file; otherwise the day
is read from its digest or rows as before.

A past day that is over but not sealed yet (a backfill, late data) gets a digest and
totals before its seal, and is read from them like a sealed day.

## Trace and session views

The store keeps each message once per project and day, and spans refer to messages by
hash. The views keep that shape:

- `content`: every distinct item once (messages, system prompts, tool definitions, tool
  calls, free-form inputs and outputs), each with its content hash as `id`;
- `spans`: each span's fields, with `input`, `output`, `system`, `tool_call` and so on as
  indexes into `content`;
- `threads`: the conversations rebuilt in order. A model call whose input continues a
  thread extends it with the new messages and the reply; a call that starts over (a
  sub-agent, a new conversation, a compacted history) starts a new thread; a call that
  repeats an earlier one adds nothing. In a chat recorded as user prompts only (coding
  agents' prompt events), every prompt is shown in one thread, a prompt typed again
  included; two records of the same prompt in one turn (same prompt or turn id, or
  within 2 seconds) are shown once. A tool result that a request sends twice (as a tool
  message and inside a user message) is shown once, also when the two came in two
  requests.

Some span fields can be unknown, and then they are `null` with a flag in `flags` that
says why:

| Flag | Meaning |
|---|---|
| `missing_usage` | A billable model call supplied neither usage nor a price. Its cost is unknown. |
| `no_price` | The span has token usage but no price is known for its model: `cost_usd` is `null`, not 0. Totals and usage add up the known prices only. |
| `no_end_time` | The span was sent without an end time: `end_time`, `end_unix_nano` and `duration_ms` are `null`. |
| `no_start_time` | The span was sent without a start time: `start_time` is its end time, or the time it was received. |
| `start_clamped` | The span was sent with a start more than a day after it was received (a clock far off): its times were moved back to the time received, keeping its duration. The times as sent are in `metadata.attributes` as `sent_start_unix_nano` and `sent_end_unix_nano`. |

Two spans of one trace sent with the same span id but another name, parent or start time
are kept as one span (the one that ended first). The other one's fields are kept as an event
named `qulight.same_id_span` on it, and the store counts such spans (`same_id_spans` in
`GET /v1/storage`) and logs a warning at most once a minute. Live tail events have `duration_ms` and `cost_usd`
`null` in the same cases.

So a k-turn conversation is k messages in the answer, not k^2. `format=markdown` gives a
transcript: summary, the conversations, then a table of spans. A view holds at most 24 MiB
of distinct content and answers with at most 24 MiB in every format (JSON, Markdown and
the Langfuse shapes, which write content out per span); larger traces or sessions answer
413 and can be streamed with the export.

### Session views in pages

A long coding agent session can hold tens of MB of content. `GET
/api/v1/sessions/{session_id}?limit=N` reads it in pages (JSON only), and the web UI reads
every session that way:

- a page holds whole traces, in start order: at most `limit` of them (1 to 10,000), and
  fewer when their content and span fields would pass 8 MiB (a third of the view bound).
  A page of one trace may hold up to the view bound;
- `session` and `traces` are those of the whole session on every page;
- `spans` are the page's spans, and `content` the items they refer to (indexes are per
  page; an item on several pages has the same `id` on each);
- `threads` are the conversations of the whole session, each in its place on every page,
  with the messages that the page's spans added to it (a thread may be empty on a page).
  Put each thread's messages of all pages one after the other to get the whole thread;
- `next_cursor` names the next page (pass it as `cursor`), `null` on the last page.

Each page reads the whole session (the conversations are rebuilt from every message's
identity) but keeps only its own traces' content, so memory stays at the session's span
fields, a few bytes per content item, and the page. A session whose span fields alone
pass the view bound, or a single trace over it, still answers 413: stream it with the
export.

## Usage

Usage totals exclude synthetic `qulight init check` spans under `qulight-init/` by default. Filter by their exact service to include them. They stay available in trace lists, exports and direct lookups.

`group_by` takes one field, or two separated by a comma. With two, each group has `key`
(the first field) and `key2` (the second): `group_by=day,model` gives the cost of each model
on each day in one pass. The web UI draws its table of models per day from that.

`group_by=none` gives one group for everything, and then `total` also has `trace_count`: the
number of traces with a span in the range that the filters select, each counted once. It is
read from the same per-day totals as the rest of usage, so it costs what a usage request
costs (a month reads 31 small files). With a cost or token bound it counts traces that have
such a span, which is not what a trace list with that bound shows (bounds apply to a trace's
totals there). The web UI uses it for the number of traces in a range when the filters count
the same in both, and the CLI's `qulight usage` prints it.

An answer has at most 100,000 groups. The query stops as soon as a range has more and
answers `413` (narrow the range or group by something coarser), so it never holds more
than that.

## Busy and cancelled queries

- Before a trace list, session list or usage query takes a query slot, it checks the
  days in range and applies the acknowledged write-ahead log. One list at a time does
  this. If queueing and catch-up take more than 5 seconds together, the response is
  `503` with `"code": "busy"` and `Retry-After: 5`. Retry the same request. A query
  that timed out or lost its client stops replay at a record boundary. New writes
  during the query can appear in results, but the query does not wait to replay them.
  The separate wait for multi-day reads below has its own limit. If new data arrives
  while a list waits for a slot and it now needs a multi-day read, it also returns
  `503` so a retry can request the correct slot.
- A list or usage query that reads two days or more that are not sealed yet (from their
  span rows: today and late data are read that way too, but they are one day) runs alone,
  and not while the store builds a day's digest (when sealing, or before it). The store
  goes first: while past days wait for their digest (a backlog after a backfill, or after
  sealing was held back), such queries do not start. Another such query waits up to 5 s,
  then gets `503` with `"code": "busy"` and `Retry-After: 5`. A digested day is read from
  its digest, so once the backlog is done those queries are fast. The backlog is digested
  newest day first: a list of the last few days stops waiting once those days have their
  digests, before the older days are done. Lists and usage of sealed days, views, exports and the tail are not
  held up. Most of the time only today is not sealed; many days stay unsealed only while a
  large backfill is sealed, or when sealing is held back.
- At most 4 queries read the store at once; more wait.
- A storage failure answers `500` with `"code": "storage_error"` and a message that gives
  only an error id; the server log (stderr) has the full error under that id. File paths
  and object store messages stay on the server.
- A query stops when its client goes away (closes the connection), so a client that gives
  up does not leave work running.

## Live tail

`GET /api/v1/tail` streams the project's new spans as Server-Sent Events
(`text/event-stream`), in the order the store adds them, whatever their start time. It
takes the span filters of a list (`model`, `provider`, `service`, `source`, `kind`, `name`,
`agent`, `user`, `session_id`, `status`, cost and token bounds) but not `from`, `to` or `q`.

```sh
curl -N -H "Authorization: Bearer ql_..." "http://127.0.0.1:4318/api/v1/tail?kind=llm"
```

```
retry: 2000
: open

event: spans
data: [{"trace_id":"...","span_id":"...","parent_span_id":null,"session_id":"...","name":"chat gpt-4o","kind":"llm","model":"gpt-4o","provider":"openai","service":"shop","source":"otel-genai","status":"ok","start_time":"...","duration_ms":812.0,"input_tokens":12,"output_tokens":5,"cost_usd":0.0001}]
```

- An event holds up to 500 spans (no content, no metadata; read the trace for those) and
  events come at most every 250 ms, so a burst is a few events, not thousands.
- Each tail has a queue of 4,096 spans. A client that reads too slowly loses spans and gets
  `event: lost` with `data: {"spans": n}`; the server never waits for it.
- A comment line every 15 s keeps proxies from closing the stream and lets the server notice
  a client that went away. A stream ends after 10 minutes; `EventSource` and the web UI
  reconnect by themselves (`retry: 2000`).
- At most 32 tails at a time over all projects; more get 503. Shutting the server down ends
  every tail.
- Browsers cannot send headers with `EventSource`; the web UI reads the stream with `fetch`
  so it can send the key.

Nothing is spent while nobody is listening: the store tells the API about each span it adds,
and with no tail open that is one atomic read per span.

## Export

`/api/v1/export` streams every span the filters select with its content, oldest day
first (spans within a day are not sorted), in 64 KiB chunks. With `trace_id` or
`session_id` and no time range it exports the whole trace or session. Both take several ids
(repeated or comma-separated, at most 500): the spans of each trace or session, one after
the other. The web UI exports the rows checked in a list this way.

| `format` | Output |
|---|---|
| `jsonl` (default) | One span per line, content inline |
| `otlp` | One OTLP/JSON `ExportTraceServiceRequest`. Columns become `gen_ai.*` attributes, content becomes `gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.system_instructions` and `gen_ai.tool.definitions` (JSON strings, OpenTelemetry GenAI conventions). Any OTLP receiver takes it, Qulight included. |
| `parquet` | One row per span, 24 columns (ids, names, model, provider, times as UTC nanosecond timestamps, tokens, cost, metadata and content as JSON text, `cost_known` set to 1 for a known price or 0 for a missing price), zstd pages, row groups of about 4 MiB. Read with DuckDB, pandas, Polars, Spark or any arrow reader. |

A failure in the middle of a stream cannot change the status any more, so the server
aborts the response instead of ending it: HTTP/1.1 clients see an incomplete chunked body
(curl exits with an error, a browser download fails), HTTP/2 clients a reset stream. A
body that ends normally is complete. The cause goes to the server log under an error id.

## Langfuse-compatible subset

`GET /api/public/traces/{traceId}` and `GET /api/public/sessions/{sessionId}` answer in the
Langfuse public API shapes, so tools built for Langfuse can read Qulight Observability by
pointing their host at the server and using a Qulight key as the secret key. Spans map to
observations: `GENERATION` for model calls and embeddings, `EVENT` for events, `SPAN` for
the rest. Lists, scores, prompts and writes are not provided.

## Memory

Lists read the store one UTC day at a time without content. Usage and session lists hold
a sealed day's totals (unpacked) and, for
usage, 8 bytes per pair of group and trace of the day. For other lists, a sealed day means
its digest (its compressed bytes and one block of 2,048 traces at a time) and 16 bytes per
trace of the day; for a day not sealed yet, that day's trace or session summaries (a trace
list keeps only counts per trace, about 100 bytes, and reads names for the traces that make
the page) and one row group. Rows of one span stored apart (content sent as log records,
or a span sent again) wait only until the last of them is read. A trace list keeps about
twice the page's worth of candidates per day; a session list keeps the sessions that may
also be on older days of the range until those are read (with a text search or `q`, all
of them, at most 200,000). Usage counts each trace once per group: per day, and over the
whole range only for traces stored on more than one day. Whether another day holds a
trace is first asked of fuse filters, then settled by the digest of a sealed day or the
row keys of a part file, so filter false positives cost a read, not a wrong answer. Text
search can skip a sealed day if its index and candidate blocks rule out a match.
The [substring index](storage.md#text-search-index) covers four-byte sequences.
Shorter queries read content directly. A word search uses a filter of the
block's words instead (see [storage](storage.md#word-index)); a day sealed before the word
index existed uses the text index with the longest word. Part files and the write buffer are read whole. Export holds one row group, the
content of its rows and bounded caches. At most 4 queries read the store at a time; more
wait.

Limits that bound query memory (see [Busy and cancelled queries](#busy-and-cancelled-queries)):
a query stops when its client goes away, checked per row group and per file, so an
abandoned 31-day read stops within one group; only one query at a time reads several
unsealed days from their rows; a session list checks older days exactly, so a filter false
positive does not keep a session in memory; usage stops at 100,000 groups as soon as it
gets there, and writes its answer one group at a time, so it holds the groups' counts and
the answer's bytes, not a JSON tree of every group. A month at 10M spans has more than
100,000 sessions in the synthetic data of our [benchmarks](benchmarks.md), so usage by
session over it is refused with `413`: ask for fewer days.

## Measurements

Measured on an AWS EC2 `c7i.xlarge` (4 vCPUs, 8 GB) in a container with a 512 MB memory
limit, on 15 and 16 December 2026, with synthetic data (no model calls). All numbers, with
memory and the method, are on the [benchmarks](benchmarks.md#lists-and-usage) page.

31 days of sealed data, p50 / p99 in ms (1M: build 68e5bbd, 2 runs; 10M: build d8827ce, 3
runs):

| Request (31 days) | 1M spans a month | 10M spans a month |
|---|---|---|
| Traces, 50 rows | 24 / 27 | 42 to 45 / 94 to 101 |
| Traces with `status=error` | 27 to 28 / 29 | 176 to 185 / 255 to 266 |
| Sessions, 200 rows | 24 to 25 / 26 | 364 to 382 / 554 to 574 |
| Usage by day and model | 87 to 88 / 90 to 91 | 731 to 771 / 863 to 990 |
| Text search "error", 20 rows | 52 to 54 / 54 to 56 | 45 to 48 / 48 to 51 |

See [text search benchmarks](benchmarks.md#text-search) for measurements by build.

One session, p50 / p95 in ms, same builds:

| Request | 1M spans a month | 10M spans a month |
|---|---|---|
| Markdown | 4.8 to 4.9 / 13.2 to 13.4 | 8.4 to 9.0 / 25.4 to 27.2 |
| JSON view | 6.8 to 6.9 / 20.8 to 20.9 | 8.6 to 9.2 / 39.0 to 41.3 |
| JSON Lines export | 5.7 / 20.4 to 20.8 | 7.8 to 8.4 / 41.0 to 42.6 |

A JSON Lines export of a long trace is large, because every span carries its whole history
inline; the Markdown and JSON views show each message once.

Queries sent right after a restart, while the server still replays its write-ahead log and
seals days, add their memory to that work.

The Parquet writer is built in and adds little to the binary; the `arrow` and `parquet`
crates would add far more.
