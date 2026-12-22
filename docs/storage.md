# Storage design

How Qulight Observability keeps spans small on disk and safe across crashes. The code is in
`crates/qulight-wal` (the write-ahead log), `crates/qulight-normalise` (one span model for
every source) and `crates/qulight-store` (the engine and file format). Measured sizes are
on the [benchmarks](benchmarks.md) page.

## The write path

1. **Request.** An OTLP request (HTTP or gRPC, protobuf or JSON, gzip or zstd) is checked
   against the size limits and the key, and decoded to make sure it parses.
2. **Write-ahead log.** The request is appended to the log as one frame (a large one as a
   few, see below) and synced with `fdatasync`. Only then does the client get `200 OK`.
   Appends from many requests are written as one group and synced once (group commit), so
   concurrent senders share a sync.
3. **Store.** The engine tails the log, normalises each request into spans, messages, tool
   calls, usage and cost, and adds them to a write buffer per project and UTC day.
4. **Read after write.** A lookup first takes in whatever the log holds, then reads the
   buffer and the files together, so a span is readable as soon as its `200 OK` is sent.

The log is a folder of segment files. Each frame is `length (u32) | CRC-32 (u32) | payload`;
the CRC covers the length too. On start a torn tail (a frame cut short by a crash, or one
whose CRC does not match) is cut off.

A request over 4 MiB, protobuf or JSON, goes to the log as several records of about 4 MiB
each (cut between spans, log records or metrics, with their resource and scope repeated),
written and synced together and acknowledged together. The store reads one record at a
time, so a large batch does not cost it a large buffer. Nothing is copied to make the
pieces: each is a list of slices of the request plus a few bytes of field headers (for
JSON: the braces, commas and the array key). A JSON request is left whole when it cannot
be cut safely: a key written with an escape (`"\u0073pans"`), both the camelCase and the
snake_case form of one array key in one object, or text that does not parse.

A compressed request (gzip or zstd) is read in the network frames it arrives in, and each
frame is dropped as soon as the decompressor has read it. So at its peak a request holds
about the larger of its compressed and decompressed sizes, not both added up, and a gzip
body of 11 MB that inflates to 20 MB fits the 28 MiB in-flight budget. A body that arrives
in one frame is held whole until it is decompressed; frames are small (16 KiB by default
over HTTP/2), so this only matters for small bodies. A test checks it
(`crates/qulight-ingest/tests/it/frames.rs`). A request that alone needs more than
`max_inflight_bytes` gets `413`; one that only has to wait for others to finish gets
`429`.

## When the log grows faster than the store

The store takes the log in as fast as it can index it. A backfill can send faster than
that, and then the log grows, by gigabytes in a large one. Two things keep that from
filling the disk:

- **Size limit and back pressure.** Above `wal_max_backlog_bytes` new requests get
  `429 Too Many Requests` with `Retry-After: 5` (OTLP/HTTP), or `RESOURCE_EXHAUSTED` with a
  `google.rpc.RetryInfo` of 5 s (OTLP/gRPC; the OTLP spec has clients retry this code only
  when it carries retry info). OTLP exporters wait and send again. The store is asked to
  flush, which lets it delete the log before its checkpoint. Below 90% of the limit requests
  are taken again. A request is let in while the log is under the limit, but its body can
  take a while to arrive and many can be let in at once, so the room is checked again
  right before it is written: one that would take the log (plus the requests being
  written) past the limit gets `429` then. The log so stays under its limit plus one
  request (the first request on its way in is written while the log is under its limit,
  so a request larger than the room left is not refused forever). A request counts at its
  decompressed size, up to `max_decoded_bytes`. The default, `auto`, is half of what the log could use on its disk (free
  space plus the log itself), read every second, at least two segments (128 MiB) and at most
  1 GiB. Set a size to fix it, or `off` for no limit.
