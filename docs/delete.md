# Deleting stored data

Retention deletes whole days by age or size ([configuration](configuration.md)). For
anything narrower, delete traces: by trace id, by session, user, source, service, model,
text in the content or time range, or all of a project's data.

- **Gone from every view at once.** When the delete answers, the traces are gone from every
  list, trace and session view, search, usage and dashboard total, and export.
- **Gone from disk within about an hour.** The spans are removed from disk when their day is
  written again without them: one hour after the delete (the store checks every second;
  writing a large day again takes seconds to a few minutes), or at once with `--purge` or
  `qulight purge`. The server's write-ahead log holds no copy after the delete: it starts a
  new log file before each delete, and the old one is removed as soon as the store has
  taken it in, which the delete itself waits for.
- **Whole traces.** A delete takes every span of each trace it names, on every day. Spans of
  the same trace id sent after the delete are new data and are kept.
- **Cannot be undone.** Each delete writes one line to the audit log (below).

## From the command line

```sh
# Count first: nothing changes.
qulight delete --user user_8f2k --dry-run
# Shows the count and asks before deleting; --yes skips the question.
qulight delete --user user_8f2k
qulight delete --session-id chat-1234
qulight delete --trace-id 5b8efff798038103d269b633813fc60c,0123456789abcdef0123456789abcdef
qulight delete --source openinference --from 2026-11-01 --to 2026-12-01
qulight delete --all          # every trace of the project, every day
```

