# Deployment

Qulight Observability is one static binary with its data in one folder. This page covers
running it for a team: in a container, as a systemd service, with its built-in TLS, and
behind a reverse proxy. [Install](install.md) has the download, verification and image
details.

## What a server needs

- One folder on a local disk for the catalog, the write-ahead log and stored days
  (`QULIGHT_DATA_DIR`). Every request is synced to disk before it is answered, so the
  disk's sync speed sets the ingest rate.
- Memory, measured on an AWS `c7i.xlarge` (4 vCPUs, 8 GB): 5,312 to 5,316 KiB idle with an
  empty store (build 24c751f). With new spans, queries and the sealing of a whole month at
  once, the peak was 20,488 and 20,664 KiB at 1M spans a month, and 44,952 and 45,472 KiB
  at 10M (build d8827ce). Sending 50 KB spans as fast as possible peaked at 38,912 and
  44,172 KiB (build 24c751f). See the [benchmarks](benchmarks.md) before sizing a host.
- Ports: 4318 (OTLP/HTTP, the query API and the web UI) and 4317 (OTLP/gRPC). Turn off the
  one you do not use with `off`.

## Docker

The image is the static binary on an empty base, running as user 65532, with data in the
`/data` volume. It listens on all interfaces inside the container, so every request needs a
key.

```sh
docker run -d --name qulight --restart unless-stopped \
  -p 127.0.0.1:4318:4318 -p 127.0.0.1:4317:4317 \
  -v qulight-data:/data ghcr.io/qualiloop/qulight:latest
docker exec qulight /qulight key create my-app
```

Publishing on `127.0.0.1` keeps the ports on this machine, for a proxy in front. With
Docker Compose, use [`deploy/docker-compose.yml`](../deploy/docker-compose.yml). The image
checks itself with `/qulight health` every 30 s. Settings are `QULIGHT_*` variables
(`-e QULIGHT_RETENTION_DAYS=90`); the full list is in [Configuration](configuration.md).

## systemd

[`deploy/systemd/qulight.service`](../deploy/systemd/qulight.service) runs qulight as
its own user, with a read-only file system except its data folder, no capabilities, a system
call filter and a 256 MiB memory cap.

```sh
sudo install -m 0755 qulight /usr/local/bin/qulight
sudo useradd --system --no-create-home --home-dir /var/lib/qulight --shell /usr/sbin/nologin qulight
sudo install -m 0644 deploy/systemd/qulight.service /etc/systemd/system/qulight.service
sudo systemctl daemon-reload
sudo systemctl enable --now qulight
```

Settings go in `/etc/qulight/qulight.env`. Behind a proxy on the same machine, keep the
listeners on loopback and require keys:

```sh
# /etc/qulight/qulight.env
QULIGHT_AUTH=required
QULIGHT_RETENTION_DAYS=90
```

Create keys as the service user so the files keep the right owner:

```sh
sudo -u qulight qulight key create my-app --data-dir /var/lib/qulight
```

## Built-in TLS

On localhost nothing needs TLS, so it is off by default. When other machines reach the
server, either give it a certificate (this section) or put a reverse proxy in front (next
section). Both are supported.

```sh
QULIGHT_TLS_CERT=/etc/qulight/tls/fullchain.pem \
QULIGHT_TLS_KEY=/etc/qulight/tls/privkey.pem \
QULIGHT_HTTP_LISTEN=0.0.0.0:4318 QULIGHT_GRPC_LISTEN=0.0.0.0:4317 \
qulight serve
```

The same settings exist as flags (`--tls-cert`, `--tls-key`) and config file keys
(`tls_cert`, `tls_key`); see [Configuration](configuration.md).

- Both listeners then take TLS only: OTLP/HTTP, OTLP/gRPC, the query API and the web UI.
  Plain HTTP on those ports gets no answer.
