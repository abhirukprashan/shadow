## Working on

- Start a new workspace from a saved checkpoint, not only from the project or another workspace.
- Add workspace expiry and a cleanup command for idle, merged and dropped workspaces, old checkpoints and undo data, with age filters and a dry-run mode.
- Keep Shadow's own files (baseline, checkpoints, logs) out of workspace folders, so agents only see project files.
- Write each event in the same transaction as the change it records, so a crash at the wrong moment cannot lose an event.
- Check several approved tasks with one `--check` run instead of one run per task.
- Find the merge a `revert` of `merge --out` undoes by workspace id, not by name, and let `revert --check` check again when the project changes during it, like `merge --check`.
- Detect files held open for writing on Linux before a merge replaces them (today only Windows can).
- Try the MCP roles in more MCP clients; Claude Code and OpenCode are tested.
- Fix `shadow claim --json` to include its documented `leader` and `tags` fields, which it currently omits.
- Add project hooks for workspace creation, before and after merges, and conflict resolution so setup, formatting and notifications can run automatically.
- Add shell completions and prompt integration that shows the current workspace and changed file count.
- Allow workspace changes to be exported and imported as patches for review, CI and moving work between machines.
- Support macOS workspaces with APFS copy-on-write cloning, matching the cheap workspaces available on Linux (later).