Every selector given must match (`--user u1 --source claude-code`: that user's Claude Code
traces). Without `--from` or `--to` a delete covers all time. Selectors take the same values
as [list filters](query-api.md#filters), and a delete takes exactly the traces
`qulight traces list` (or `GET /api/v1/traces`) shows for them: a trace is taken when any
of its spans matches. A selector with an empty value (`--user ""`, `?user=`) is refused,
so a script whose variable came out empty cannot delete everything: that takes `--all`.

`--purge` also writes the days again before the command returns, so the data is gone from
disk then. For a leaked secret: delete the traces that hold it, then purge.

```sh
qulight delete --q "sk-live-0123" --purge
qulight purge                  # every day with deleted traces still on disk
qulight purge --day 2026-12-14 # one day
```

## Delete everything for one user

A request to delete a person's data (GDPR article 17, "right to erasure") comes down to
the traces that carry their user id, the sessions they had, and text about them in other
traces:

```sh
# 1. What is there: traces with their user id, over all time.
qulight traces list --user user_8f2k --from 2000-01-01
# 2. Delete them, and remove them from disk now.
qulight delete --user user_8f2k --purge
# 3. Their e-mail address or name may be in the content of other traces.
qulight delete --q "jane@example.com" --dry-run
qulight delete --q "jane@example.com" --purge
```

Repeat in each project that may hold their data (a key belongs to one project). Over the
API, with a key that may delete:

```sh
curl -X DELETE -H "Authorization: Bearer $QULIGHT_ADMIN_KEY" \
  "http://127.0.0.1:4318/api/v1/traces?user=user_8f2k&purge=true"
```

```json
{"dry_run": false, "traces": 12, "days": ["2026-12-03", "2026-12-09"], "purged": true, "removed_from_disk_by": null}
```

Then check what is left outside Qulight's own files: [backups](storage.md#backup-and-restore)
and disk snapshots taken before the delete still hold the data, and the data folder may keep
a damaged file (`*.damaged`, set aside after a failed check) until you remove it.

## Who may delete

Deletes need a key with scope `admin` (it can also send and read):

```sh
qulight key create my-app --scope admin
```

A `read`, `full` or `ingest` key gets `403`. The key deletes only in its own project.

**Without a key**, on a server that takes data without a key from this machine (the
default: `auth = "auto"` with loopback listeners), deletes from this machine are allowed too:
from a terminal and from the web UI served by this server. Why: whoever can send a request
from this machine can also stop the server and delete its data folder, so a key would not
protect anything, and asking for one would only make the GDPR case harder on a laptop.
Other websites open in a browser on the same machine cannot delete: a browser asks the
server before sending a cross-site `DELETE` (and the server never says yes), and the server
refuses a keyless delete or purge whose `Origin` is not a loopback address, or that a
browser marks as cross-site, or that came through a proxy. With `auth = "none"` keyless
requests may come from the whole network, so there deletes always need an `admin` key.

Through MCP (`qulight mcp`), `delete` and `purge` are tools only with `--allow-write --allow-delete`.
`delete` first answers with the count and deletes only when called again with `yes=true`;
the agent is told to ask the user in between. See [agents](agents.md#mcp-server).

In the [web UI](web-ui.md#lists), tick rows in the trace or session list and press
**Delete**. Check the project and distinct trace count in the dialog. A session covers
all dates. Only the previewed trace IDs are deleted, so new traces added to that session
after the preview survive. For a session with more than 10,000 traces, select individual
traces instead. Large selections run in batches and can finish partially on error.

## The API

`DELETE /api/v1/traces` takes one of:

- `trace_id`: up to 500 ids, comma-separated or repeated;
- the [list filters](query-api.md#filters) (`user`, `session_id`, `service`, `source`,
  `model`, `q`, `from`, `to`, ...), over all time unless `from` or `to` is given;
- `all=true`: every day of the project, and its compression dictionaries.

and `dry_run=true` to only count, `purge=true` to write the days again before answering.
`POST /api/v1/purge` (optional `day=YYYY-MM-DD`) writes the project's days with deleted
traces again now. The answer of a delete:

| Field | Meaning |
|---|---|
| `traces` | Traces deleted (or that would be, with `dry_run`) |
| `project`, `trace_ids` | Project name and complete list of IDs for a `dry_run` with explicit trace IDs or a session filter. Both fields are omitted for session previews over 10,000 traces. |
| `days` | Days that held them (`YYYY-MM-DD`, UTC) |
| `purged` | The days were written again: the data is off disk |
| `removed_from_disk_by` | When the data will be off disk at the latest, without `purge` |

`409` means a day was busy being moved to object storage; nothing more was deleted, send the
request again. See [openapi.json](openapi.json) for the full schema.

## Audit log

Every delete and purge (not dry runs) adds one JSON line to `audit.log` in the data folder,
written and synced before the answer is sent, and the same line to the server log:

```json
{"time":"2026-12-16T13:01:02.342Z","who":"key ql_f883521c","project":"default","action":"delete","asked":{"user":"user_8f2k","purge":"true"},"result":"ok","traces":12,"days":["2026-12-03","2026-12-09"],"purged":true}
```

`who` is the key's listed prefix (as `qulight key list` shows it, never the key) or "this
machine, without a key". `asked` holds the parameters, except that text searched for
(`q`, `q_all`, `q_not`, `q_regex`) is replaced by its length: it may be the secret being
deleted. The log never holds deleted content. A delete that failed part way is logged with
`"result": "failed (<status>)"`.

## How it works

1. **Hidden at once.** The store first takes in the whole write-ahead log and writes it to
   files, so no acknowledged span waits in the log (a restart cannot bring a deleted one
   back from there). It then writes a small record of the delete next to the project's
   files (written in one piece: a crash before it leaves nothing deleted, a crash after it
   leaves the delete in force). From then on every read leaves those traces' spans out.
   A day with deletes waiting is read from its span rows instead of its day digest and
   totals (which still count the deleted traces), so lists and usage over such a day are
   slower until it is written again; see [measurements](#measurements).
2. **Gone from disk.** Writing the day again (the same step that seals a day) reads its
   files without the deleted spans, writes the content that only deleted spans used as
   empty, builds new digests, totals and search indexes, and removes the old files (for a
   tiered day, its object storage copy too). Spans sent for the day meanwhile are stored
   without sharing content with the old files, so none can point at content about to be
   emptied. A crash in the middle leaves the old files and the record: the next start
   reads the day as before, still without the deleted spans, and the day is written again.

Memory: the store keeps the trace ids of deletes not yet written to disk, 16 bytes per trace
and day, at most 65,536 of them (1 MiB). A delete that would go past that first writes the
waiting days again. A delete by filter goes through the matching traces 16,384 at a time,
so its memory does not grow with the number of traces. Writing a day again holds one bit
per content item of the day.

### What a delete does not remove

- **Metric points** (OTLP metrics) are not traces: they go with whole days (retention) or
  `--all`.
- **Compression dictionaries.** Each project has zstd dictionaries trained on samples of its
  content, and a dictionary may still hold a piece of text from a deleted trace. Writing a
  day again does not train a new one. `qulight delete --all` deletes the project's
  dictionaries with its data.
- **Copies outside the data folder**: backups, disk snapshots, exports you downloaded.
- A delete record that is damaged on disk (it fails its checksum) is set aside as
  `*.damaged`, and the server names it in its start-up log and in `GET /v1/storage`: the
  traces it named show again until they are deleted again.

## Measurements

Measured on an AWS `c7i.xlarge` (4 vCPUs, 8 GB) on 16 December 2026, build 68e5bbd, server in
a 512 MB container, 1M spans over 31 days (about 125,000 traces). **10M was not measured.**

| Step | Time | Server peak |
|---|---|---|
| One user: 28 traces on 2 days (dry run, then delete) | 0.3 s each | 8.7 MiB |
| Lists while that delete waits | usage by day and model 352 ms (87 ms with no delete waiting); trace list, sessions and search as fast as without one | 9.4 MiB for usage, 11.0 MiB for search |
| Purge those 2 days | 2.3 s | 18.0 MiB |
| One day by time range: 3,900 traces | 0.1 s | 11.3 MiB |
| Purge (2 days: traces crossing midnight) | 1.2 s | 18.0 MiB |
| Every trace (118,300) by filter, 31 days | 34 s | 24.1 MiB |
| Lists while all 31 days wait | about 620 ms each | 10.0 MiB |

With nothing deleted, this build's ingest, lists and memory are on the
[benchmarks](benchmarks.md) page. Raw results:
[deletes-aws-1m.jsonl](../bench/footprint/results/deletes-aws-1m.jsonl).

After a purge every list is back to its normal time. Usage and lists over days with deletes
waiting are slower because those days are read from their span rows; the next write of the
day (one hour at most) or a purge ends that.