- The key exchange is the hybrid post-quantum X25519MLKEM768 with any client that asks
  for it first, from the same rustls setup Qulight's own clients use; X25519, P-256 and
  P-384 remain for clients without ML-KEM. See
  [Cryptography](security/cryptography.md#tls-on-the-server).
- TLS 1.3 only by default. `QULIGHT_TLS_MIN_VERSION=1.2` also takes TLS 1.2 for old
  clients; those connections have no post-quantum key exchange.
- Files are PEM: the certificate chain with the server's certificate first (for example
  certbot's `fullchain.pem`) and a PKCS#8, RSA or EC private key. A key that does not
  match the certificate stops the start with a message that names both files.
- Renewed files are picked up without a restart: new connections read the two files at
  most once a minute and load them when their contents changed. On Linux and macOS, `SIGHUP`
  (`systemctl kill -s HUP qulight`) loads them at once. If the new files are not valid
  (say, the key is not written yet), the certificate in use stays and a warning is
  logged; the next change is tried again.
- There is no built-in ACME client. Get certificates with certbot, acme.sh, lego or your
  platform, and point the two settings at the files. The service user must be able to
  read them.
- `qulight health` uses `https://` when `QULIGHT_TLS_CERT` is set, so the image's health
  check keeps working. It does not check the certificate (it sends nothing secret).
- Senders then use `https://your.host:4318` (OTLP/HTTP) or `https://your.host:4317`
  (gRPC) with their key. For a certificate from your own CA, add the CA to the trust store
  of each sender (`qulight hook` and `qulight import` use the operating system's store;
  OpenTelemetry SDKs read `OTEL_EXPORTER_OTLP_CERTIFICATE`).

Check what the server negotiates with OpenSSL 3.5 or newer:

```sh
openssl s_client -connect your.host:4318 -groups X25519MLKEM768 </dev/null 2>/dev/null | grep -i "negotiated\|group"
```

Keep `QULIGHT_AUTH=required` (or the default `auto`, which already requires keys when the
server listens beyond loopback).

In Docker, mount the certificate folder read-only and pass the two variables:

```sh
docker run -d --name qulight --restart unless-stopped \
  -p 4318:4318 -p 4317:4317 \
  -v qulight-data:/data -v /etc/qulight/tls:/tls:ro \
  -e QULIGHT_TLS_CERT=/tls/fullchain.pem -e QULIGHT_TLS_KEY=/tls/privkey.pem \
  ghcr.io/qualiloop/qulight:latest
```

The files must be readable by user 65532 inside the container.

## Behind a reverse proxy

`qulight serve` can also stay on plain HTTP and gRPC behind a reverse proxy that does TLS,
for example when the proxy already serves other sites or gets certificates by ACME. **Always
set `QULIGHT_AUTH=required`** then, even with the proxy on the same machine. With the default `auto`, a server that listens only on loopback takes
requests without a key; it refuses keyless requests that carry proxy headers, but a proxy
that adds none would make every request from the internet look local.

With `auth = required`, a request without a key gets `401`, and one with a valid key goes
through:

```sh test background
QULIGHT_AUTH=required qulight serve
```

```sh test
key=$(qulight key create my-app | grep -o 'ql_[0-9a-f]*' | head -n 1)
# No key: refused.
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H 'Content-Type: application/json' \
  --data '{"resourceSpans":[]}' http://127.0.0.1:4318/v1/traces
# With the key: accepted.
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H 'Content-Type: application/json' \
  -H "x-api-key: $key" --data '{"resourceSpans":[]}' http://127.0.0.1:4318/v1/traces
```

```sh hidden
key=$(qulight key create other | grep -o 'ql_[0-9a-f]*' | head -n 1)
test "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' --data '{"resourceSpans":[]}' http://127.0.0.1:4318/v1/traces)" = 401
test "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -H "x-api-key: $key" --data '{"resourceSpans":[]}' http://127.0.0.1:4318/v1/traces)" = 200
# An ingest key cannot read.
test "$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $key" http://127.0.0.1:4318/api/v1/traces)" = 403
```

Keys are made while the server runs; it picks them up at once. Give applications `ingest`
keys and people or tools that read `read` keys (`--scope read`), one project per key.

### Post-quantum TLS on the proxy

Traffic to Qulight carries prompts and model output, which can stay sensitive for years.
Offer the hybrid post-quantum key exchange X25519MLKEM768 first, so a recording made today
cannot be decrypted later. Qulight's own TLS clients (`qulight hook`, `qulight import`,
S3 tiering) already offer it first; see [Cryptography](security/cryptography.md#tls-on-the-server).

nginx, built with OpenSSL 3.5 or newer:

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name qulight.example.com;

    ssl_certificate     /etc/letsencrypt/live/qulight.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/qulight.example.com/privkey.pem;
    ssl_protocols TLSv1.3 TLSv1.2;
    # Hybrid post-quantum key exchange first, classical groups as fallback.
    ssl_ecdh_curve X25519MLKEM768:X25519:prime256v1:secp384r1;

    client_max_body_size 28m;         # qulight's default max_body_bytes

    location / {
        proxy_pass http://127.0.0.1:4318;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;          # the live tail is a Server-Sent Events stream
        proxy_read_timeout 15m;
    }
}
```

Caddy 2.10 or newer:

```caddyfile
qulight.example.com {
    tls {
        curves x25519mlkem768 x25519 secp256r1 secp384r1
    }
    reverse_proxy 127.0.0.1:4318 {
        flush_interval -1
    }
}
```

These two configs are not run by our tests: check them against your proxy's version and
docs. Then check what the proxy negotiates:

```sh
openssl s_client -connect qulight.example.com:443 -groups X25519MLKEM768 </dev/null 2>/dev/null | grep -i "negotiated\|group"
```

Senders then use `https://qulight.example.com` with their key:

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=https://qulight.example.com
export OTEL_EXPORTER_OTLP_HEADERS="x-api-key=ql_..."
```

`qulight hook` and `qulight import` refuse a plain `http://` server on another machine,
because the key and the content would travel unencrypted.

## Retention and remote storage

Days are stored per project and UTC day. Set `QULIGHT_RETENTION_DAYS` (and per project
`QULIGHT_PROJECT_RETENTION_DAYS=web=30,batch=7`) to delete old days, and
`QULIGHT_S3_BUCKET` to move sealed days to S3, R2 or MinIO after `QULIGHT_TIER_AFTER_DAYS`.
A size cap (`QULIGHT_RETENTION_MAX_BYTES`, `auto` by default) deletes the oldest days, never
the current one, before the store fills its disk; see
[retention by size](storage.md#retention-by-size). See [Storage design](storage.md) and
[Configuration](configuration.md). `GET /v1/storage` and the Storage view of the web UI show
disk use against the cap, remote use and retention status.

## Upgrades

Stop the service, replace the binary, start it again. On start it replays whatever the
write-ahead log holds that the store has not taken in yet, so a stop at any moment loses
nothing that was answered with `200 OK`.