- **Full disk.** If a write or sync fails anyway (the disk filled up for another reason),
  the log cuts what it had not synced, refuses writes, and requests get
  `503 Service Unavailable` with `Retry-After: 10` (gRPC `UNAVAILABLE`). Every 5 s, once the
  disk has room for a request, it tries again; the next request that is written brings
  ingest back. No restart is needed. If the store's flush fails for the same reason, it
  keeps its buffer and tries again on its next round.

Nothing acknowledged is lost on the way: a request is acknowledged only after its sync, and
a failed sync is never acknowledged. The store reads the log only up to the end of the last
successful sync, so it never takes in a request that failed and will be sent again. As in
any write-ahead log, a request whose sync was cut short by a crash (not a failure) may
survive the crash without having been acknowledged; the exporter then sends it again and
it is stored twice.

The state is shown in three places, and each change of state is logged once:

- `GET /health` answers `200` with `ok` (or `503` with `stopped` while writes are refused),
  then `wal_state` (`ok`, `backpressure`, `stopped-disk-full` or `stopped-error`),
  `wal_backlog_bytes`, `wal_backlog_limit_bytes` and `wal_free_bytes`, one per line.
- `qulight health` exits 1 while writes are refused, prints `wal_state: backpressure`
  while the server pushes back, and prints all of it with `--verbose`.
- `GET /v1/storage` has a `wal` object with `state`, `backlog_bytes`,
  `backlog_limit_bytes` and `free_bytes` (null when unknown or when there is no limit).

## Each message stored once

LLM traces repeat themselves: every call of a conversation sends the whole history again, so
a k-turn conversation sends k(k+1)/2 messages. Qulight stores each distinct item once per
project and day:

- messages, system prompts, tool definitions, tool calls and free-form inputs and outputs are
  split out of spans as canonical JSON and keyed by their BLAKE3 hash (first 128 bits);
- a span keeps references (ordinals) to its items, so its history is "the previous span's
  list plus the new items" and a k-turn conversation stores k messages, not k^2;
- bodies over 64 KiB are cut into content-defined chunks (FastCDC), so a long tool output
  that changes a little shares most of its chunks.

