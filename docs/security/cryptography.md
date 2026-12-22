# Cryptography in Qulight Observability

This page lists every cryptographic algorithm Qulight Observability uses, where it is
used, and how it stands against a future quantum computer. It also says how each one can
be replaced later without rewriting stored data.

Short version: traffic that Qulight sends over TLS, and traffic it receives when
`qulight serve` has a certificate, uses a hybrid post-quantum key exchange
(X25519MLKEM768) with any client that supports it, so a recording of it today cannot be
decrypted later. Hashes, HMAC and
symmetric ciphers are already fine against known quantum attacks. Release signatures are
classical (ECDSA) and will move when Sigstore offers post-quantum signing.

## Why it matters

Qulight stores and sends prompts, model outputs and tool data. That content can stay
sensitive for years. An attacker can record encrypted traffic now and decrypt it once a
large quantum computer exists ("harvest now, decrypt later"). Shor's algorithm breaks the
key exchanges TLS has used so far (X25519, P-256, RSA). In December 2026 the NSA and NIST
pushed to speed up the move to post-quantum key exchange. Hybrid X25519MLKEM768 is the
IETF standard for TLS 1.3 (RFC 10024).

Signatures are a smaller worry: a forged signature only matters at the moment it is
checked, so they can move later, once the ecosystem (certificate authorities, Sigstore)
supports post-quantum signatures.

## Inventory

| What | Algorithm | Where | Post-quantum status |
|---|---|---|---|
| TLS key exchange (client) | X25519MLKEM768 first, then X25519, P-256, P-384 | `qulight hook`, `qulight import`, S3 tiering (`crates/qulight-tls`) | Safe: hybrid ML-KEM-768 (FIPS 203) plus X25519 |
| TLS ciphers (client) | TLS 1.3: AES-256-GCM, AES-128-GCM, ChaCha20-Poly1305; TLS 1.2 ECDHE suites with the same ciphers | same | Fine: Grover's algorithm at most halves the key strength |
| TLS server certificate checks | ECDSA, Ed25519, RSA (whatever the server's certificate uses), against the operating system's trust store | same | Classical. Only matters at connection time; moves with the web PKI |
| TLS on `qulight serve` (off by default) | Same provider and key exchange order as the clients; TLS 1.3 only unless `tls_min_version = "1.2"`; the certificate's own signature algorithm | `crates/qulight-tls` (`server`), `crates/qulight-ingest` | Safe with clients that offer X25519MLKEM768; classical with the others and over TLS 1.2 |
| Noticing changed TLS files on `qulight serve` | SHA-256 of the certificate and key files, kept in memory only | `crates/qulight-tls` (`server`) | Fine: symmetric |
| API key generation | 256 random bits from the operating system (`getrandom`) | `crates/qulight-catalog` | Fine: 128-bit strength even against Grover |
| API key storage | BLAKE3 in key derivation mode (context `qulight observability 2026-12 api key v1`), 32 bytes; algorithm id stored per key | catalog (SQLite) | Fine |
| Content dedup ids | BLAKE3, first 128 bits, of each canonical content item; algorithm id in every segment file | `crates/qulight-store` | Fine for its job (see below) |
| Session filter keys, ids that are not hex | BLAKE3, first 64 bits or the id length | `crates/qulight-store` | Not a security boundary: lookup keys only |
| S3 request signing | AWS SigV4: HMAC-SHA256 and SHA-256 | `crates/qulight-s3` | Fine: symmetric |
| Integrity of stored files | CRC-32 (IEEE) in write-ahead log frames, segment blocks, footers and small files | `crates/qulight-wal`, `crates/qulight-store` | Not cryptographic: catches disk damage, not attackers |
| Compression | zstd (with trained dictionaries), gzip on input | ingest and storage | Not cryptographic |
| Random numbers for TLS and ML-KEM | ring's `SystemRandom` (the operating system's generator) | `crates/qulight-tls` | Fine |
| Release checksums | SHA-256 (`SHA256SUMS`) | release workflow | Fine |
| Release signatures | Sigstore keyless signing with cosign: ECDSA P-256, Fulcio certificate, Rekor log; GitHub build provenance attestations | release workflow, `install.sh`, `install.ps1` | Classical (see below) |

