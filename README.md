## Working on

- Add workspace states (working, done, failed) for agents: `shadow done <ws> -m "summary"` (or `--failed`) marks a task finished, `shadow status --json` shows each state, and `shadow wait <ws>...` returns as soon as one is done or failed, without holding the database lock. `merge` refuses a workspace that is still working unless `--force`. The MCP server exposes them as `shadow_done` and `shadow_wait` tools and also sends a notification on each change, so a main agent is told when a worker finishes.
- Add MCP support so agents can create, inspect, run commands in, diff and merge workspaces through a Model Context Protocol server instead of typing CLI commands.
- Add conflict tools to list conflicts, choose the project or workspace version for a file, and continue or abort a merge without editing markers by hand.
- Add workspace sync so a long-running workspace can pull in the latest project changes and surface conflicts early.
- Allow new workspaces to start from a saved checkpoint, not only from another workspace.
- Add workspace expiry and a cleanup command for idle, merged and dropped workspaces, old checkpoints and undo data, with age filters and a dry-run mode.
- Add project hooks for workspace creation, before and after merges, and conflict resolution so setup, formatting and notifications can run automatically.
- Add machine-readable output for every command with a documented JSON schema, so agents and scripts can rely on stable fields.
- Add shell completions and prompt integration that shows the current workspace and changed file count.
- Support macOS workspaces with APFS copy-on-write cloning, matching the cheap workspaces available on Linux.
- Allow workspace changes to be exported and imported as patches for review, CI and moving work between machines.
