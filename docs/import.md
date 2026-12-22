# Import from other tools

`qulight import <source> [PATH...]` sends what coding agents leave on disk, for agents and
past sessions that were not traced live. The spans have the same shape as those of
[`qulight hook`](quickstart.md#5-coding-agents-through-qulight-hook) and go to the same
server with the same settings.

| Source | What it reads | Default place |
|---|---|---|
| `claude-code` | Claude Code transcripts | `~/.claude/projects`, or `$CLAUDE_CONFIG_DIR/projects` |
| `codex` | Codex CLI rollout files | `~/.codex/sessions`, or `$CODEX_HOME/sessions` |
| `aider` | Aider's analytics log (tokens and cost) and chat history (prompts and answers) | `.aider.chat.history.md` in this folder and `$AIDER_ANALYTICS_LOG` |
| `cline`, `roo` | Cline or Roo Code task folders | the extension's VS Code storage |
| `hook` | Saved hook payloads (`.jsonl`, or `.json` files in a folder, read in name order), replayed as `qulight hook` would have sent them | none: PATH is required |

A PATH may be a file or a folder (searched recursively).

## Try it

Start a server, if one is not running yet:

```sh test background
qulight serve
```

Save two hook payloads of a Claude Code turn, as a tool that logs hooks would, and import
them. `--dry-run` reads and counts without sending:

```sh test
cat > saved-hooks.jsonl <<'EOF'
{"session_id":"import-demo","hook_event_name":"UserPromptSubmit","cwd":"/work/app","prompt":"Add a health check."}
{"session_id":"import-demo","hook_event_name":"Stop","cwd":"/work/app"}
EOF
qulight import hook saved-hooks.jsonl --agent claude-code --dry-run
qulight import hook saved-hooks.jsonl --agent claude-code
```

```sh hidden
curl -s "http://127.0.0.1:4318/api/v1/sessions/import-demo?format=markdown" | grep -q 'Add a health check'
```

Running an import again sends only what is new: ids come from the files, and a ledger in
the hook data folder records what the server accepted.

```sh test
qulight import hook saved-hooks.jsonl --agent claude-code
```

Your own agents' history:

```sh
qulight import claude-code --dry-run      # count what ~/.claude/projects holds
qulight import claude-code                # send it
qulight import codex ~/.codex/sessions/2026
qulight import aider ~/.aider-analytics.jsonl .aider.chat.history.md
```

## What to expect

- Most of these formats are not documented by their agents, so they are read best effort:
  lines of an unknown shape are counted and skipped, and the data is marked
  `qulight.import.best_effort`.
- A turn that looks unfinished waits until its file has not changed for 10 minutes, so a
  session still in progress is not sent half-done. `--all` sends it anyway.
- `--no-content` leaves out prompts, responses and tool input and output.
- Files over 256 MiB and lines over 16 MiB are skipped.
- The key comes from `QULIGHT_API_KEY` or `hook.toml`, or from stdin with
  `--api-key-stdin`. `--api-key` works but warns: the key ends up in shell history and the
  process list.

`qulight import --help` lists every source and option; the shared settings are in
[Configuration](configuration.md#hook-and-import-settings).

## From other observability tools

Tools that export OpenTelemetry can send to Qulight directly: point their OTLP exporter at
it ([Send data](send-data.md)). Qulight reads the attribute shapes of OpenLLMetry,
OpenInference (Arize Phoenix), the Vercel AI SDK, Langfuse SDKs, Logfire and LangSmith, so
existing instrumentation keeps working. Tools that read the Langfuse public API can read
Qulight through its [Langfuse-compatible subset](query-api.md#langfuse-compatible-subset).

There is no importer for other tools' stored data yet. A one-off move works through their
own OTLP or JSON export, converted to OTLP/JSON and sent to `/v1/traces`.
