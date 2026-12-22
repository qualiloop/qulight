# Request ID lookup and filtering before storage

This is a local feasibility check on synthetic data, separate from the AWS performance suite.
Run with Node 22 or newer and a local build.

```sh
node scripts/experiment-attributes.mjs target/release/qulight
```

The script starts two independent temporary stores on loopback in sequence. It uses the
actual OTLP receiver, CLI search and JSON Lines export. The filter and index exist only in
the test process. The script accepts no production data and deletes its temporary stores.

| What was checked | Original | Structural fields only |
|---|---:|---:|
| Spans exported | 32 | 32 |
| Error status and duration retained | 32 | 32 |
| Distinct request IDs | 16 | 0 |
| Exact attribute hits for ref-7 | 2 | 0 |
| Ordinary prompt and tool text search hits | 0 | 0 |
| Synthetic private marker present in export | Yes | No |

## Request ID lookup

Searching selected metadata works. Scanning exported rows with an exact attribute match
and looking up the same value in an in-memory map returned the same two trace IDs.
Ordinary text search checks message content. It should stay distinct from attribute
equality, particularly for deletion. A useful initial feature would be explicit attribute
matching restricted by project, time and service. A full export transfers content,
so the production version should inspect metadata inside the server.

The throwaway index stores one key and a set of matching trace IDs per distinct value.
For ten million distinct 24-byte IDs each linked to a 16-byte trace ID, the raw pairs alone
would be 400 million bytes before compression, offsets or container overhead. That is an
illustrative calculation for that representation, not a measurement or lower bound.
High-cardinality attributes make a general default index hard to justify. Start with
bounded scans. If necessary test per-day optional indexes on explicitly selected fields.
An index must respect deletes, retention and late writes.

## Before-storage filtering

The test rebuilds a deliberately narrow OTLP JSON trace envelope using opaque IDs,
timestamps, numeric status and a generic operation name. It drops the entire original
attribute list, including request IDs, events, names, resource details, nested values
and status text. An assertion checks the outbound JSON before delivery and checks the
export afterwards. Unsupported log and metric envelopes are rejected by the fixture.
Opaque IDs can still identify records. This test makes no anonymity guarantee.

Filtering before the first durable write is feasible for that envelope. The general case
must cover protobuf and JSON requests, logs, metrics, imports, malformed input, hook spools
and secondary indexes. A filter that runs only when building the final store leaves
sensitive bytes in the write-ahead log. A production policy should fail closed for unknown
shapes, preserve the fields needed for billing and linking, and make retained request IDs
an explicit choice. For now use the integration's capture settings or an upstream Collector.

No throughput, memory or latency claims follow from this functional test.
