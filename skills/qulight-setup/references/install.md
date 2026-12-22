# Installation and servers

Run `qulight --version`. If it works, return to the main skill.
If not, tell the user Qulight is not installed and ask before installing. Use the
official install script for the OS. It downloads the release for this system, checks
its SHA-256 against the release's signed checksum list, and needs no root or
administrator rights:

```sh
# Linux and macOS
curl -fsSL https://github.com/qualiloop/qulight/releases/latest/download/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://github.com/qualiloop/qulight/releases/latest/download/install.ps1 | iex
```

On Linux and macOS it installs to `~/.local/bin`; if that folder is not on the PATH, call
`~/.local/bin/qulight` directly for the rest of the steps and tell the user. On Windows
it adds the folder to the user PATH, so a new shell may be needed. Never install
Qulight another way (no third-party packages, no `sudo`) unless the user asks.


- **This computer, while you work:** the user runs `qulight serve` in another terminal
  (or you start it in the background if they agree). Always choose a private directory outside the project with `--data-dir`.
- **This computer, always on:** `qulight service install` starts it now and at every
  login, for this user only, with no administrator rights.
- **Docker:** `docker run -d --name qulight -p 127.0.0.1:4318:4318 -p 127.0.0.1:4317:4317 -v qulight-data:/data ghcr.io/qualiloop/qulight:latest`.
  The container needs a key on every request.
- **A server the user already runs:** ask for its address and set
  `QULIGHT_ENDPOINT=<address>` for the commands below. Check whether a key is needed.

Then rerun `qulight init --json` in the app.

**If `server.key_needed` is true** and `server.key_in_env_file` is false, a key is
needed. Verify the environment file is ignored and untracked before any write.
Ask the user to run `qulight init --write` themselves (it makes an ingest key
when the CLI has local access to the running server catalog), or `qulight key create <project>` on the server
(`docker exec qulight /qulight key create <project>` for Docker), and put the key in
`.env`. Never make a key yourself and never ask the user to paste it to you.