The [query API](query-api.md#trace-and-session-views) keeps that shape in its answers:
distinct content once, spans as indexes into it.

## Files

Spans are kept per project and per UTC day, in segment files:

```text
header     8 bytes  "PLSEG\0\0\x01"
hashes     16 bytes per content item, in ordinal order (to rebuild dedup on restart)
blocks     content items, zstd frames (sealed: per-project dictionary)
groups     span rows, column by column, zstd frames
index      block and group directories, with fuse filters on trace and session ids
summary    kind, project, day, sequence, merged inputs, dictionary id, item ranges,
           fuse filters on every trace and session id in the file, hash algorithm id
trailer    40 bytes: summary and index offsets, lengths and CRCs, "PLSEGEND"
```

- **Columnar rows.** Span fields are stored column by column in row groups: dictionary codes
  for repeated strings, deltas for times, row references for parents.
- **Binary fuse filters** on trace and session ids, per file and per row group, let a lookup
  skip files and groups that cannot hold the id.
- **Checksums everywhere.** Every block and group has a CRC-32 in the index, and the index
  and summary have one in the trailer, so damage is reported instead of returned as data.

## Parts, then sealed days

The write buffer is flushed as one part file per project and day, with fast zstd, when it
holds enough bytes, when its oldest span is old enough, or when enough of the log was read
since the last flush (which bounds the replay after a crash). Once a UTC day is over (by
default 60 minutes after midnight UTC, and once the day got no new span for 10 minutes) it
is **sealed**. A day that keeps getting a few late spans (an exporter that retries, a
clock that is off) is never idle that long; it is sealed anyway once its oldest span not
sealed yet waited `seal_max_wait_minutes` (default 60, counted from when the day was due,
never shorter than the idle time). The digest before the seal (below) follows the same
rule. Spans that come after the seal go to part files next to the sealed file: queries
read the day from its digest plus those few rows, and the day is sealed again by the same
rules, at most once per `seal_max_wait_minutes` while spans keep coming. A seal merges the
day's parts into one segment, rows sorted by session, trace and start time, and
recompressed with zstd level 9 and a dictionary trained per project (level 19 makes the
files a little smaller but takes many times as long). Sealing runs inside `qulight serve`,
one day at a time, and waits while requests use more than a quarter of
`max_inflight_bytes`.

- **Dictionaries.** A seal checks how well the project's dictionary still compresses the
  day and trains a new one when it does 20% worse than when it was trained. A dictionary
  that no file uses any more (its days were sealed again with a newer one, or dropped by
  retention) is deleted; the newest is always kept.
- **Row order.** Rows are sorted in runs of `sort_bytes` (1 MiB), not across the whole
  day. A 10M span month has about 333,000 span equivalents a day; sorting them all at once
  would hold them all in memory next to the seal's other buffers, and an on-disk merge of
  sorted runs is not built. Lookups sort what they return by start time, so this costs
  some compression and locality (a trace can span more row groups), not correctness.
- **Fragments on another day.** Rows of one span (a content event sent apart from its
  span) are merged into one row when their day is sealed. A fragment stored on another day
  than its span (an event just after midnight) is not merged at seal, since that would
  mean rewriting another day's sealed file; lookups merge it, and usage counts it once
  (the totals list such traces).
- **Metric points** of LLM and coding-agent series are stored per day in their own small
  files (`mpart-*.plm`, then one `mseal-*.plm` per sealed day), sorted by time in runs of
  `sort_bytes` when sealed. Cumulative and delta series are kept as sent (readers turn
  cumulative sums into per-interval numbers). They stay local when a day is tiered and are
  deleted with the day by retention.

## Digests and totals

Next to each sealed file a day folder holds two small files, written before the sealed file
(temporary name, sync, rename), so one without its sealed file is deleted on open:

- `digest-NNNNNNNN.pld`: per trace its time range, name, session and counts per
  combination of span fields (session, name, service, source, kind, provider, model, agent,
  user), UTC hour and error status. Lists read it a block of 2,048 traces at a time.
- `totals-NNNNNNNN.pld`: the digest summed per combination of span fields, hour and error
  status: spans, model calls, tokens, cost, time range, and the list of traces (by their
  position in the digest) that have such spans. A short second part lists the day's
  traces that are also stored on other days, so a query can read it alone. Usage and
  session lists read a day from this file instead of walking every trace.

Both are built from the day's spans, so answers from them equal answers from the rows.
Both are read with one copy in memory: the body is cut out of the bytes read in place,
and a compressed part is unpacked into a buffer of its exact size (the size is in the
zstd frame). An open totals file keeps its rows encoded and decodes one row at a time as
a query walks them; the names in a digest sit in one string buffer, not one string each.
A day sealed before totals existed gets its totals file from its digest in the background,
one day per pass after sealing; until then it is read from its digest as before. A
damaged totals file is read around: the day is read from its digest.

A past day that is over and idle but not sealed yet (a backfill, a seal held back) gets
the same pair before it is sealed, named `pdigest-<part sequence>.pld` and
`ptotals-<part sequence>.pld`: they cover the day's part files up to that sequence.
Queries read such a day like a sealed day. When the seal's inputs are exactly those parts,
it takes the pair over by renaming it instead of building it again; a part written later
(late data) makes queries read the rows again until the day is sealed.

Building a digest (in the seal or before it) and a list or usage query that reads two or
more unsealed days from their rows take turns: both are the large memory users of a
month-wide read, and one waits for the other. Digests go first: while days wait for one,
such queries answer `503 busy` (see [busy queries](query-api.md#busy-and-cancelled-queries)).
A digest that fails is not tried again until the day gets new parts; the day is sealed as
before.

## Text search index

A seal also writes `search-NNNNNNNN.pli` next to the sealed file (temporary name, sync,
rename, before the sealed file gets its name; one without its sealed file is deleted on
open, and a new seal of the day deletes the old one). It holds:

- a Bloom filter for each content block, covering four-byte sequences in its items
  with ASCII letters lowercased
- a filter of item prefixes and suffixes for files with chunked bodies
- the blocks each chunked body uses and the blocks and bodies each row group refers to

A substring search checks up to 64 consecutive four-byte sequences from the query.
A block can be skipped as soon as one is missing. For matches that cross a chunk
boundary, each possible split needs a matching suffix and prefix. A query over
64 bytes could span three chunks, so every chunked body stays in consideration.
The search verifies matches in the original items, reassembling chunked bodies.

For a trace search without span filters, Qulight can skip a sealed local day before
listing its traces. If the filters rule out every row group, no content is read. If
a match could only be within a block, Qulight checks candidate blocks directly.
A match in block metadata or across adjacent items can cost another read but
cannot add a trace to the answer.

For three-byte text a sealed day with up to 1,048,576 items can be searched
in storage order. This reads shared content once and keeps one byte per item
to check the two possible splits between chunks. Common matches can switch
back to the paged search.

The substring filter uses two bit positions per sequence and starts at 64 KiB per
block. It folds in half as long as at most 55% of the resulting bits are set.
For files with chunked bodies the edge filter takes another 64 KiB per file.

Existing three-byte indexes remain readable. Qulight builds the new index when
it seals a day. It reads content directly for short queries, missing or damaged
indexes, part files and the write buffer.

## Word index

A seal also writes `words-NNNNNNNN.plw`, with the same row group and chunk
references and a filter of each block's words for a word search (`q_match=word`, see
[query API](query-api.md#filters)). A word is a run of ASCII letters and digits and
non-ASCII characters, ASCII letters lowercased; stored content is JSON, so an escape such
as `\n` ends a word.

- The filter of a block is a Bloom filter with 5 bits per distinct word. It is built at
  983,040 bits (120 KiB, the memory it takes during a seal, whatever the data) and folded
  to the smallest size that divides that (sizes step by at most 1.25x) at which at most
  35% of its bits are set: under 0.53% false positives per word, about 12 to 15 bits per
  distinct word. A block with so many distinct words that over 60% of the full filter is
  set gets no filter (it may hold anything).
- A chunk of a large body also adds the pieces a cut may have left: the run of letters at
  its start (and the same run from each of its first six bytes, as a cut inside an escape
  shifts it) as a start piece and a word, and the run at its end (also without each of
  its first five bytes) as an end piece. A chunked body is read when each word of the
  search is whole in a block of its chunks, or its end piece is in one and the rest, as
  a start piece, in one. A word over 64 bytes could span three chunks, so it reads every
  chunked body.

A word search of a sealed day reads the word index front to back like the text index,
checks its CRC-32, and reads only the row groups that refer to a block whose filter has
every word of the search (at most the first 16 are checked). A word in no trace thus reads
no content on sealed days, however random the rest of the content is. A word search
cannot find a piece of a word (`err` in `error`): that is what a contains search is for.
A damaged or missing word index (days sealed before it existed) falls back to the text
index with the longest word of the search. At 10M span equivalents a month the word index
takes 27,880 KiB, 1.5% of the sealed files (same run as above).

## Crash safety

- The write-ahead log is the source of truth until a flush is committed. A flush writes one
  part per project and day (temporary name, sync, rename), then a checkpoint with the log
  position (the same way). Recovery deletes parts newer than the checkpoint and replays the
  log from the checkpoint, so a crash at any step neither loses nor doubles a span.
- A large log record can be flushed part way, between two of its spans, so the write
  buffer stays under its cap. The checkpoint then lists the spans of that record already
  in committed parts by a 64-bit hash of their trace and span id, not by their count. The
  replay skips those spans and stores the rest, so a newer normaliser that makes the record
  into spans in another order or number (between a crash and the restart) neither loses
  nor doubles one. A span it no longer makes stays stored; a new one is stored once. Spans
  that come without ids get ids made from their name, start time and place among the
  spans of the request as sent (spans the normaliser drops count too), so another
  normaliser version makes the same ids. Log records without ids get ids made from their
  own fields (event id, request id, tool call id, time, name); a version that read other
  fields for that would make other ids, so such a change must keep the old fields. A checkpoint written before the hashes were kept has
  only the count, and is replayed by count as before.
- A sealed file lists the files it replaces. It is synced and renamed before they are
  deleted, and recovery deletes whatever a sealed file lists, so a crash during sealing
  leaves either the inputs or the sealed file, never both in use.
- Temporary files are deleted on open. A file with its final name is always complete.
- The log read again at start (spans after the last checkpoint) does not count as new
  data for the live tail: spans up to the end of the log seen at open are stored without
  being sent to tail clients, so a restart does not show old spans as new.
- A day whose file's content hashes cannot be read when new spans come for it (a damaged
  hash list, or a tiered file while the bucket cannot be reached) does not stop the
  store: its new spans are stored without sharing content with that file, the day shows
  `"damaged": true` in `GET /v1/storage` until it is sealed again, `hash_lists_unread`
  counts it, and a warning is logged. Other days and projects go on as before.
- At most 512 store files (parts, sealed files, stubs, metric files) are open at once. A
  file is opened when it is first read; past the cap the handle used longest ago is closed
  and the file opened again when needed. A day takes a part per flush until it is sealed,
  so without the cap a backfill or a steady high rate could reach the open file limit
  (1,024 in a plain shell or a systemd service).
- A file found damaged on open is renamed `.damaged` and kept for inspection. The
  dictionary it was written with is kept as long as that file is there (or every
  dictionary, when the damaged file cannot tell which), so it can still be read.

## Retention and tiering

Retention deletes whole day folders, per project if you like (`retention_days`,
`project_retention_days`). Spans and metric points that arrive for a day already past
retention (a backfill, a client clock far off) are not stored (counted as
`spans_past_retention` in `GET /v1/storage`, and logged as a warning the first time and then
at most once a minute), and a dropped day takes its buffered spans with it, so retention
also holds for data not flushed yet. Sealed days older than `tier_after_days` can move to an
S3-compatible bucket (Amazon S3, Cloudflare R2, MinIO). A tiered day keeps a small local stub
with the file's index, summary and trailer, so lookups know which blocks they need and fetch
only those with range requests. A day is uploaded, its size and index checked against the
local copy, recorded, and only then deleted locally. Retention deletes the remote copy
first. The small catalog (projects, keys, tiering records) is SQLite. A size cap can
delete old days too, see [retention by size](#retention-by-size).

Narrower deletes (some traces, by id, user, session, source or time range) are hidden at
once through a small delete record per project and request (`p<id>/delete-<seq>.plt`), and
taken out of the files when their day is written again, the way a seal writes it; see
[deleting data](delete.md#how-it-works). A day with deletes waiting is not tiered until it
has been written again.

## Retention by size

Without `retention_days` a store keeps every day, and a busy server fills its disk. The
size cap stops that: once the store holds more local bytes than `retention_max_bytes`, or a
project more than its entry in `project_retention_max_bytes`, whole days are deleted,
oldest first, until it is under again.

- **The default, `auto`.** Set once when the store opens: the bytes it holds plus the free
  space of its disk (the room it could use), less 10% of that room and at least 1 GiB. A
  new store on a disk with 90 GiB free may so grow to 81 GiB; on a disk with 2 GiB free, to
  1 GiB. The cap is never set below what the store already holds, so opening a store (or
  upgrading to a version with the cap) deletes nothing by itself; it only stops the store
  from growing further. It is not worked out again while the server runs, so another
  program that fills the disk later does not make Qulight delete its days. When the free
  space cannot be read there is no cap, and a warning says so. The value is logged at
  start and shown in `GET /v1/storage`. Why this default: a new user gets a store that
  cannot fill the disk, and nothing is deleted unless the store itself would otherwise
  take the disk to its last 10%.
- **What counts.** Every file of the store: part files, sealed files (or the stubs of
  tiered days), metric files, digests, totals, text search indexes, dictionaries, and
  files renamed `.damaged`. The write-ahead log does not count: it has its own limit
  (`wal_max_backlog_bytes`) and is deleted as the store takes it in, so deleting days
  would not shrink it; the disk holds at most the cap plus that limit. The catalog, the
  checkpoint and spans still in the write buffer do not count either (the buffer is
  counted once it is flushed).
- **Tiered days** count with their local bytes only (the stub with the footer, digest,
  totals and index), since their sealed file is in the bucket and takes no local disk.
  Deleting a tiered day for size deletes its remote copy first, as age retention does.
  There is no cap on remote bytes.
- **Which days.** The oldest day first (across projects for the store cap), never the
  current UTC day, nor a later one (a client clock that is ahead). When only those are
  left and the store is still over its cap, a warning says so, at most once an hour.
  Days being sealed or tiered at that moment wait for the next pass.
- **When.** After age retention, on each round of the background work (about once a
  second), so the store can pass its cap by what was written since the last round. Both
  use the same deletion: `GET /v1/storage` counts the days in `days_dropped`, those
  deleted for size also in `days_dropped_for_size` and `bytes_dropped_for_size`.
- **Warnings.** At 90% of the store cap or more (at most once an hour), and when days are
  deleted for size (at most one line a minute, with the count and bytes since the last
  line).

### The running total

Checking the cap reads no folder. Every day keeps the bytes it was last counted at, every
project the sum of its days and dictionaries, and the store the sum of its projects. A
flush adds the size of the part files it wrote; a seal, a digest, a totals file, tiering
and a dictionary change count their day or project again from the sizes the engine
already holds for its few files; a deleted day takes its count off. Opening the store
counts everything once from the day folders it lists anyway. This costs a few additions
per flush and a few bytes per day in memory. Tests check after every step that the total
equals a fresh count and a walk of the folder.

### Deleting a day safely

A day to delete (by age or size) first gets a `DROPPING` marker file in its folder
(temporary name, sync, rename). Then the remote copies of its tiered files are deleted,
then its files, the marker last, then the folder. So a crash leaves the day whole, or a
folder with the marker, never a day half deleted and read as data. Opening the store
finishes a marked folder: remote copies first (when the bucket cannot be reached the
marker is taken away and the day stays, as in a running server), then the files.
`Recovery::drops_finished` counts these. A day whose remote delete fails while running
also loses its marker and stays, for the next pass.

A late span for a day that is being deleted is not lost with it. From the moment the day
is picked until its folder is gone, such a span waits in the log (the log is read up to
it, not past it, and a flush keeps it in the log); once the folder is gone the log goes
on and the span starts a new day. Only the log waits, and only during a deletion that
gets a span for the day it deletes. A folder whose local delete failed half way keeps its
marker; a later write to that day finishes the delete first, so the new part is not
written into a folder the next open would delete.

## Backup and restore

Everything lives in the data folder (`data_dir`): `catalog.db` (with `catalog.db-wal` and
`catalog.db-shm`, SQLite in WAL mode: projects and keys), `wal/` (the write-ahead log) and
`store/` (part and sealed files, dictionaries, digests, totals, text index and the stubs
of tiered days). Back up the whole folder; to restore, put it back and start
`qulight serve` on it.

- **Server stopped:** any copy of the folder is a full backup.
- **Server running, one-moment copy:** a filesystem or volume snapshot (LVM, ZFS, btrfs,
  a cloud disk snapshot) catches every file at the same moment, which is what a crash
  leaves. On start the store does what it does after a crash: it deletes temporary files,
  deletes part files newer than the checkpoint and inputs a sealed file replaced, and
  replays the log from the checkpoint. Every span that got its `200 OK` before the
  snapshot comes back once (test: `crates/qulight-store/tests/it/backup.rs`, a copy with
  a sealed day, a day in parts and spans only in the log, taken with the store open).
- **Server running, file by file (`cp -r`, `rsync`, `tar`):** not safe. Files change while
  such a copy reads them: a flush adds parts, moves the checkpoint and then deletes the
  log before it; a seal writes the sealed file and then deletes the parts it replaces. A
  copy that reads `store/` before those changes and `wal/` after them misses the spans in
  between. Stop the server first, or copy from a snapshot.

S3 tiering is the off-machine copy only for sealed days older than `tier_after_days`, and
it moves them rather than copying: the bucket holds each tiered day's sealed file
(`p<project>/<YYYYMMDD>/seal-<generation>.pls`), the data folder keeps a stub with its
footer and the project's dictionaries, which the sealed file needs to be read and which
are not uploaded. So the data folder is still needed to read tiered days, recent days and
the log are only on the machine, and the folder backup above stays the backup; once most
days are tiered it is small. Protection of the bucket itself (versioning, replication) is
the bucket's settings.

### Verify a restore before upgrading

1. Stop ingestion. Record the current version, the data folder, project names, a fixed
   UTC interval, its trace count and several trace IDs. Save configuration and required
   credentials separately in a protected location. Record any remote tier and preserve
   the referenced object versions independently.
2. Stop the server or take an atomic snapshot. Copy the entire store to a fresh folder.
   Before opening the copy, compare the two offline folders. From a source checkout
   with Node 22 or newer, run `node scripts/verify-restore.mjs SOURCE RESTORED`.
   The script compares a SHA-256 manifest of relative filenames in memory. It reports
   missing, extra, changed or hard-linked files and returns a failure for differences.
   It does not copy data or connect to a bucket.
3. Keep the backup untouched. Test with another disposable copy, the original binary,
   a separate loopback port, updates off and isolated settings. Never point a recovery
   drill at a production bucket. Use a separate copy of remote objects when applicable.
   Check age and size limits before starting, since normal retention still runs.
4. Against that isolated endpoint, use `qulight usage --from START --to END --json`
   and `qulight traces show TRACE_ID` with each project read key. Compare the saved
   counts and sample IDs, including recent and tiered days. A matching file manifest
   checks the copy. It cannot prove that the original data was complete.
5. Check the release's store compatibility before upgrading. If compatibility is
   uncertain, keep the previous executable and a matching snapshot together. Automatic
   rollback restores the executable only. Account for writes after the snapshot before
   restoring old data.

## Memory

- The write buffer is capped by bytes.
- Dedup maps cost about 20 bytes per distinct item of the open days.
- Sealing streams its inputs through a bounded sort buffer and one content block at a time.
- Lookups hold one row group and the content of its matching rows. At most 4 queries read
  the store at a time.
- Building a day's digest (in a seal or before it) and a query that reads two or more
  unsealed days from their rows never run at the same time.

The highest peaks we measured at 10M spans a month (AWS `c7i.xlarge`, build d8827ce) are
44,952 and 45,472 KiB while a whole month is sealed next to new spans and queries, and 41,228
KiB for a text search over 30 days; see the [benchmarks](benchmarks.md#live-phase).

## Swapping algorithms later

Every stored hash names the algorithm that made it: segment files carry a content hash
algorithm id, API keys a `hash_alg` column, and the log, checkpoint, dictionary and tiering
files a format version in their magic bytes. A new algorithm gets a new id; old days keep
their files and are read as before. Details in [Cryptography](security/cryptography.md#hashes-and-swapping-them-later).

## Why a custom format

Before building this engine, a bake-off compared it with ready-made options (Parquet,
SQLite, Vortex) on the same synthetic corpus; the rule was that the custom format had to
beat the best of them by 1.5x on bytes per span at equal query speed, or the ready-made
one would be used. The harness is in `bench/storage/`. On the synthetic corpus the store
takes 240.6 and 240.8 bytes per span for spans sent as about 5 KB of protobuf, and 1,138.0
and 1,139.7 bytes for about 50 KB (AWS `c7i.xlarge`, 2 runs, build 24c751f: with the text
index, without the word index; [benchmarks](benchmarks.md#seal-and-disk)). The synthetic
text compresses differently from real prompts, so real numbers will differ.
