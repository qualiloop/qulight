## Remove Qulight

Use the existing installation or a supplied executable. Never run init with write or
check during removal. If scope is unclear, propose project-only removal. Preview the
exact changes and confirm scope before removing anything. Preserve unrelated edits.

1. **Stop tracing this project.** Review the setup record, source and dependency
   history. Remove a copied `qulight.py` only when the record shows you added it, it
   remains unchanged and no other code relies on it. Keep existing environments.
   Remove only added instrumentation, exporter destinations and Qulight
   environment lines. Preserve shared OpenTelemetry providers and other exporters.
   For installed project hooks use `qulight hook uninstall --help` for that agent,
   checking the config path and preview first. Remove only dependencies introduced
   solely for this integration with the project package manager. Regenerate and
   inspect lockfile changes. Leave ambiguous entries alone and report them.
   Run the project's safe baseline again. Keep the server, shared skill, existing
   keys, logs, local spool and historical traces. A project-specific key may be
   revoked separately by its owner after checking other consumers.
2. **Uninstall the shared server, keeping data.** First identify other apps, the
   deployment method, data locations, pending spool and config. Warn about affected
   apps. For a login service run `qulight service uninstall` as its owner before
   removing the binary. Stop only the identified foreground process or container.
   Keep the volume. Use the original package manager or remove only the confirmed
   user-installed executable and its dedicated PATH entry. Preserve developer builds.
   Remove only confirmed Qulight-specific MCP registrations, hooks and skill copies.
   Confirm startup entries are gone and the retained data location still exists.
3. **Erase data only with separate explicit confirmation.** Show the exact project,
   server, local paths, volumes, bucket scope, backups and affected users first.
   For one project use scoped delete with dry run, then purge only after approval.
   Never erase the whole store to remove one project. For complete removal, verify
   a backup if requested, stop writers and the server, then remove only approved,
   exclusive locations. Treat remote objects, backups, exports and spool files as
   separate choices. Report what remains. Never delete a shared bucket or parent folder.
