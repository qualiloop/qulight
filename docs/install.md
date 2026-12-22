# Install Qulight Observability

Qulight Observability is one static binary, `qulight`. It runs on your own computer or on a
server: on your computer it is for you and your tools; on a server your team and your apps
send to it from other machines (see [Deployment](deployment.md)).

The quickest way is to let your coding agent do it. Paste this into it, in the folder of
your AI project:

```text
Set up Qulight tracing in this project, following https://github.com/qualiloop/qulight/blob/main/skills/qulight-setup/SKILL.md
```

It installs Qulight with the script below if it is missing (it asks first), starts the
server, adds tracing to your app and checks storage. It then looks for a fresh trace
from your app. See
[Agents](agents.md#let-your-coding-agent-set-it-up).

To do it yourself, pick one way to run it:

- [Install script](#install-script) (Linux, macOS, Windows)
- [On your own computer](#on-your-own-computer): start it at login, for a developer
- [Container image](#container-image) (Docker, Docker Compose)
- [Linux service](#linux-service) (systemd)
- [Manual download](#manual-download) or [build from source](#build-from-source)

Then [send it data](send-data.md).

## Install script

Linux and macOS (x86_64 and arm64):

```sh
curl -fsSL https://github.com/qualiloop/qulight/releases/latest/download/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://github.com/qualiloop/qulight/releases/latest/download/install.ps1 | iex
```

The script checks the archive against the release's `SHA256SUMS` file.
It uses [cosign](https://docs.sigstore.dev) to verify the checksum signature
when available. Otherwise, a signed-in [GitHub CLI](https://cli.github.com)
can verify the archive's build provenance with `gh attestation verify`.
If verification fails, installation stops. [Verify a download](#verify-a-download)
explains both methods.

Without either tool, the installer warns and checks only SHA-256. The archive
and checksum come from the same source, so this alone cannot authenticate the publisher.
Pass `--require-signature` (`-RequireSignature` on Windows) to refuse a checksum-only
install. The default folders need no administrator rights.

| | Linux, macOS | Windows |
|---|---|---|
| Installs to | `~/.local/bin/qulight` | `%LOCALAPPDATA%\Programs\qulight\qulight.exe` |
| PATH | prints a hint if the folder is not on it | adds the folder to your user PATH |

Options:

```sh
# A given version, into a system folder
curl -fsSL .../install.sh | sudo sh -s -- --version v0.1.0 --dir /usr/local/bin
# Fail unless the signature checks out (needs cosign, or gh logged in)
curl -fsSL .../install.sh | sh -s -- --require-signature
```

```powershell
# As environment variables when piped into iex
$env:QULIGHT_VERSION = 'v0.1.0'; irm .../install.ps1 | iex
# Or as parameters when run as a file
.\install.ps1 -Version v0.1.0 -Dir C:\Tools\qulight -NoModifyPath -RequireSignature
```

`QULIGHT_DOWNLOAD_URL` points either script at another folder of release files (a mirror).

Run it:

```sh test background
qulight serve
```

It listens for OTLP/HTTP on `127.0.0.1:4318` and OTLP/gRPC on `127.0.0.1:4317`.
New stores started in Git checkouts use the per-user data folder when available.
Outside a checkout the default is `./data`. Existing local catalogs stay in place.
Check the location printed at startup or choose one with `--data-dir`.
See [Settings](#settings).

## On your own computer

For a developer who wants every coding agent and script on their machine traced, all the
time. Four steps, no administrator rights.

**1. Install** with the [install script](#install-script).

**2. Start it at login:**

```sh
qulight service install
```

It starts `qulight serve` now and at each login, for your user only:

| | Windows | macOS | Linux |
|---|---|---|---|
| Started by | Task Scheduler task `Qulight`, at your logon | LaunchAgent `~/Library/LaunchAgents/qulight.plist` | systemd user unit `~/.config/systemd/user/qulight.service` |
| Data | `%LOCALAPPDATA%\qulight\data` | `~/Library/Application Support/qulight/data` | `~/.local/share/qulight/data` |
| Log | `%LOCALAPPDATA%\qulight\logs\qulight.log` | `~/Library/Logs/qulight/qulight.log` | `journalctl --user -u qulight` |

It listens on `127.0.0.1` only (`4318` for HTTP, `4317` for gRPC), so nothing outside
your computer can reach it, and no key is needed. On macOS and Linux a crash restarts it;
on Windows it starts again at the next login (`qulight service status` says how to start it
sooner).
`qulight service install --dry-run` prints the file and the commands and changes nothing.

```sh
qulight service status      # installed? answering? where are data, log and settings?
qulight service uninstall   # stop it and remove the login entry
```

**If you already run `qulight serve`,** install stops before it changes anything, because
the two cannot share an address. They also keep their data in different folders: `serve` in
`data` below the folder you started it from, the service in the folder in the table. Stop
`serve` first (Ctrl+C). To keep its traces, do one of these before you install:

- Leave the folder where it is and put its full path in `qulight.toml`:
  `data_dir = '/full/path/to/data'`.
- Move the folder, so that it becomes the data folder in the table. Do this only when that
  folder does not exist yet.

`qulight service status` also says when the server that answers is not the service.

If your settings make the service listen on all addresses (`0.0.0.0` or `[::]`), both look
on the loopback address only. They do not see another server that listens just on a network
address of this computer, so check for one yourself.

Uninstall removes only what install added and prints the folders that hold your data and
settings, so you can delete them too if you want nothing left. Run `qulight service
install` again after you move the binary or change the settings; it replaces the old
entry. Settings go in `qulight.toml` in your user config folder (see [Settings](#settings)):
the service does not see variables set in your shell. On Windows a console window may
flash for a moment at login while the server starts; it closes by itself. On Linux the
server runs while you are logged in (`loginctl enable-linger` keeps it running after you
log out); WSL needs systemd turned on.

**3. Hook up a coding agent:**

```sh
qulight hook install claude-code   # or codex, gemini, cursor, copilot, cline, opencode
claude mcp add qulight -- qulight mcp   # optional: let the agent read its own traces
```

See [Send data](send-data.md#coding-agents) for each agent and [Agents](agents.md) for
the MCP server.

**4. Open the UI** at <http://127.0.0.1:4318/> ([Web UI](web-ui.md)).

## Updates

Select the version beside Search to see the installed version and update instructions.
The server makes no update requests by default. To check once, run `qulight update --check`.
To install the latest stable release, run `qulight update` as the owner of the executable.
Skip this command if a package manager owns your installation. Use that manager to upgrade.

The updater checks the download against both the GitHub release digest and `SHA256SUMS`.
If `cosign` is on the path it verifies the signature against the release workflow and exact tag.
Use `qulight update --require-signature` to refuse installation when `cosign` is missing.
The candidate must report the expected version before it can replace this executable.

For the running login service, expect a brief interruption. Qulight checks the current
service before replacing its executable and waits for the new service to answer its
HTTP health check. It then allows up to a minute for the expected version to report
that it opened the trace store. If any check fails it restores the previous
executable and tries to restart it. This restores the program only. Back up important
data before upgrading. Follow the [restore checklist](storage.md#verify-a-restore-before-upgrading). Restart a foreground server or a separately managed system
service yourself.

Choose one policy in the [configuration file](configuration.md) and restart the server
to apply it. For the login service, run `qulight service install` again after changing
the setting.

| Setting | Behaviour |
| --- | --- |
| `updates = "off"` | No background checks. This is the default. |
| `updates = "notify"` | Check GitHub when the server starts and every 24 hours. The version button shows when a release is available. |
| `updates = "auto"` | Also install verified releases for a running login service. Requires a writable installation, an HTTP health check, and `cosign` on the service's path. Other deployments only show notifications. |

For example, `qulight settings set updates notify` edits your user configuration.
The same policy is available as `QULIGHT_UPDATES` or `qulight serve --updates`.
Release checks send no trace, project or key data. The browser only reads the cached
result from your server. Installation is unavailable through the web UI and MCP.
Automatic installation attempts are at least 24 hours apart, including after a rollback.
Check the service log and the service folder's `update.log` for failures.

For Docker, use the image tag shown in the UI. Update the Compose image, pull it and
run `docker compose up -d` with the same project and data volume. For a standalone
container, recreate it with the same settings and `/data` volume.

## Container image

The image holds the static binary on an empty (`scratch`) base: no shell, no libc, no package
manager. It runs as user 65532, keeps data in the `/data` volume and listens on all
interfaces inside the container, so **every request needs an API key**.

```sh
docker run -d --name qulight -p 127.0.0.1:4318:4318 -p 127.0.0.1:4317:4317 \
  -v qulight-data:/data ghcr.io/qualiloop/qulight:latest
docker exec qulight /qulight key create my-app
docker exec qulight /qulight key create my-app --scope read
```

Each key is shown once. Store both securely. Send the first key in the app's
`x-api-key` header (see [send data](send-data.md)). Open <http://127.0.0.1:4318/>
on the host and enter the second key to view the same project. The ingest key
cannot read traces. Images support `linux/amd64` and `linux/arm64` with tags
`latest`, `X.Y` and `X.Y.Z`.

With Docker Compose, use [`deploy/docker-compose.yml`](../deploy/docker-compose.yml):

```sh
docker compose -f deploy/docker-compose.yml up -d
docker compose -f deploy/docker-compose.yml exec qulight /qulight key create my-app
docker compose -f deploy/docker-compose.yml exec qulight /qulight key create my-app --scope read
```

It publishes the ports on `127.0.0.1` only; remove that prefix to accept data from other
machines. Build the image from a checkout with `docker build -t qulight .`.

The image has a health check that runs `/qulight health` every 30 s (it asks the server for
`/health`; the image needs no shell or curl for it), and the Compose file repeats it.
`docker ps` shows the state. From outside: `curl -fsS http://127.0.0.1:4318/health` prints
`ok` and the state and size of the write-ahead log (`qulight health --verbose` prints the
same). The check fails (503) only while the log refuses writes on a full disk; the server
takes data again by itself once there is room. See
[Storage design](storage.md#when-the-log-grows-faster-than-the-store).

### Behind a reverse proxy

Set `QULIGHT_AUTH=required` whenever qulight sits behind a reverse proxy (nginx, Caddy,
Traefik, a load balancer), even one on the same machine. With the default `auto`, a server
that listens only on loopback takes requests without a key into the `default` project. It
refuses keyless requests that carry `Forwarded`, `X-Forwarded-For`, `X-Forwarded-Host` or
`X-Real-IP` headers or a non-loopback `Host`, but a proxy that sends none of those (nginx
`proxy_pass` does not add them by default) would make every request from the internet look
local.

Behind a proxy, qulight speaks plain HTTP and gRPC and the proxy does TLS. Give it
post-quantum key exchange (X25519MLKEM768), as qulight's own TLS clients use: see
[security/cryptography.md](security/cryptography.md#tls-on-the-server). Without a proxy,
qulight can serve TLS itself: see [built-in TLS](deployment.md#built-in-tls).

## Linux service

[`deploy/systemd/qulight.service`](../deploy/systemd/qulight.service) runs qulight as its
own system user with most of the system locked away from it (read-only file system except
its data folder, no capabilities, a system call filter).

```sh
sudo install -m 0755 qulight /usr/local/bin/qulight   # or: install.sh --dir /usr/local/bin
sudo useradd --system --no-create-home --home-dir /var/lib/qulight --shell /usr/sbin/nologin qulight
sudo install -m 0644 deploy/systemd/qulight.service /etc/systemd/system/qulight.service
sudo systemctl daemon-reload
sudo systemctl enable --now qulight
journalctl -u qulight -f
```

Data lives in `/var/lib/qulight`. Settings go in `/etc/qulight/qulight.env` as
`QULIGHT_*` variables (the file is optional), then `sudo systemctl restart qulight`:

```sh
# /etc/qulight/qulight.env: accept data from other machines (keys become required)
QULIGHT_HTTP_LISTEN=0.0.0.0:4318
QULIGHT_GRPC_LISTEN=0.0.0.0:4317
```

The unit caps memory at 256 MiB (`MemoryMax=`); raise it in an override
(`sudo systemctl edit qulight`) if you raise `max_inflight_bytes` or `max_connections` a lot.

Create keys as the service user, so the files keep the right owner:

```sh
sudo -u qulight qulight key create my-app --data-dir /var/lib/qulight
```

## Manual download

Each release has these files:

| File | What it is |
|---|---|
| `qulight-x86_64-unknown-linux-musl.tar.gz` | Linux x86_64, static (musl) |
| `qulight-aarch64-unknown-linux-musl.tar.gz` | Linux arm64, static (musl) |
| `qulight-x86_64-apple-darwin.tar.gz` | macOS Intel |
| `qulight-aarch64-apple-darwin.tar.gz` | macOS Apple silicon |
| `qulight-x86_64-pc-windows-msvc.zip` | Windows x86_64 (also runs on Windows on Arm through emulation) |
| `qulight.cdx.json` | Software bill of materials (CycloneDX JSON) |
| `install.sh`, `install.ps1` | The install scripts |
| `SHA256SUMS` | SHA-256 of every file above |
| `SHA256SUMS.sigstore.json` | Sigstore signature bundle for `SHA256SUMS` |

The Linux binaries have no dynamic dependencies at all; the macOS ones link only the system
library; the Windows one includes the C runtime.

### Verify a download

```sh
sha256sum --check --ignore-missing SHA256SUMS      # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity-regexp '^https://github\.com/qualiloop/qulight/\.github/workflows/release\.yml@refs/tags/v' \
  SHA256SUMS
```

Every archive and image also has a GitHub build provenance attestation (this is what the
install script checks when cosign is missing and `gh` is logged in):

```sh
gh attestation verify qulight-x86_64-unknown-linux-musl.tar.gz --repo qualiloop/qulight   --signer-workflow qualiloop/qulight/.github/workflows/release.yml
gh attestation verify oci://ghcr.io/qualiloop/qulight:latest --repo qualiloop/qulight
cosign verify ghcr.io/qualiloop/qulight:latest \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity-regexp '^https://github\.com/qualiloop/qulight/'
```

The image also carries an SBOM and provenance in its registry attestations
(`docker buildx imagetools inspect ghcr.io/qualiloop/qulight:latest --format '{{json .SBOM}}'`).

## Build from source

You need [rustup](https://rustup.rs); `rust-toolchain.toml` pins the toolchain.

```sh
cargo build --release --locked -p qulight
./target/release/qulight --version
```

That is a build without profile-guided optimisation (PGO). Native Linux and Apple silicon
release builds use PGO. An instrumented build runs a training load
(`bench/pgo/train.sh`), and its profile steers the release build. The profile of each
release is published with it (`qulight-<target>.profdata`), so the same binary can be
built again from the source and that profile:

```sh
RUSTFLAGS="-Cprofile-use=$PWD/qulight-x86_64-unknown-linux-musl.profdata" \
  cargo build --release --locked -p qulight --target x86_64-unknown-linux-musl
```

PGO makes lists and usage faster and takes less CPU to ingest, for a somewhat bigger binary.
The numbers on the [benchmarks](benchmarks.md) page are from builds without it.

## Settings

Every setting can be a flag, a `QULIGHT_*` environment variable or a key in a TOML config
file. Flags win over variables, variables over the file. The file is the one named by
`--config` or `QULIGHT_CONFIG`; with neither, `qulight/qulight.toml` in your user config
folder is read if it exists (`%APPDATA%\qulight\qulight.toml` on Windows,
`$XDG_CONFIG_HOME/qulight/qulight.toml` or `~/.config/qulight/qulight.toml` elsewhere).
A `qulight.toml` in the working folder is never read on its own: anyone who can write to
that folder could otherwise change the settings. `qulight serve --help` lists them all;
the common ones:

| Variable | Default | |
|---|---|---|
| `QULIGHT_DATA_DIR` | `data` | catalog and write-ahead log |
| `QULIGHT_HTTP_LISTEN` | `127.0.0.1:4318` | OTLP/HTTP address, or `off` |
| `QULIGHT_GRPC_LISTEN` | `127.0.0.1:4317` | OTLP/gRPC address, or `off` |
| `QULIGHT_AUTH` | `auto` | `auto`: keys required unless only on loopback; `required`; `none` |

**Request limits.** `max_body_bytes` (the request as sent), `max_decoded_bytes` (after
gzip or zstd) and `max_inflight_bytes` (all requests in memory at once) are 28 MiB each,
enough for one default SDK batch of 512 spans of about 50 KB. A request over a limit gets
`413` and is not retried; one that arrives while others fill `max_inflight_bytes` gets `429`
and the exporter sends it again. A gzip or zstd body counts its compressed bytes only until
they are decompressed, so a gzip body of 11 MB that inflates to 20 MB is taken (both are
under their own limits). Requests over 4 MiB, protobuf or JSON, go to the write-ahead log
in pieces of about 4 MiB. Raise all three together, and `client_max_body_size` in a reverse
proxy, if your batches are larger; see [Send data](send-data.md#batch-sizes-and-request-limits).

**Keyless writes on loopback.** With `auth = "auto"` and every listener on a loopback
address (the default), a request without a key is accepted into the `default` project. That
keeps a one-machine setup to one command, but it means any program or user on the same
machine can write to `default` (keys still protect every other project). On a shared machine,
or behind a reverse proxy, set `QULIGHT_AUTH=required` and create a key per project.

A connection with no request in flight for 60 seconds is closed (HTTP/1 and HTTP/2), so idle
clients cannot hold all `max_connections` slots. OTLP exporters reconnect on their own.

### Retention, sealing and remote storage

Spans are stored per project and per UTC day. Once a day is over it is sealed: its files are
merged into one file and compressed harder. Sealing runs inside `qulight serve`, one day at
a time, and waits while more than a quarter of `max_inflight_bytes` is in use by requests, so
it does not add its memory on top of a burst.

| Variable | Default | |
|---|---|---|
| `QULIGHT_RETENTION_DAYS` | `0` | delete days older than this, a whole day at a time; `0` keeps all |
| `QULIGHT_PROJECT_RETENTION_DAYS` | none | per project, over the default: `web=30,batch=7` |
| `QULIGHT_RETENTION_MAX_BYTES` | `auto` | past this many local bytes the oldest whole days are deleted, never the current UTC day; a size (`50GiB`), `auto` or `off` |
| `QULIGHT_PROJECT_RETENTION_MAX_BYTES` | none | a size cap per project, checked as well: `web=20GiB,batch=5GiB` |
| `QULIGHT_SEAL_AFTER_MINUTES` | `60` | seal a day this long after it ends (UTC) |
| `QULIGHT_SEAL_IDLE_MINUTES` | `10` | and once it got no new span for this long |
| `QULIGHT_SEAL_MAX_WAIT_MINUTES` | `60` | or, when late spans keep coming, once the oldest waited this long (at least the idle time) |

In the TOML file, per-project retention can be a table:
`project_retention_days = { web = 30, batch = 7 }`, and so can the size caps:
`project_retention_max_bytes = { web = "20GiB", batch = "5GiB" }`. Projects named there are
created in the catalog if they do not exist yet.

The size cap keeps a store without `retention_days` from filling its disk. `auto` (the
default) is set once at start: what the store holds plus the free space on its disk, less
10% of that sum, and at least 1 GiB left free. On a 100 GiB disk with 90 GiB free and an
empty store that is 81 GiB (90 GiB less 9 GiB). It is never set below what the store
already holds, so starting or upgrading never deletes anything by itself, and when the free
space cannot be read there is no cap. The write-ahead log does not count toward it: it has
its own limit (`wal_max_backlog_bytes`, at most 1 GiB under `auto`). Set a size to pin the
cap, or `off` to keep everything until the disk is full. Details in
[storage](storage.md#retention-by-size).

Sealed days can move to an S3-compatible bucket (Amazon S3, Cloudflare R2, MinIO and
others). Each tiered day keeps a small local file with its index, so lookups know which
parts to fetch and read only those with range requests. A day is uploaded, its size and
index checked against the local copy, recorded, and only then deleted locally. Retention
deletes the remote copy first.

| Variable | Default | |
|---|---|---|
| `QULIGHT_S3_BUCKET` | none | bucket to use (must exist); setting it turns tiering on |
| `QULIGHT_S3_ENDPOINT` | AWS for the region | like `http://127.0.0.1:9000` or `https://<account>.r2.cloudflarestorage.com` |
| `QULIGHT_S3_REGION` | `us-east-1` | signing region; `auto` for R2 |
| `QULIGHT_S3_PREFIX` | none | key prefix in the bucket |
| `QULIGHT_S3_PATH_STYLE` | `true` | `endpoint/bucket/key` URLs; `false` for `bucket.endpoint/key` |
| `QULIGHT_S3_ACCESS_KEY_ID` | `AWS_ACCESS_KEY_ID` | access key |
| `QULIGHT_S3_SECRET_ACCESS_KEY` | `AWS_SECRET_ACCESS_KEY` | secret key; never logged or sent (requests are signed) |
| `QULIGHT_TIER_AFTER_DAYS` | `7` | move sealed days older than this |

Keep the secret in the environment or in a config file only you can read, not on the
command line. The key needs `s3:PutObject`, `s3:GetObject` and `s3:DeleteObject` on the
prefix.

`GET /v1/storage` shows disk use, remote use, retention and tiering status as JSON. It needs
a key that may read (`--scope read` or `--scope full`); an ingest-only key gets 403. With a
key it covers that key's project; without one (only where keyless requests are allowed) it
covers every project. It shows sizes and dates, never stored content. Its `wal` object
holds the write-ahead log's `state` (`ok`, `backpressure`, `stopped-disk-full`,
`stopped-error`), `backlog_bytes`, `backlog_limit_bytes` and `free_bytes`.

```sh test
curl -s http://127.0.0.1:4318/v1/storage
```

```sh hidden
curl -s http://127.0.0.1:4318/v1/storage | grep -q '{'
```

## Release process (maintainers)

Push a protected tag `vX.Y.Z` matching `Cargo.toml`. This runs the docs checks.
Start the [release workflow](../.github/workflows/release.yml) against that tag
with `gh workflow run release.yml --ref vX.Y.Z`. All five platforms are selected
by default. Linux tests, formatting, Clippy, dependency checks, Docker, systemd
and TLS interoperability must pass before publication.

The workflow performs these steps.

1. Builds the selected binaries, checks linkage and size (12 MiB limit), and
   checks the version on native builds.
2. Writes the CycloneDX SBOM and `SHA256SUMS`, signs the checksums with Sigstore
   and adds build provenance attestations.
3. Creates the GitHub release with all files (a `-rc.N` style tag makes a pre-release).
4. Builds the `linux/amd64` and `linux/arm64` image from the same binaries, fails if either
   is 15 MiB or more, pushes it to `ghcr.io` with SBOM and provenance, and signs it.

Use `-f cross_mac=true` to build Apple Silicon on Intel macOS without PGO or
a native smoke test. To omit a platform, pass its flag as false, for example
`-f macos_arm64=false`. The other flags are `macos_x64`, `windows_x64`,
`linux_x64` and `linux_arm64`. A skipped platform needs an earlier stable
release. The default installer and updater follow a platform marker to that
release and verify its original files. An explicit version pin stays exact.
Omitting either Linux target leaves the multi-platform container unchanged.

Routine CI runs the Rust checks on Linux. In Actions, use **CI** then **Run
workflow** to add Windows or macOS tests, packaging, TLS or footprint checks.
Extra Windows and macOS tests and the footprint checks are optional on releases.

The base image of the source build is pinned by digest in the `Dockerfile`; when bumping
`RUST_VERSION` or `ALPINE_VERSION`, update `RUST_IMAGE_DIGEST` too
(`docker buildx imagetools inspect rust:<version>-alpine<version>`).

### Release protection

Two repository settings restrict publication to maintainers.

1. **Release tags are protected.** A tag ruleset on `v*` lets only repository admins create,
   move or delete release tags.
2. **Publishing waits for approval.** The `release` and `image` jobs in
   `.github/workflows/release.yml` run in the `release` environment, which needs a
   maintainer's approval and only accepts `v*` tags. The build runs first; signing and
   publishing start after someone approves the run on GitHub.

A fork of this repository needs the same two settings (Settings, Rules, Rulesets and
Settings, Environments) before its own release workflow is safe.
