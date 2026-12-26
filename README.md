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

## Security fixes

- [ ] Stop `resolve --take` from writing through symlinked parent directories during sync conflict resolution.
- [ ] Validate `.shadow-sync-sides` is a real directory before `sync` writes conflict sides.
- [ ] Reject a symlinked `.shadow` directory during `init` instead of writing state through it.
- [ ] Reject a symlinked `.shadow-workspaces` directory instead of cleaning `check-*` directories through it.
- [ ] Reject a symlinked `.shadow/creating` directory before init cleanup deletes through it.
- [ ] Reject a symlinked `.shadow/undo` directory before cleanup deletes through it.
- [ ] Reject a symlinked `.shadow/merge.lock` file instead of truncating through it.
- [ ] Refuse `init --agents` when `AGENTS.md` is a symlink or not a regular file.
- [ ] Require the checkpoint owner or lead to run `restore`.
- [ ] Identify review copies by their `review_of` task id and exact expected name, not just a `.review-<agent>` suffix.