Qulight does not encrypt data at rest. Data files are private to the service user (0600
in 0700 folders on Unix). Use full disk encryption if the disk itself needs protecting.

## TLS key exchange

Every TLS client in the binary, and the server when TLS is on, uses one provider,
`qulight_tls::provider()`:

1. **X25519MLKEM768** (group 0x11EC): one key share holding an ML-KEM-768 encapsulation
   key and an X25519 public key. Both shared secrets go into the TLS key schedule, so the
   session stays secret while either algorithm holds. Only offered for TLS 1.3.
2. **X25519**, then **P-256** and **P-384**: classical fallback.

The client sends an X25519 key share next to the hybrid one. A server that does not know
ML-KEM picks X25519 in the same round trip, so the fallback costs nothing. A server that
only knows P-256 or P-384 asks again (HelloRetryRequest) and the handshake still works.
The hybrid share adds about 1.2 KB to the ClientHello and 1.1 KB to the server's reply.

The servers Qulight talks to today: S3, R2 and MinIO for tiering, and your own Qulight
server (through your proxy) for the hook and the importer. Where the other side supports
X25519MLKEM768, the connection is post-quantum safe; elsewhere it is as safe as before.

### How it is built, and why

rustls 0.23 with the ring provider, plus ML-KEM-768 from the pure-Rust `ml-kem` crate
(RustCrypto) wired in through rustls's key exchange group API (`crates/qulight-tls`).
X25519 still comes from ring.

The other option was rustls with the aws-lc-rs provider, which has ML-KEM built in:

| | ring + `ml-kem` (chosen) | aws-lc-rs |
|---|---|---|
| Size of the static Linux binary | adds very little | adds far more, even with ring taken out completely |
| Tools needed to build (checked on Alpine musl and Windows x86-64 with no CMake, NASM or Go installed) | the C compiler Rust already needs for ring | the same: `aws-lc-sys` 0.47 built with its CC builder and, on Windows, prebuilt NASM objects. Other targets and FIPS builds may need CMake (not checked) |
| Code | pure Rust (ML-KEM); ring's C and assembly | AWS-LC, a large C library, through `aws-lc-sys` |
| Review status | `ml-kem` says it has not been independently audited; ring is widely used and reviewed | according to AWS, its ML-KEM is in a FIPS 140-3 validated module and partly formally verified |
| Maintenance | `ml-kem` 0.3.4 (RustCrypto), ring 0.17.14; rustls 0.24 keeps ring as `rustls-ring` | aws-lc-rs 1.19.0, maintained by AWS; rustls's default provider |

We chose ring plus `ml-kem` because it adds far less to the binary, needs nothing beyond
what the build already needs, and keeps the new code pure Rust. The cost is that `ml-kem`
has no independent audit yet. We lower that risk with:

- NIST ACVP known-answer tests for ML-KEM-768 key generation, encapsulation, decapsulation
  (including rejected ciphertexts) and the encapsulation key check
  (`crates/qulight-tls/testdata/mlkem768-acvp.json`);
- interop tests against two independent ML-KEM implementations: AWS-LC (rustls with the
  aws-lc-rs provider, `crates/qulight-tls/interop`) and OpenSSL 3.5 (`openssl s_server`,
  the ignored test in `crates/qulight-tls/tests/handshake.rs`). Both run in CI, in the
  `tls-interop` job of `.github/workflows/ci.yml` (a Debian 13 image pinned by digest, which
  ships OpenSSL 3.5);
- the hybrid design itself: if ML-KEM had a flaw, X25519 still protects the session as
  well as before.

rustls 0.23.48 marks its ring provider deprecated because ring has no post-quantum key
exchange; `qulight-tls` adds exactly that. rustls 0.24 moves both providers into their own
crates (`rustls-ring`, `rustls-aws-lc-rs`), and the key exchange group API stays, so the
same approach carries over. If `ml-kem` stops being maintained, or a FIPS-validated module
is needed, switching `qulight-tls` to aws-lc-rs is a change to one crate.

### TLS on the server

