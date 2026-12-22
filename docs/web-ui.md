# Web UI

`qulight serve` has a built-in web UI on the same port as OTLP and the API. Open
<http://127.0.0.1:4318/> (or `/ui`).

Every view is a table with a search box on top, a tab per view and a status bar at the bottom.
The colours and the logo are the ones of the Qulight website.

| View | What it shows |
|---|---|
| Traces | Browse traces newest first, with the agent and a short preview of captured user input. Select **Hide prompts** before screen sharing. This browser remembers the setting. A recovered trace has a successful root span and a failed step. The error filter includes these traces. Click a row to inspect it. |
| Sessions | Sessions the same way, with their number of traces. |
| Trace | Opens wide over the list. Its totals in one row, then the span tree with a timeline (model calls blue, agents outlined, tools and the rest grey, errors red), the selected span's details beside it (messages, tool calls, tokens, cost, metadata), and the conversation rebuilt from the stored messages. Download it as Markdown or JSON Lines. |
| Session | Opens over the list like a trace. Turns (what the user asked, the reply, the tools used, tokens, time and cost, with totals), the whole conversation, and all spans as a tree. Coding-agent sessions (Claude Code, Codex CLI, Gemini CLI and others) read as a list of turns: traces that share a prompt id or turn id are one turn, and log events with neither join the turn running at their time. The Total row adds up the duration of the turns, so it is shorter than the session, which also has the pauses between them; a trace that is part of several turns counts once in it. |
| Dashboard | Cost, tokens, traces, spans, model calls and errors for the range; a table with a row per model and a column per UTC day, stronger blue for bigger values; tables by model, service and source, each with its spans. Only the values that drill down are links (underlined on hover): a day's value shows that model's traces of that day, a model, service or source (or its span and call counts) shows its traces. Rows are not selected or highlighted, and nothing is boxed when it opens. The model column stays opaque when the table is scrolled sideways, so the days never show through it. (This view was called Usage; old `#/usage` links still work.) |
| Live | New spans as they are stored, newest first, with the same filters. Pause and resume. |
| Storage | Disk use against the size cap: bytes used, the cap (and whether it is `auto`), the share of it used, bytes in remote storage, days deleted to stay under the cap, and the write-ahead log. Then a row per project: local and remote bytes, its own cap and share of it, days kept, oldest and newest day. With a project key it shows that project only. See [retention by size](storage.md#retention-by-size). |

Colours follow the system light or dark setting. Long lists only draw the rows in view, so
a list of 100,000 rows scrolls like one of 30. In a narrow window the less important columns
go away (the trace itself has them all), and on a phone the rows are taller.

## Lists

- **Opening.** A row is one target: click anywhere on it (or press `Enter` on the focused row)
  to open its trace or session. There is no cell to select in a list; `j` and `k` (or down
  and up) move the row cursor. Nothing is marked when a view opens; the first `j`, `k`, arrow
  or Tab into the list shows the cursor on the first row. It opens wide over the list, and the address says which one is
  open (`#/traces?trace=<id>`), so the link can be shared. `Esc`, the Close button, a click
  beside it or the browser's back closes it, and the list is as it was: same rows, same place,
  no new request, and the row you opened keeps its marker. Old `#/trace/<id>` and `#/session/<id>` links open the same way.
- **Copying a value.** In an open trace or session every field has its own copy button (shown
  on hover): the totals at the top and each fact of the selected span.
- **Checking rows.** Tick the box at the start of a row (or press `Space`); Shift and a click
  ticks every row from the last one; the box in the header ticks every loaded row. A bar shows
  how many are checked and what can be done with them: **Export JSONL** and **Export OTLP**
  download their spans through `GET /api/v1/export` (at most 500 traces or sessions at once),
  **Copy** copies them as tab-separated text, **Clear** unticks them, **Delete** deletes them
  (below). There is no compare view yet, so there is no compare action.
- **Deleting.** **Delete** on the checked rows first asks the server how many traces that is
  (a dry run: nothing changes) and shows it in a dialog; only **Delete N traces** in that
  dialog deletes them, and the list loads again. For sessions it deletes every trace of each
  checked session (at most 100 sessions, or 500 traces, at once). Deleted traces leave every
  view at once and the disk within the hour ([deleting data](delete.md)). Deleting needs an
  `admin` key, or none when the page comes from a server on this machine that takes data
  without a key; otherwise the dialog says so.
- **Sorting.** Click a column header (or press `s` on a column) to sort by it; again to turn
  the order round; the open tab loads the list newest first again. Sorting orders the rows that are
  loaded, without a new request; the status bar says "by <column>". The API always pages
  newest first, so on a list with more pages the order is that of the loaded rows only.
- **How many.** The line above the list says how many traces the range has. When the filters
  allow it, this is one cheap request to the usage totals (`GET /api/v1/usage?group_by=none`,
  read from the per-day totals the server keeps), made only after the first page when there
  are more pages. With a text search, a cost or token bound or `status:ok` those totals would
  count something else, so it says "More than N" until every page is loaded, and then the
  exact number; a search still running says "N found so far". Sessions show the loaded count.
- **Filters by click.** `Ctrl` and a click (`Cmd` and a click on macOS) on a value (a model,
  source, service, status, name) adds it as a filter and does not open the row. While the
  pointer is on a row the row is tinted and these values get a faint dotted underline. The
  line above the list says which key to use. On a row, `f` lists the row's models and sources
  to filter by. The checkbox cell only checks the row.
- **Adding up.** Drag over rows, Shift-click, or press Shift and the arrow keys. The status bar
  shows the sum and average of the column the cursor is in, or of the cost when the column
  has no numbers; with rows checked it adds up those. `Ctrl+C` copies the checked rows, else
  the selected ones (in a list, at least the row the cursor is on), as tab-separated text with
  a header, ready to paste in a spreadsheet; in other tables, with one row it copies the cell.
  Names and prompts come from whoever sends the traces, so in
  copied rows a value that starts with `=`, `+`, `-`, `@` or a quote gets an apostrophe in
  front, and a spreadsheet does not run it as a formula. A single cell is copied exactly as
  it is: check it before you paste it in a spreadsheet.
- **Unknown values.** A span whose model has no known price shows "no price" in the cost
  column, not $0; one sent without an end time shows "no end" as its duration. The span
  details say when a start time was missing or more than a day ahead (then the time
  received is shown).

In Spans, use **First error**, **Next error**, **Longest span** or **Missing parent**
when available. Longest includes child time. An absent parent may simply be outside
the loaded view. A span with no reported status gives no evidence of success.

## Search and filters

Paste a full 32-character hexadecimal trace ID and press Enter to open it directly.
Use `text:VALUE` to search the same characters inside message content instead.
Content search excludes arbitrary attributes. The Storage page estimates days to
the cap or disk exhaustion from retained bytes per calendar day when at least two
days are available and retention or tiering has not distorted that estimate.
This is an approximation, especially after imports or changing traffic.


Press `/` (or click the search box) and type. Words are searched in messages, tool calls and
outputs; `name:value` filters. The two can be mixed: `refund model:gpt-5 status:error cost>0.1`.
A search over many days returns what it found every 2 seconds and goes on by itself
("Searching older days") until the page is full or the range is searched.

Text conditions stack. **+ Add filter** above the list adds one from a form (Contains, Does not
contain, Matches regex, or a field), and each shows as a chip you can remove on its own. Tick
**Whole word** with Contains to match whole words only (`q_match=word`): `error` then finds
`error:` but not `errors`, and a trace list reads the word index of sealed days, which is much
faster over a long range. One text at a time can be a whole-word one. Next to the count, a
list says how the server searched: "Word index used" or "Content read" (the answer's
`search_path`). In the search box:

| Filter | Matches |
|---|---|
| `refund` | Traces with a span whose content contains it (the API's `q`) |
| `word:refund` | Traces with a span that has the whole word (`q` with `q_match=word`) |
| `text:refund` | One more "contains" condition (`q_all`); every one must be found, each in any span |
| `not:test` | Traces with no span that contains it (`q_not`) |
| `regex:"order [0-9]+"` | Traces with a span whose content matches the regular expression (`q_regex`; add `(?i)` to ignore case) |
| `model:` `provider:` `source:` `service:` `kind:` `name:` `agent:` `user:` `session:` | The field, as in the [query API](query-api.md#filters). Quote values with spaces: `agent:"support bot"`. Commas mean any of them. |
| `status:error`, `status:ok` | Failed or not |
| `cost>0.1` `cost<1` `tokens>1000` `tokens<5000` | Totals of at least or at most that much |
| `text:"model:x"` | Text that would otherwise read as a filter |

Put a backslash before a comma or a quote that is part of a value: `model:"a\, b"`. Clicking a
value does that for you.

Searches are kept: open a trace from the results and close it (or go back to the list from
another view), and the results are shown again without searching again, until you change or
remove a filter or reload with the open tab.

**Time range.** 24 hours, 7 days, 30 days, or **Custom…**: a start and an end, kept in the
address as `from` and `to`.
The range you pick stays when you switch between Traces, Sessions and the Dashboard (only the
range, not the other filters). An address that names its own range wins, and Back and Forward
return to the range each page had.

The address of the page holds the filters, so a link shows the same list. Following a value
of a filtered Dashboard keeps its filters.

An empty, unfiltered list checks for the first trace while you have the tab open.
Use **Refresh** to fetch the latest list. Hover over it to see when the results were fetched.
On the Dashboard, click the open tab or the selected time range to reload the totals.
An asterisk beside a cost means pricing information is incomplete. Select the cell to see coverage.

Cells show short numbers (`35k`, `$12,346`, `<$0.0001`). In
an open trace or session, while you are not typing in it, the search box shows the whole
value of the cell under the cursor: the full name or prompt, the exact cost, tokens in, out
and from the cache. Lists and the dashboard leave the search box to your query.

When the server is busy with another big query (`503`), the page says so, waits as long as
the server asks and tries again, up to 5 times. When a later page of a list cannot be loaded,
"Try again" goes on from there.

## Server version

Choose the version beside Search for [update instructions](install.md#updates).
Checks are off by default. With daily checks enabled the button shows a new release
when one is available. You can dismiss the notice for the rest of the page session
and still open the version button to see the instructions.

## Turning it off

The UI is on by default. Turn it off with `ui = false` in the config file,
`QULIGHT_UI=false` or `qulight serve --ui false` (see [configuration](configuration.md)).
Then `/`, `/ui` and the `/assets/` files answer 404 and no part of the UI is sent; the
query API, OTLP ingest and `/health` work as before. The server log says `web UI off`. A
build without the UI (below) has the same effect and is a little smaller.

## Keyboard

| Key | Does |
|---|---|
| `j` `k` (or down and up) | Next or previous row, span, turn or message |
| `h` `l` (or left and right) | Previous or next column (not in trace and session lists, where the row is the target); on a span's name: close it or go to its parent, and open it |
| Shift with `j` `k` (or the arrow keys) | Select rows |
| `PgDn` `PgUp`, `Home` `End` | A page down or up, first or last column (with `Ctrl`: first or last row) |
| `Space` | Check or uncheck the row (or the selected rows) |
| `s` | Sort by the column of the cursor; again for the other way round |
| `Ctrl+C` | Copy the checked rows, else the cell or the selected rows |
| `Enter` | Open the row; on a span: go to its details (`Esc` comes back) |
| `Ctrl` and a click (`Cmd` on macOS) | Filter by the value clicked |
| `f` | Filter by a model or source of the selected row (traces, sessions, live) |
| `Esc` | Close the trace or session, go back, drop the selection, or leave the search box |
| `/` | Search and filter |
| `1` `2` `3` | Tabs of a trace or session |
| `g` then `t`, `s`, `u`, `l`, `d` | Traces, sessions, dashboard, live, storage |
| `p` | Pause or resume live |
| `?` | Show the keys |

For screen readers the lists are tables with the `grid` role (the span tree `treegrid`), and
the cursor is their active row (trace and session lists) or cell (other tables). Each row's checkbox is named after the row, sortable headers
are buttons with `aria-sort`, and an open trace or session is a modal dialog: the page under it
is `inert` until it closes, and focus goes back to the row. Nothing on the page moves by itself
except new rows in Live.

## Keys and security

Select **Project** in the bottom bar to see your access or switch projects with
another read key. Qulight checks the new key before switching. A successful
switch opens a fresh trace list and clears the previous filters. The browser
remembers at most one key, and only if you ask it to.

On a shared server, use `auth = "required"` and HTTPS. Give each app an ingest
key and each teammate a separate read key per project. Expand **Create a
project on the server** for commands to run against the server's catalog.
The first key creates the project. See [access scopes and revocation](security.md#who-can-send-and-read).

**Storage → Retention settings** shows the current age limit and previews
the TOML for an operator to apply on the server. Select a project or, with
keyless local access, the server default. Zero disables age-based deletion.
Size caps still apply. Preserve existing project entries when editing the
[configuration](configuration.md) and restart the server. Environment variables
and command line flags override the file. Shortening retention can permanently
remove whole UTC days, including remote copies.

The UI reads data through the [query API](query-api.md) with the same rules as any other
client. When the server takes data without a key from this machine (the default, loopback
only), the UI from this machine needs no key. Otherwise it asks for a read key
(`qulight key create <project> --scope read`) and keeps it in the page's memory only;
it is stored in the browser (`localStorage`) only when you tick "Remember on this
device". "Forget key" removes it. To delete rows from a server that needs keys, give an
`admin` key (`--scope admin`) instead.

The page and its files are static and hold no data. They are sent with:

- a strict `Content-Security-Policy`: scripts, styles and images from this server only, no
  inline scripts or styles, requests to this server only, no frames
  (`default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:;
  connect-src 'self'; ...; frame-ancestors 'none'`);
- `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff`,
  `Cross-Origin-Opener-Policy: same-origin`;
- content-hashed file names (`/assets/app.<hash>.js`) cached for a year as `immutable`; the
  page itself is `no-cache` with an `ETag`, so a visit after the first sends a 304.

No fonts, scripts or images come from anywhere else; text from traces is put on the page as
text, never as HTML.

## How it is built

The UI is hand-written HTML, CSS and JavaScript in `crates/qulight-ui/assets/` with no
framework and no bundler: no Node or npm is needed to build Qulight Observability. One
component (`Grid` in `app.js`) draws every sheet; data bars, the usage table's blue and the
timeline are plain cells styled in CSS, with no chart library.
`crates/qulight-ui/build.rs` leaves out comment lines and indentation, names each file by its
BLAKE3 hash, points `index.html` at the hashed names, and gzips everything once at build time;
the binary holds the gzipped bytes and sends them as they are (or unzips them for the rare
client that does not take gzip).
Build without the UI with `cargo build --release --no-default-features --features parquet`.

The live view reads `GET /api/v1/tail`, a Server-Sent Events stream (see
[query-api.md](query-api.md#live-tail)); the store tells the API about each span as it is
added, which costs one atomic read per span while nobody is watching.

## Tests

- `cargo test -p qulight-ui`: the asset table, hashed names, headers, gzip, no comments in
  what is sent, and that leaving them out does not change strings, regular expressions or
  addresses.
- `cargo test -p qulight-ingest --test it web_ui::`: the page and assets over HTTP (headers,
  gzip and plain, 304, methods), `ui = false` (404, no asset sent), the live tail with keys,
  and turn grouping: it serves the Codex, Claude Code and Gemini CLI fixtures from
  `testdata/corpus` and runs `crates/qulight-ui/tests/turns.test.mjs` (Node, skipped when
  Node is missing) on their session views, which checks that each has two turns, every
  prompt is found and the turn totals add up to the session. It also checks that copied rows
  cannot start a formula, how numbers are written, that the search box reads back its own
  queries (stacked text conditions included), removing one filter of several, and the span
  tree (50,000 deep, and spans that are each other's parents).
- `cargo test -p qulight-api --test it`: stacked text conditions (`q_all`, `q_not`,
  `q_regex`) in trace and session lists and export, a page that drops rows, the trace count of
  usage, export of several traces or sessions, and the errors for bad values.
- `cargo test -p qulight-agent --test it`: the same options from the CLI and MCP (`--q-all`,
  `--q-not`, `--q-regex`, `--sort`, `--order`, several ids in export, the trace count).
- `cargo test -p qulight-api --test it tail::`: the tail's filters, project isolation, limits,
  slow and closed clients, `/api/v1/me`, usage grouped by two fields.
- `node crates/qulight-ui/tests/browser.mjs <url> [screenshot dir]`: a headless browser
  smoke test that drives an installed Chrome, Chromium or Edge through the DevTools protocol
  with Node's built-in WebSocket (Node 22 or newer, no npm packages, a throwaway browser
  profile). It opens every view in dark and light, checks the keyboard, a trace opening over
  the list (by `Enter` and by a click) and closing with `Esc` and back, checking rows and
  their actions (the checkbox never opens the row), the copy buttons in the overlay,
  sorting by a header, `Ctrl` and a click to filter (without opening the row), the live tail, that
  nothing breaks the Content-Security-Policy and that no request leaves the server, and
  prints the measurements below. Run it against a server with data, for example the
  synthetic corpus:

  ```sh
  cargo run --release -p qulight-corpus -- volume --out /tmp/corpus --spans 100000 --days 6 --format pb
  qulight serve --data-dir /tmp/pl &
  node crates/qulight-ui/tests/load-corpus.mjs /tmp/corpus http://127.0.0.1:4318
  node crates/qulight-ui/tests/browser.mjs http://127.0.0.1:4318 /tmp/shots
  ```
- `node crates/qulight-ui/tests/a11y.mjs <url> [out dir]`: Firefox, WebKit (the engine of
  Safari) and Chrome through Playwright, with Playwright, its Firefox and WebKit and axe-core
  installed in a git-ignored `.uitest` folder of the checkout (no global install; the steps
  are at the top of the file). Playwright's WebKit runs on Windows, Linux and macOS; it is
  not Safari itself, so a check in Safari on a Mac is still worth doing before a release.
  In dark and light it runs the smoke checks in each browser under the page's own
  Content-Security-Policy (the row cursor of the lists, selecting and copying rows, `Space` to check a row,
  `s` to sort, a query in the search box, `f` and the filter dialog, a trace over the list and
  `Esc`, the span tree, a busy server), then axe-core on every view at 1440 and 360 px wide and
  on the open dialogs (help, filter by, Add filter, time range) (WCAG 2.0, 2.1 and 2.2, levels A and AA, plus
  best practices, colour contrast included). Text that axe cannot judge (over a data bar) has
  its contrast computed against both colours behind it. It writes
  the results and each view's accessibility tree to the out dir; any finding fails it.

  ```sh
  mkdir .uitest && cd .uitest && echo '*' > .gitignore
  npm init -y && npm install playwright axe-core
  PLAYWRIGHT_BROWSERS_PATH=$PWD/browsers npx playwright install firefox webkit
  cd .. && PLAYWRIGHT_BROWSERS_PATH=$PWD/.uitest/browsers node crates/qulight-ui/tests/a11y.mjs http://127.0.0.1:4318 /tmp/a11y
  ```

- `node crates/qulight-ui/tests/messy.mjs <url>`: the same three browsers with messy data,
  which it sends itself (a trace 10,000 spans deep, spans that are each other's parents, a name of
  3,000 characters, a model with a comma, a trace that gets spans while it is open), broken
  addresses, a page that fails, going back to a row, and copying without the clipboard API. Same
  folder as above: `UITEST_DIR=.uitest`.

## Size and speed

The whole UI (script, styles, page and icon) is hand-written, with no framework, fonts or images
to load, and is about 36 KB gzipped. Comments, empty lines and indentation are left out at build
time, and a second visit takes the files from the browser cache.

- **Lists hold only the rows near the window,** however many are loaded, so a long list
  scrolls like a short one. Further pages load as you scroll.
- **Usage over many days is the heaviest view:** it draws a cell for every day and model.
- **The query API's times,** measured on an AWS server, are on the
  [benchmarks](benchmarks.md#lists-and-usage) page. Times in the browser were not measured there.

## Screenshots

[Traces, dark](images/web-ui/traces-dark.png), [session turns of a coding agent,
light](images/web-ui/session-turns-light.png), [a trace over the list,
light](images/web-ui/trace-light.png), [dashboard, light](images/web-ui/dashboard-light.png).
Taken with `browser.mjs` on `qulight-demo` data (debug build).
