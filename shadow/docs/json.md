# JSON output

Every command takes `--json`. Stdout is then exactly one JSON value (pretty-printed
by `serde_json`); anything human-readable goes to stderr, or is left out.

## Failures

When a command fails with `--json`, stdout holds one error object, and the exit code is
non-zero:

```json
{"error": "<message>", "code": 1}
```

`code` is the exit code. Early exits print the same shape: `nothing to claim` (3) and a
wait that times out (124).

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | ok |
| 1 | error, or a merge or sync that left conflicts |
| 3 | nothing to claim |
| 124 | timeout (`wait --timeout`, `exec --timeout`) |
| other | `exec`: the exit code of the command it ran |

On a conflict, `merge` and `sync` print their report (not an error object) and exit 1.

## Null rules

A field that has no value is `null`, never omitted, unless it is noted as optional below.
Timestamps are RFC 3339 strings. Ids are UUID strings.

## Shapes

Notation: `string`, `bool`, `int`, `array<T>`, `T|null`.

- `init` → `{root: string, metadata: string, filesystem: string, reflinks: bool}`
- `new` → `{name: string, path: string, parent: string|null, owner: string|null, description: string|null}`
- `promote`, `approve`, `demote`, `fail`, `release` → `{name: string, state: string|null, message: string}`
- `reassign` → `{name: string, owner: string}`
- `claim` → `{name: string, role: "worker"|"reviewer", path: string, review: string|null, brief: string|null, synced: array<string>, needs_sync: array<string>, leader: string|null, tags: array<string>}`
  (for a reviewer, `path` is the review copy and `review` its usable name, e.g. `t.review-r1`; `synced` are the files brought in from the project and `needs_sync` the files that conflict with it, for a worker; the text output says "brought in N change(s)" and "conflicts with the project")
- `task <name>` → `{name, state: string|null, owner: string|null, reviewer: string|null, approvals: array<string>, reviews: int, brief: string|null, notes: array<object>, role: string|null, leader: string|null, tags: array<string>}`
- `task` (no name, with `--agent`) → `array<{name: string, state: string|null, role: string}>`
- `wait` → `array<{name: string, state: string, summary: string|null, changed_files: int|null}>`
- `path` → `{name: string, path: string}`
- `status` → `array<{name, status: "merged"|"active"|"idle", changed_files: int|null, path, parent: string|null, created_at, owner: string|null, description: string|null, state: string|null, summary: string|null, state_at: string|null, approvals: array<string>, reviews: int, leader: string|null, tags: array<string>}>`;
  with `--full`, each row also has `brief: string|null` and `notes: array<object>`; every row has `behind: bool` (the project merged after the task was made and after its last sync)
- `diff` → `array<{path: string, change: "added"|"modified"|"deleted"}>`
- `exec` → `{exit_code: int, stdout: string, stderr: string, timed_out: bool, truncated: bool}`.
  Each stream keeps only its last 20000 characters; `truncated` is true if either was cut.
  `exit_code` is 124 when `timed_out` is true.
- `commit`, `restore` → `{id: string, message: string}`
- `log` → `array<{id: string, workspace: string|null, message: string, timestamp: string}>`
- `merge` → the merge report: `{kind: string, merged: bool, written: array<string>, deleted: array<string>, conflicts: array<object>, output_workspace: string|null, conflicts_json: string|null, dry_run: bool}`.
  `merged` is `true` when nothing conflicted (for `--dry-run`, when it would not).
  With `--check`, it adds `check: null | {command, exit_code, output, passed}`; a failed check prints this report and exits 1, and nothing is merged.
- `merge --abort` → `{merge: string, aborted: bool}`
- `merge <a> <b> <c> …` and `merge --approved` (several workspaces, in order) → `{merged: array<string>, sent_back: array<{workspace: string, reason: string}>, skipped: array<{workspace: string, reason: string}>, conflict: null | {workspace: string, conflicts: array<string>}, remaining: array<string>}`. `skipped` lists the names that were no longer mergeable when their turn came (demoted, dropped or merged meanwhile). A conflict of a plain workspace stops the queue (exit 1); `--continue` prints the same shape. With `--check`, it adds `checks: array<{workspace: string, command: string, exit_code: int, output: string, passed: bool}>` (`output` is the last 4000 characters; exit 124 is a timeout); a failed check exits 1 when it stops a plain workspace. `merge --abort` with no names → `{aborted: string|null, merged: array<string>, remaining: array<string>}`.
- `merge --approved --dry-run` and `merge a b --dry-run` → `{previews: array<{workspace: string, report: object}>}` (each compared with the project as it is now, not cumulative).
- `revert <name>` → the merge report of the new merge that takes the latest merge of `<name>` back (same shape as `merge`; with `--check` a failed check exits 1 and reverts nothing)
- `conflicts` → `array<{merge: string, path: string, staged_path: string, resolved: bool}>`
- `resolve` → `{name: string, path: string, take: string}`
- `sync` → `{updated: array<string>, conflicts: array<string>}`
- `sync --clean-only <name>` → `{synced: array<string>, needs_sync: array<string>}` (exit 1 and nothing changed when a file conflicts)
- `sync --all` → `{synced: array<{workspace, files: array<string>}>, needs_sync: array<{workspace, conflicts: array<string>}>, skipped: array<{workspace, reason}>}`
- `drop` → `{name: string}`
- `undo` → `{operation: string, details: string|null}`
- `tag <name> --json` → `{name: string, tags: array<string>}`
- `events --json` → JSON Lines, not one value: one `{seq: number, at: string (UTC), kind: string, workspace: string, by: string|null, text: string, leader: string|null, tags: array<string>}` per line. `seq` only grows. `--follow` keeps the stream open and prints new events as they happen.

`checkout` and `touch` take no `--json`.

## Checks

`cargo test --test regressions every_command_prints_one_json_value` runs every command
with `--json` and checks that each output parses as one value with the fields above.
