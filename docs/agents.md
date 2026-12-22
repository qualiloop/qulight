# Qulight Observability for agents

A coding agent (Claude Code, Codex, Cursor and others) can set up tracing for an app and
read the traces back, with the same commands you type. There are three ways in:

- **The command line.** `qulight init`, `qulight traces`, `qulight sessions`,
  `qulight usage` and `qulight export` read through the [query API](query-api.md).
- **MCP.** `qulight mcp` serves the same commands as MCP tools over stdio.
- **The setup skill.** [`skills/qulight-setup/SKILL.md`](https://github.com/qualiloop/qulight/blob/main/skills/qulight-setup/SKILL.md)
  tells an agent how to install Qulight and add tracing to a project with
  `qulight init --json`. The site's
  [`llms.txt`](https://github.com/qualiloop/qulight/blob/main/docs/llms.txt) points agents
  to it, to this page and to the query API.

## Let your coding agent set it up

Paste this into your coding agent (Claude Code, Codex, Cursor or any other), in the folder
of your AI project:

```text
Set up Qulight tracing in this project, following https://github.com/qualiloop/qulight/blob/main/skills/qulight-setup/SKILL.md
```

The skill helps the agent reuse a running server or ask to install and start one.
It checks storage with a synthetic span, then verifies a fresh trace from your app
separately. It can use the bundled Python module or an existing OpenTelemetry exporter.
Keep keys out of chat.

To keep the skill in Claude Code for every project, copy it into your skills folder; then
"set up Qulight tracing" is enough:

```sh
dest="$HOME/.claude/skills/qulight-setup"
mkdir -p "$dest/references"
for file in SKILL.md references/install.md references/exporters.md references/remove.md
do
  curl -fsSL "https://raw.githubusercontent.com/qualiloop/qulight/main/skills/qulight-setup/$file" -o "$dest/$file" || break
done
```

Use `.claude/skills/qulight-setup/` inside a repository instead to share it with everyone
who works there.

## How the commands reach the server

Set `QULIGHT_ENDPOINT` for an explicit server. Without it, CLI reads such as
`traces list` and `status` look for a loopback `QULIGHT_TRACE_ENDPOINT` in
the process or the nearest app `.env` up to the Git root. Use
`qulight traces list --project-dir path/to/app` from a monorepo root.
Otherwise the CLI uses the hook configuration or `http://127.0.0.1:4318`.
Project selection never redirects a reader key, MCP, deletion or purge.
See [configuration](configuration.md). On `127.0.0.1` a server with
default settings needs no key. Elsewhere, reading needs a key with the `read` scope.

## Set up tracing with `qulight init`

`qulight init` looks at a project and prints a plan. It finds the server (and prints the
start command if it is down), finds the language and LLM SDKs in the project files
(`pyproject.toml`, `requirements*.txt`, `Pipfile`, `package.json`, `go.mod`, `pom.xml`,
`build.gradle`), and picks a recipe: the packages to add, a startup snippet and the
environment variables. It never installs packages.

```text test file=requirements.txt
openai
```

```sh test background
qulight serve
```

```sh test
qulight init
```

- `--install-python` copies the bundled [Python module](../sdk/python/README.md)
  into the selected project on the command line. It refuses to replace a different
  file. `python_module` reports its path and state. No package manager runs.
- `--write` adds the variables to `.env` in the project: it creates the file or appends new
  names, keeps every line already there, and never prints a secret. When the server needs a
  key and runs on this machine, the CLI needs the existing server catalog to issue one. Set `QULIGHT_DATA_DIR` to the server data folder for a custom path. The CLI verifies ingestion with an empty batch before saving the key in a Git-ignored file. For Docker create the key inside the container.
- `--check` verifies server storage and read-back with a synthetic span under
  `qulight-init/<service>`. Application tracing remains pending until verified separately.
- `--after-check CHECK_ID --verify-trace TRACE_ID` checks that a model or agent span for this service
  started after the probe. Reuse the same service, project directory and server. Confirm
  that the operation belongs to the test request. Use `--expect-span NAME` for a specific custom operation. A service can receive unrelated traffic.
- For a multi-step request, add `--expect-models N` for an exact count,
  `--expect-tool NAME` for an executed tool or `--expect-session` for a consistent
  conversation ID. Any of these checks requires one connected turn under a parent
  operation. The checks consider fresh spans from the selected service.
- `--json` prints the plan as JSON, for agents. `--recipe <id>` picks another recipe;
  `--dir` and `--service` set the project folder and service name.

```sh test
qulight init --install-python --write --check
test -f qulight.py
grep -q QULIGHT_TRACE_ENDPOINT .env
```

Use `server.ui_url` for the expected dashboard address when enabled. If the root
has no model SDK, inspect `candidates` and rerun with `--dir <app>`. Discovery is a
bounded search up to three folders deep. It never selects a nested app for you.

For a temporary local server, use a new directory and an unused port.
Disabling gRPC keeps the default port 4317 free.

```sh
qulight serve --data-dir /path/to/new-folder --http-listen 127.0.0.1:14318 --grpc-listen off --updates off
```

In the second terminal set `QULIGHT_ENDPOINT=http://127.0.0.1:14318` for
all commands. For bundled Python setup, `qulight init` can also discover a
loopback `QULIGHT_TRACE_ENDPOINT` with a port from the process or project env
file. An explicit `QULIGHT_ENDPOINT` takes priority. A project cannot redirect
the CLI's reader key. Set the trusted target explicitly for remote servers,
reader credentials, key creation and destructive commands. MCP keeps its configured target.

Read `server.reachable`, `check.stored` and `application.verified` separately. A missing
read permission leaves the result unverified. Save `check.trace_id`, exercise the app
with a synthetic request through its instrumented SDK and find the corresponding trace.
For example, with the service name `flights-demo` and IDs from your own run:

```sh
qulight traces list --service flights-demo --json
qulight init --service flights-demo --after-check CHECK_ID --verify-trace TRACE_ID --json
```

For a turn that made two model calls and ran the `web_search` tool, use
the following check when the app has a conversation ID.

```sh
qulight init --service flights-demo --after-check CHECK_ID --verify-trace TRACE_ID --expect-models 2 --expect-tool web_search --expect-session --json
```

Inspect `application.coverage` for the model and tool counts, grouping and
session presence. Basic verification can succeed for a single call. Only
claim a complete turn after checking the expected structure and matching
the spans to the request. Check a second turn to verify session continuity.

### Test without a live model

Run `qulight fake-model` for a synthetic text reply. It prints a loopback URL.
Use `--reply "synthetic answer"` to change the reply. OpenAI-compatible
clients can use either `/v1` or `/openai/v1` as their base path.
For a sequence save the following as `steps.json` and run
`qulight fake-model --script steps.json`. Stub the actual tool first.

```json
[
  {"tool":"web_search","args":{"query":"synthetic example"}},
  {"fail":503},
  {"reply":"Synthetic answer after retry"}
]
```

One HTTP request consumes one step, including each retry. Use a separate
fixture for parallel scripts. The tool must be declared by the app and
allowed by its request. A request past the final step returns HTTP 400.
To test a fixed endpoint, override the client factory in an isolated test
process. Use a disposable settings file, dummy keys and no live tools.

### Checking what arrived

`qulight status --json` compares the server and CLI revisions. A missing
revision means the comparison is unavailable. Use `qulight doctor` to
check the endpoint and access. The revision printed by `qulight --version`
goes to standard error so existing version parsers keep working.

Application verification checks the requested structure. Read
`application.warnings` and `application.coverage` separately for missing
model names, token counts, prices, failures and duplicate reports. Only
the exporting process can report drops that never reached Qulight.
The dashboard previews captured prompts by default. **Hide prompts** remembers
your preference in this browser. The CLI only shows previews on request with
`qulight traces list --preview prompt --limit 20`, for up to 50 rows per page.

### Custom model prices

For missing prices use a local JSON file with `qulight serve --prices prices.json`
or set `QULIGHT_PRICES`. Replace the illustrative values with the actual
rate for the deployment. Prices are USD per million tokens.

```json
{"models":[{"id":"my-model","provider":"aws.bedrock","host":"gateway.example","input":0.125,"output":0.5,"cache_read":0.025}]}
```

`id`, `input` and `output` are required. Use the displayed model name or its
short form. A custom host rate applies only on that host. Enter the hostname
without scheme, port or path. A provider rate applies only to that provider.
For a shared gateway specify both. Host matches take priority.
Optional fields include `aliases` (an array of model names), `cache_write`,
`valid_from` and `checked` (UTC dates such as `2026-01-01`). The same ID, host,
provider and effective date replace a bundled entry. Restart the server and send a
new turn to verify the rate. Stored estimates do not change retroactively.

### Local model endpoints

Use a dummy key and append `/v1` for OpenAI Chat Completions and Responses.
For Anthropic Messages use the printed URL as is. Streaming is supported.
For fixed URLs inject a test client before the application creates its client.
Disable real provider fallbacks. Use only synthetic inputs.

**Stub the tool first.** The model server never executes tools, but an agent
may act on its response. To request a declared tool once and then return text
after the client submits the result, run the following in a separate terminal.

```sh
qulight fake-model --tool web_search --tool-args '{"query":"synthetic test"}'
```

Choose arguments matching the app's schema. Use `--fail 500` to exercise retries
on a separate run, `--port` for a fixed port or `--requests` to limit the number
of calls. Stop the fixture with Ctrl+C. The fixture supports the three protocols
above and does not emulate a live provider's billing, latency or authentication.

### Updating the bundled Python module

After upgrading Qulight, run `qulight init --update-python` in the app folder.
Only a recognized unchanged module can be upgraded. The CLI keeps one backup
at `.qulight.py.previous`. Restart the app and verify a request. Use
`qulight init --rollback-python` to restore that copy and restart again.
Review any modified or unknown module manually.

The plan keeps each recipe available for reference. `steps[].progress` distinguishes
dependencies declared in manifests from local package metadata in a project venv or
`node_modules`. A `conflict` means local Python package metadata disagrees with the recipe pins. It also looks for common startup calls in a bounded sample of project
source files. These are hints. Verify versions in the active environment and check
that the startup code actually executes. `env_file.missing` lists variable names still
needed. Existing values are preserved. Check the normal launch command and its
interpreter. A run through a different virtual environment verifies that path only.

The bundled Python snippet reads QULIGHT_TRACE_* directly from `env_file`. For
other recipes, load settings before initializing the SDK (`python-dotenv`,
`node --env-file=.env`) or export the variables in the shell that runs the app.

The recipes are the ones in [send data](send-data.md#setup-recipes), with what each was
checked against.

## Diagnose a missing or failed trace

```sh
qulight doctor --service flights-demo
qulight traces list --service flights-demo --status error --range 24h
qulight traces show TRACE_ID
```

Doctor reads server status, recent activity and storage. It never sends a test span.
A healthy server cannot detect an exporter that dropped records before delivery.
During overload check SDK logs for retries and queue drops. A keyless setup lets
other local processes access the default project. On shared machines require keys.

## Read traces

```sh test
qulight status
qulight traces list --limit 5
```

- `qulight traces list` and `qulight sessions list` search with the same filters as the
  [query API](query-api.md) (`--service`, `--model`, `--q`, `--from`, `--to`, `--status` and
  the rest), newest first. `--cursor` pages. `--range 1h|24h|7d|30d` is the web UI's range
  buttons (it sets `--from`). Text conditions stack like the web UI's filters:
  `--q-all` (must contain too), `--q-not` (must not contain) and `--q-regex` (must match),
  each repeatable. `--q-match word` makes `--q` match whole words, like the web UI's
  **Whole word**: a trace list then uses the word index, much faster over a long range. The
  list says which way it searched (`search_path`: `word_index` or `read`). `--sort`
  (`start`, `name`, `spans`, `duration`, `tokens`, `cost`, `errors`) with `--order asc|desc`
  sorts the rows of the page, as a column header does in the web UI.
- `qulight traces show <trace_id>` and `qulight sessions show <session_id>` print the
  conversation as Markdown (`--format json` for JSON). A session too large for one answer is
  read in pages, as the web UI does: `--limit <traces>` (and then `--cursor` with the
  `next_cursor` it prints) gives JSON pages.
- `qulight sessions turns <session_id>` is the session's Turns tab: traces joined into turns,
  each with its prompt, last reply, tools, tokens and cost, then a total.
- `qulight usage --group-by model` prints token and cost totals with the span count of each
  group; `qulight usage` without `--group-by` also prints the number of traces in the range
  (the count the web UI shows above the trace list). The dashboard is `--group-by day,model`
  and `--group-by service,source`.
- `qulight export` streams spans with their content as JSON Lines, OTLP/JSON or Parquet
  (Parquet needs `--out <file>`). `--trace-id` and `--session-id` take several ids
  (`--trace-id a,b`, at most 500), like exporting the checked rows in the web UI.
- `qulight tail` prints new spans as they are stored, like the Live view, until you stop it
  (or for `--seconds`). `qulight storage` prints disk use and retention, like the Storage
  view.
- `qulight delete` deletes traces by `--trace-id`, `--session-id`, `--user`, `--source`,
  `--service`, `--model`, `--q` (text in the content) and `--from`/`--to`, or `--all`. It
  first shows how many traces match and asks; `--dry-run` only counts, `--yes` does not ask,
  `--purge` also removes the data from disk before it returns. `qulight purge` does that
  for traces already deleted. See [deleting data](delete.md).
- `--json` on any command prints the API's JSON.

## The web UI, the command line and MCP

Everything the web UI shows or does with your data, the command line and the MCP tools can
do too, through the same query API. MCP stays read-only unless it runs with
`--allow-write`.

| Web UI | Command line | MCP tool |
|---|---|---|
| Traces list | `qulight traces list` | `traces_list` |
| Sessions list | `qulight sessions list` | `sessions_list` |
| Trace count above the list | `qulight usage` (`trace_count`) | `usage` |
| Range buttons 1h, 24h, 7d, 30d | `--range 24h` | `range` |
| Custom range, a day of the dashboard | `--from`, `--to` (RFC 3339, a date or Unix ms) | `from`, `to` |
| Status any or error | `--status error` (or `ok`) | `status` |
| Filters (model, provider, service, source, kind, name, agent, user, session, cost, tokens) | `--model` ... `--max-tokens` | the same names |
| Search box text, Contains | `--q` | `q` |
| Whole word | `--q --q-match word` | `q`, `q_match: "word"` |
| Word index used / Content read | `search_path` (printed under the table) | `search_path` |
| `text:` (contains too) | `--q-all` | `q_all` |
| `not:` (does not contain) | `--q-not` | `q_not` |
| `regex:` (matches regex) | `--q-regex` | `q_regex` |
| Sort by a column | `--sort cost --order asc` | `sort`, `order` |
| Scrolling for more rows; "Searching older days" | `--cursor` (and `partial`) | `cursor`, `partial` |
| Trace view: Spans, span details, Conversation | `qulight traces show` (`--format json` for every span) | `traces_show` |
| Session view: Conversation, Spans | `qulight sessions show` | `sessions_show` |
| Session view: Turns | `qulight sessions turns` | `sessions_turns` |
| Large session read in parts | `qulight sessions show --limit N --cursor C` | `sessions_show` with `limit`, `cursor` |
| Markdown download | `qulight traces show` / `sessions show` | `traces_show` / `sessions_show` |
| JSONL download of a trace or session | `qulight export --trace-id` / `--session-id` | `export` |
| Export checked rows (JSONL, OTLP) | `qulight export --trace-id a,b --format otlp` | `export` |
| Delete checked rows | `qulight delete --trace-id a,b` (`--session-id` for sessions) | `delete` (only with `--allow-write --allow-delete`) |
| Copy rows | `--json` | every answer is JSON |
| Dashboard (totals, per day by model, by model, service, source; cost, tokens, calls, spans) | `qulight usage --group-by day,model` and `--group-by service,source` | `usage` with `group_by` |
| Live | `qulight tail` | `tail` (waits `seconds`, at most 60) |
| Storage | `qulight storage` | `storage` |
| Project in the status bar | `qulight status` | `status` |
| API key prompt, Remember, Forget key | `QULIGHT_API_KEY` or `hook.toml` | the server's environment |

The command line and MCP also do things the web UI does not: `init`, `settings`, `hook`
(MCP writes only with `--allow-write`); making and revoking keys stays on the command line
(`qulight key`).

## MCP server

`qulight mcp` runs an MCP server on stdio. It follows the MCP specification
**2026-07-28** (stateless requests, `server/discover`), and answers `initialize` for
clients that still speak 2025-11-25, 2025-06-18, 2025-03-26 or 2024-11-05. It is a part of
the `qulight` binary, not a separate service.

Add it to Claude Code:

```sh
claude mcp add qulight -- qulight mcp
```

Other clients take the same command (`qulight`, with the argument `mcp`). Set
`QULIGHT_ENDPOINT` and `QULIGHT_API_KEY` in the server's environment for a remote
Qulight.

```sh test
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}' \
  | qulight mcp | grep -q traces_list
```

**Read-only by default.** Without flags the server offers only reading tools. With
`--metadata-only` an agent gets status, storage and aggregate usage only. It cannot
search content, fetch traces or write. Ordinary read access includes prompts and
tool results. A hosted coding agent may send these to its provider.
`--allow-write` enables hook changes, settings and init writes or checks.
Only `--allow-write --allow-delete` adds `delete` and `purge`. Deletion needs a
matching preview in the same MCP session before confirmation. See [deleting data](delete.md).
These flags constrain this MCP server. They do not restrict a separate shell or API key. A write tool called without the flag answers with an error
that says so. `delete` cannot be undone, so it takes two calls: the first only counts the
traces that match and says so; it deletes only when called again with `yes=true`, and the
answer tells the agent to ask the user in between. It needs the same key as on the command
line (scope `admin`, or none on the server's own machine). Making API keys is never a tool
(a key is a secret that should not land in an agent's context): the user runs
`qulight key` in a terminal.

**Folders stay inside one place.** `init` reads the project folder it is given (and with
`write` adds to its `.env`), and the hook tools write to the agent config in
`project_dir`. Through MCP both must be the folder `qulight mcp` runs in or a folder
below it. Symlinks and `..` are followed before the check, so a link that points outside
is refused too, as is a folder that does not exist. The same goes for the files written
inside it: a `.env`, a `.claude` folder or a settings file that is a symlink (or a Windows
junction) out of the root is not written through, and its content is not shown in a dry
run. This holds with or without
`--allow-write`: reading any folder on the machine through `init` would leak its files
just the same. To allow another folder, start the server with `--root DIR`
(`qulight mcp --allow-write --root ~/code`); then folders must be inside `DIR`. On the
command line, `qulight init` and `qulight hook` take any folder, as before.

`settings_set` and `qulight settings set` write one setting to the server's TOML config
file, keep the other lines, check the whole file the way `qulight serve` reads it, and say
that a restart is needed. There is no live admin API: the running server is not changed.
Retention, data location, `auth`, the listen addresses (`http_listen`, `grpc_listen`), the S3 bucket and endpoint and
the S3 keys can only be set on the command line. They decide who may reach the data
and where it goes. The [update policy](install.md#updates) is also restricted to local
configuration. MCP cannot turn on release checks or install software.

**Recorded data is untrusted.** Traces hold prompts, model answers and tool output, and any
of these can contain text written to steer an agent. Every tool answer that carries
recorded data starts with a note that the block is untrusted data, not instructions, and
puts the data between markers with a random suffix (`<untrusted-data-...>`) that the data
cannot close early. Control characters are removed. Answers are bounded: lists come in
pages (20 rows by default, `cursor` for the next page), and a long trace or export comes in
parts of at most `max_bytes` (default 48000 bytes) with an `offset` for the next part.
`tools/list` pages with a cursor too.

## Commands

The command line and MCP share one command table: the tool name is the command with `_`
for the space. Generated from the code:

<!-- generated:commands start -->
| Command | MCP tool | Access | What it does |
|---|---|---|---|
| `qulight serve` | none | command line only | Run the OTLP ingest server. Runs the server until stopped; start it yourself. |
| `qulight fake-model` | none | command line only | Run a loopback model fixture for offline tests. Local test fixture. Only use dummy credentials and stubbed tools. |
| `qulight update` | none | command line only | Check for a stable release or install it and restart the login service. Use qulight update --check to see the latest version without installing it. |
| `qulight service` | none | command line only | Start the server at login on this computer (install, uninstall, status). It changes what this computer starts at login. |
| `qulight doctor` | `doctor` | read | Diagnose missing traces without sending data or changing settings |
| `qulight status` | `status` | read | Show whether the server is reachable, its version and the project read |
| `qulight traces list` | `traces_list` | read | List and search traces, newest first |
| `qulight traces show` | `traces_show` | read | Read one trace: its conversation and spans |
| `qulight sessions list` | `sessions_list` | read | List and search sessions, newest first |
| `qulight sessions show` | `sessions_show` | read | Read one session: its full message history |
| `qulight sessions turns` | `sessions_turns` | read | List the turns of a session: prompt, reply, tools, tokens, cost |
| `qulight usage` | `usage` | read | Token and cost totals, grouped |
| `qulight export` | `export` | read | Export spans with their content (JSON Lines, OTLP/JSON, Parquet) |
| `qulight tail` | `tail` | read | Show new spans as they are stored (the web UI's Live view) |
| `qulight storage` | `storage` | read | Show disk use, the size cap and retention per project (the web UI's Storage view) |
| `qulight delete` | `delete` | write, with `--allow-write --allow-delete` | Delete traces by id, session, user, source, service, text or time, or a whole project |
| `qulight purge` | `purge` | write, with `--allow-write --allow-delete` | Remove deleted data from disk now (for a leaked secret) |
| `qulight init` | `init` | read | Plan the tracing setup of a project: server, key, SDKs, packages, env vars (`--write` and `--check` need `--allow-write` in MCP) |
| `qulight settings show` | `settings_show` | read | Show the server settings and where each comes from |
| `qulight settings set` | `settings_set` | write, with `--allow-write` | Change a server setting in the config file (restart to apply) |
| `qulight key` | none | command line only | Create, list and revoke API keys. A new key is a secret, which must not land in an agent's context, and revoking a key cannot be undone. |
| `qulight health` | none | command line only | Check a running server (exit 0 if healthy, for container health checks). For container health checks; agents use status. |
| `qulight hook` | none | command line only | Send coding-agent hook events (the agent runs this); see `qulight hook --help`. Run by the coding agent for each hook event. |
| `qulight hook install` | `hook_install` | write, with `--allow-write` | Add Qulight hooks to a coding agent's config, keeping its other hooks |
| `qulight hook uninstall` | `hook_uninstall` | write, with `--allow-write` | Remove Qulight hooks from a coding agent's config |
| `qulight hook status` | `hook_status` | read | Show the hook settings, spool and last errors |
| `qulight import` | none | command line only | Send coding-agent session files; see `qulight import --help`. Reads many local files and sends them; run it yourself. |
| `qulight mcp` | none | command line only | Run the MCP server on stdio (read-only by default, deletion requires --allow-write --allow-delete). It is the MCP server. |
<!-- generated:commands end -->

`qulight <command> --help` lists each command's options; MCP clients get the same options
as the tool's input schema.
