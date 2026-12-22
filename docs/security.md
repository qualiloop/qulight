# Security

Qulight Observability stores prompts, model outputs and tool data, which often hold
sensitive information. This page says who can send and read data, what is protected and
how, and what is not. The algorithms are listed in [Cryptography](security/cryptography.md).
To report a problem, see [Reporting](#reporting-a-vulnerability).

## Who can send and read

Every request carries a key, except in one case. `QULIGHT_AUTH` decides:

| Mode | Requests without a key |
|---|---|
| `auto` (default) | Accepted into the `default` project only while every listener is on a loopback address, and only when they carry no proxy headers (`Forwarded`, `X-Forwarded-For`, `X-Forwarded-Host`, `X-Real-IP`) and a loopback `Host`. Otherwise refused. |
| `required` | Refused with `401`. Use this on any shared machine and behind any reverse proxy. |
| `none` | Accepted on every address. Only for a closed test network. |

A request that carries a key must carry a valid one, in every mode.

Keys belong to one project and have a scope:

| Scope | Send data | Read (query API, web UI, `/v1/storage`) | Delete data |
|---|---|---|---|
| `ingest` (default) | yes | no | no |
| `read` | no | yes | no |
| `full` | yes | yes | no |
| `admin` | yes | yes | yes |

Deletes without a key are taken only in `auto` mode, from this machine, and not from pages
of other websites (their `Origin` is checked); with `none` they need an `admin` key. Every
delete is written to `audit.log` in the data folder. See [deleting data](delete.md).

So the key in an application's config cannot read the data back, and a key reads only its
own project. Keys are sent as `x-api-key`, `Authorization: Bearer`, or HTTP Basic (what
Langfuse clients send).

```sh test background
QULIGHT_AUTH=required qulight serve
```

```sh test
qulight key create my-app                    # ingest key, for the application
qulight key create my-app --scope read       # read key, for people and tools
qulight key list                             # ids, projects, scopes; never the keys
qulight key revoke 1
```

```sh hidden
# An ingest key cannot read; no key is refused.
key=$(qulight key create other | grep -o 'ql_[0-9a-f]*' | head -n 1)
test "$(curl -s -o /dev/null -w '%{http_code}' -H "x-api-key: $key" http://127.0.0.1:4318/api/v1/traces)" = 403
test "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:4318/api/v1/traces)" = 401
qulight key list | grep -q other
```

## Keys

- A new key is `ql_` and 64 hex characters: 256 random bits from the operating system.
  Keys from builds before the rename to Qulight (prefix `pl_`) no longer work.
- Only a BLAKE3 hash of each key is stored in the catalog, so a copy of the catalog does
  not give working keys.
- `key create` prints the key once. Keep it in the environment or a secrets store, not on a
  command line (shell history, process list).

## Data at rest

Qulight does not encrypt stored data. Data files are private to the service user (`0600`
files in `0700` folders on Unix), and the systemd unit and container run as their own user.
Use full disk encryption if the disk itself needs protecting. Retention deletes whole days
(`QULIGHT_RETENTION_DAYS`), locally and in the bucket when tiering is on. Single traces,
users or sessions are deleted with `qulight delete` and leave the disk within the hour
([deleting data](delete.md)).

## Data in transit

- `qulight serve` speaks plain HTTP and gRPC by default, which is fine on localhost.
  Across machines, give it a certificate (`QULIGHT_TLS_CERT` and `QULIGHT_TLS_KEY`,
  [Deployment](deployment.md#built-in-tls)): both listeners then take TLS only, TLS 1.3
  by default, offering the post-quantum key exchange X25519MLKEM768 first. Or put a TLS
  proxy in front ([Deployment](deployment.md#behind-a-reverse-proxy)) and give it the same
  key exchange.
- `qulight hook`, `qulight import` and S3 tiering connect with TLS through rustls, offering
  X25519MLKEM768 first, and check certificates against the operating system's trust store.
- `qulight hook` and `qulight import` refuse a plain `http://` server on another machine,
  since the key and the content would travel unencrypted, unless
  `QULIGHT_ALLOW_INSECURE=true`.

## What the hook sends

Content capture is on by default: prompts, answers, tool input and output, error text and
file paths, as the agent reports them (`qulight hook install` says so).
`QULIGHT_HOOK_CAPTURE_CONTENT=false` keeps only a fixed list of structural fields: event
names, ids, tool and agent names, model, status, timings, counts and token usage. Anything
else, including fields an agent adds later, is left out. The hook never blocks the agent: it
always exits 0 and has a 2 s network budget per run.

## Limits against overload

Request bodies are capped as sent (`max_body_bytes`, 28 MiB) and after decompression
(`max_decoded_bytes`, 28 MiB), and all requests together may hold `max_inflight_bytes`
(28 MiB); above that the server answers `429` and exporters retry. A request that alone
would need more than `max_inflight_bytes` (for example its decoded form) gets `413`, which
exporters do not retry. A compressed body counts its compressed bytes only until the
decompressor has read them, so its peak is about the larger of the two sizes. While the write-ahead
log is over its size limit (`wal_max_backlog_bytes`) the server also answers `429`, and
while the disk is full `503`; see [Storage design](storage.md#when-the-log-grows-faster-than-the-store). Connections per listener
are capped (`max_connections`, 256), a body must arrive within `request_timeout_secs`
(30 s), and an idle connection is closed after 60 s.

## The web UI

The UI is static files built into the binary. It reads through the query API with the same
key rules as any client and keeps a read key in page memory unless you tick "Remember on this
device". It is sent with a strict `Content-Security-Policy` (scripts, styles and requests
to the same server only, no frames), `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`
and `X-Content-Type-Options: nosniff`. Text from traces is put on the page as text, never as
HTML. These docs follow the same rule: no scripts, fonts or requests from other hosts.

## Supply chain

- Releases list every file in `SHA256SUMS`, signed with Sigstore keyless signing, plus
  GitHub build provenance attestations and an SBOM ([verify a download](install.md#verify-a-download)).
- The install scripts check the checksum, and the signature when `cosign` or `gh` is there.
- CI runs `cargo deny` on code changes (RustSec advisories, licences, sources). Workflow
  actions are pinned by commit and tokens have the least rights they need.

## Reporting a vulnerability

Please do not open a public issue. Use the repository's **Security** tab, **Report a
vulnerability**. We confirm within 3 working days, assess within 10, and agree a disclosure
date with you (90 days by default). The full policy is in
[SECURITY.md](../SECURITY.md).