`qulight serve` speaks plain HTTP and gRPC unless it is given a certificate and key
(`tls_cert` and `tls_key`, see [Deployment](../deployment.md#built-in-tls)). With them,
both listeners take TLS only, with the provider above:

- The server supports X25519MLKEM768, X25519, P-256 and P-384, and takes the group the
  client lists first among those (rustls's rule). A client that puts X25519MLKEM768 first
  and sends its key share, as Qulight's own clients do, gets a post-quantum session in one
  round trip. A client that prefers a classical group, or has no ML-KEM, gets that group.
- TLS 1.3 only by default, because X25519MLKEM768 is defined for TLS 1.3 only.
  `tls_min_version = "1.2"` also takes TLS 1.2 (ECDHE with AES-GCM or ChaCha20-Poly1305,
  rustls's defaults); those sessions are classical.
- ALPN offers `h2` and `http/1.1`; gRPC clients need `h2`.
- The certificate signature is whatever the certificate uses (ECDSA, Ed25519 or RSA),
  classical like the rest of the web PKI.
- Cost: the server side of rustls makes the binary slightly bigger, and the server uses
  somewhat more memory with TLS on than off. Neither has been measured on our benchmark
  server.
- Tests: `crates/qulight-tls/tests/handshake.rs` (group, version policy, ALPN) and
  `crates/qulight-ingest/tests/it/tls.rs` (every route on both listeners, bad and
  mismatched files, reload, plain HTTP refused).

Behind a reverse proxy instead, give the proxy the same key exchange. According to their
release notes, OpenSSL 3.5 and newer (used by nginx and HAProxy) and Caddy 2.10 and newer
(Go 1.24) offer X25519MLKEM768 by default. Check your server or proxy with:

```sh
openssl s_client -connect your.host:443 -groups X25519MLKEM768 </dev/null 2>/dev/null | grep -i "negotiated\|group"
```

## Hashes and swapping them later

Every stored hash says which algorithm made it, so a better one can be introduced without
rewriting old data:

- **Segment files** end their summary with a content hash algorithm id (1 = BLAKE3, first
  128 bits). Files written before the id existed have none and are read as id 1. A reader
  refuses an id it does not know instead of mixing two algorithms in one dedup set. A new
  algorithm would get a new id; old days keep their files and are read as before.
- **API keys** have a `hash_alg` column in the catalog (1 = BLAKE3 key derivation with the
  context above). A new algorithm would hash new keys its way; a lookup tries each
  algorithm still in use; keys of an older algorithm keep working until revoked. Keys from
  builds before the rename to Qulight do not match: the context string changed, and id 1 now
  means the context above.
- **Write-ahead log, checkpoint, dictionaries, tiering stubs**: the magic bytes at the
  start of each file carry a format version, and the version names the checksum (CRC-32).

The content hash is a dedup id, not a signature. 128 bits make an accidental collision
practically impossible. A deliberate collision would need about 2^64 BLAKE3 evaluations
and a key that may write to the same project, and would only mix up content inside that
project. Quantum collision search does not do meaningfully better in practice.

## API keys

New keys are `ql_` followed by 64 hex characters: 256 random bits. Keys made by builds
from before the rename to Qulight (prefix `pl_`) no longer work: the key hash context string
changed, so their stored hashes do not match. Create new keys. Only the BLAKE3 hash is stored, so a copy
of the catalog does not give working keys. A fast hash is enough because the keys are long
and random; a password hash would add cost on every request and no safety.

## Release signing

Release archives are listed in `SHA256SUMS`, which is signed with Sigstore keyless signing
(cosign): an ECDSA P-256 signature, a short-lived Fulcio certificate tied to the release
workflow, and an entry in the Rekor transparency log. GitHub build provenance attestations
are made the same way. The container image is signed with cosign too.

ECDSA is not post-quantum safe. A quantum attacker could one day forge signatures, but
cannot change what was checked at install time. Sigstore has started the move (an
algorithm registry and per-deployment algorithm lists in Fulcio and Rekor, ML-DSA chosen
over SLH-DSA, a proposal for hybrid ECDSA plus ML-DSA signing of the log) but has not
shipped post-quantum signing yet. We will switch when cosign and the public Sigstore
instance support it. Until then, SHA-256 checksums from the same release still detect a
damaged download.
