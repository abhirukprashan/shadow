# Using Shadow with many agents, and yourself

Shadow gives every agent its own copy of your project (a workspace). Nothing
touches the project until a lead merges an approved task. You keep working in
the project folder the whole time.

## Install and start

```bash
git clone https://github.com/abhirukprashan/shadow && cd shadow/shadow
cargo build --release          # put target/release on your PATH
cd /path/to/your/project
shadow init --agents           # makes .shadow/ and adds the agent guide to AGENTS.md
```

## Three roles

- **Lead**: makes tasks, waits for them, merges what is approved.
- **Worker**: claims a task, edits in its workspace, runs tests, promotes it.
- **Reviewer**: claims a task in review, tests it in a private copy, approves or sends it back.

Add one MCP server per agent to Claude Code. `--agent` is that agent's name
(letters, digits, `.`, `-`, `_`). Save each agent's server to its own file
(`lead.mcp.json`, `w1.mcp.json`, `r1.mcp.json`) and start that agent with
`claude --mcp-config w1.mcp.json`. One shared `.mcp.json` would give every
session every server. The lead's file:

```json
{
  "mcpServers": {
    "shadow-lead": {
      "command": "shadow",
      "args": ["mcp", "--lead", "--agent", "boss"]
    }
  }
}
```

Worker (`w1.mcp.json`; each further worker gets its own file and name):

```json
{ "mcpServers": { "shadow": { "command": "shadow", "args": ["mcp", "--worker", "--agent", "w1"] } } }
```

Reviewer (`r1.mcp.json`):

```json
{ "mcpServers": { "shadow": { "command": "shadow", "args": ["mcp", "--reviewer", "--agent", "r1"] } } }
```

Or with the CLI: `claude mcp add shadow -- shadow mcp --worker --agent w1`.
`shadow claim <task>` (MCP `claim` with `workspace`) takes that one task.
Add `--tag x` (repeatable) to claim only tasks with that tag. `--chief` with
`--agent` is for a session that may do anything; you at the terminal are
already the chief. Each session lists only the tools its role may use.

## The loop each role runs

- Lead: `new_tasks` (name, brief and optional `tags` for each), `wait` (until tasks are approved), `merge` with `approved`.
- Worker: `claim`, then edit files in the returned path and run `exec` (tests), then `promote`. Repeat.
- Reviewer: `claim` (a reviewer gets a private copy), `exec` or `read` to test, then `approve` or `demote` with findings.

A task that conflicts at merge goes back to its worker with a note. Without
MCP the same steps are CLI commands: `shadow new --task`, `claim`, `exec`,
`promote`, `approve`, `merge --approved` (see `src/cli/agents.md`).

## Coding alongside

You can edit in the project folder or in a workspace of your own
(`shadow new mine`, then `cd "$(shadow path mine)"`). A merge is three-way: it
keeps your edits to the same file when they touch other lines, and stops with
a conflict (leaving your file as it is) when they touch the same lines.

- `shadow status`: every workspace; a task shows its state (working, review, approved, failed).
- `shadow events --follow`: a live feed of claims, promotions, approvals and merges.
- `shadow revert <workspace>`: take a merge back with a new merge, even after later merges.
- `shadow undo`: roll back the latest operation (use it right after your own).

## Known limits

- On Windows (NTFS) a workspace is a full copy: there is no copy-on-write, so big projects take disk space and time per workspace.
- Undo goes one level back only.
- `drop` is final; its undo works only until the next operation.
- A merge replaces files by rename. On Windows it stops with a message if another program has a file open for writing; on Linux and macOS it cannot tell, and a program that keeps a file open (a log writer) can write into the old copy. Save files or close them before a merge.
- Events can be lost if Shadow is killed at one exact moment.
- Shadow's own files (`.shadow-baseline*`, `.shadow-artifacts`, `.shadow-lock`) are visible in workspaces; never edit them. They are never merged.
- `revert` cannot take back merges made before merged files were stored.
