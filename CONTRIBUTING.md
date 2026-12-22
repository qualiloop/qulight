# Contributing

Thanks for helping with Qulight Observability. This file covers how to set up, what CI
checks and what we expect from a change.

## Sign your commits (DCO)

We use the [Developer Certificate of Origin](https://developercertificate.org) (DCO), not a
contributor licence agreement. There is nothing to sign up for. By adding a `Signed-off-by`
line to a commit, you state that you wrote the change, or otherwise have the right to submit
it, under the project's licence (Apache-2.0). You keep the copyright to your work.

Add the line with `git commit -s`. It uses the name and email from your git config:

```
Signed-off-by: Your Name <you@example.com>
```

Every commit in a pull request needs it; CI checks. To fix commits you already made, run
`git rebase --signoff main` and force-push your branch.

## Setup

1. Install [rustup](https://rustup.rs). Nothing else is needed globally.
2. Clone the repository. The first `cargo` command installs the toolchain pinned in
   `rust-toolchain.toml`, with `rustfmt` and `clippy`.
3. Optional, for the dependency check: `cargo install --locked cargo-deny`. To keep it out of
   your global Cargo directory, add `--root .toolchain` and run it from
   `.toolchain/bin` (ignored by git).

### Optional: a compiler cache for several checkouts

If you build the workspace in more than one folder (git worktrees, a second clone), a
compiler cache saves rebuilding the same dependencies in each one.
[sccache](https://github.com/mozilla/sccache) works with the pinned toolchain:

1. Download the release binary for your platform from the sccache releases page, check its
   `.sha256`, and put `sccache` in a folder outside the repository, for example
   `~/.cache/qulight-tools/` (no global install needed).
2. Set these in the shell you build from:

   ```sh
   export RUSTC_WRAPPER=/full/path/to/sccache
   export SCCACHE_DIR=/a/folder/outside/the/repo   # where cached crates go
   export SCCACHE_CACHE_SIZE=8G                    # oldest entries are dropped past this
   export SCCACHE_IGNORE_SERVER_IO_ERROR=1         # compile normally if the cache server fails
   export CARGO_INCREMENTAL=0                      # incremental crates are never cached
   ```

Each checkout keeps its own `target` folder; do not share one `CARGO_TARGET_DIR` between
checkouts that build at the same time (they wait on each other's build lock). Only
dependencies are shared between checkouts: workspace crates are cached per folder, because
their paths are part of the cache key. `sccache --show-stats` shows the hit rate. To turn it
off, unset `RUSTC_WRAPPER`: if it points at a missing file, every `cargo` build fails.

## Before you open a pull request

Run the same checks as CI:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo deny check
```

CI also builds the release binary on Linux, macOS and Windows and fails if it grows past
12 MB.

## Tests

Each crate with integration tests has one test binary, so the workspace links one binary
per crate and not one per file (linking is most of the build time on Windows).

- Put a new test file in `crates/<crate>/tests/it/<name>.rs` and add `mod <name>;` to
  `crates/<crate>/tests/it/main.rs`. Do not add a new `tests/<name>.rs`: cargo would build
  it as a binary of its own.
- Helpers shared by the files of one crate are in `tests/common/mod.rs`. `main.rs` loads
  them with `#[path = "../common/mod.rs"] mod common;`, and a test file uses them with
  `use crate::common;`.
- Files in one binary run at the same time, in one process. Do not set environment
  variables, change the working folder or use a fixed port or file name in a test. Use a
  temp folder and port 0.
- A test that runs longer than about 20 seconds in a debug build is split into slices that
  run side by side (see `crash_at_tiering_steps` in `crates/qulight-store/tests/it/tier.rs`)
  or does less work. Every test still runs in CI and in the merge suite.
- A crate with a single test file may keep it as `tests/<name>.rs`.

## Demo data for screenshots

`qulight-demo` (crate `crates/qulight-demo`) starts a server filled with made-up data, so
every web UI view has something in it. It is a development tool: it is not part of the
`qulight` binary, the container image or a release.

```sh
cargo run --release -p qulight-demo
```

It makes about 5,000 spans and log records over the past 6 days (chats, tool loops, agents,
failed calls, and Claude Code, Codex CLI and Gemini CLI sessions; all text and ids are
generated, no model is called), sends them over OTLP/HTTP like any exporter, and prints the
web UI address, by default <http://127.0.0.1:4320/>. Days before today are then sealed in
the background. Stop it with Ctrl-C, also while it is still making data.

- Data goes to `qulight-demo-<user>` in the system temp folder, marked by a
  `QULIGHT-DEMO.txt` file. Each run empties and refills it; `--keep` reuses it. It only
  ever empties a folder with that file and refuses any other folder with files in it. On
  Unix it also refuses a folder that belongs to another user or that others can write to.
- It listens on loopback only, with no key. `--listen` takes only loopback addresses.
- `--target http://127.0.0.1:4318` sends the same data to a server you already run on this
  machine (it must take data without a key), then exits.
- `--spans N`, `--days N` and `--text-scale PCT` change the amount; `--help` lists all options.

The README's images come from it: `node crates/qulight-ui/tests/browser.mjs
http://127.0.0.1:4320 <folder>` saves every view in dark and light at 1440 x 900, and
`docs/images/qulight-ui.gif` is made from four of them with ffmpeg (two seconds a frame,
960 pixels wide). The social preview, `docs/images/social-preview.png`, is a screenshot of
`docs/images/social-preview.html` at 1280 x 640.

## What we look for

- **Lightness first.** Memory, binary size, disk per span and start time are hard targets.
  Say in the pull request what a change costs in each, and measure it if it may be large.
  Every new dependency needs a reason.
- **No unsafe code** unless a benchmark shows the need. Each `unsafe` block needs a
  `// SAFETY:` comment and a crate-level `#[allow(unsafe_code, reason = "...")]`.
- **Tests** for every behaviour change. Use recorded or synthetic fixtures, not live model
  calls.
- **Standard formats.** Follow the OpenTelemetry GenAI semantic conventions where they apply.
- **Plain text.** Docs, messages and UI copy use plain words.
- **Numbers.** Mark estimates as estimates. Report failures as they are.

## Commits and pull requests

- Keep each pull request to one topic.
- Write commit messages in the imperative ("Add OTLP logs endpoint"), with a body that says
  why when it is not obvious.
- Update docs and tests in the same pull request as the code.

## Conduct

Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Security

Do not report security problems in public. See [SECURITY.md](SECURITY.md).
