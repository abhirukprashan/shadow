# Shadow

[![Test](https://github.com/abhirukprashan/shadow/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/abhirukprashan/shadow/actions/workflows/test.yml)
[![Release](https://img.shields.io/github/v/release/abhirukprashan/shadow?include_prereleases)](https://github.com/abhirukprashan/shadow/releases)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](https://github.com/abhirukprashan/shadow#license)

Multi-agent orchestration for coding projects.

Shadow runs AI coding agents in parallel with tasks, isolated workspaces and review. A lead
creates work, workers implement and test it, reviewers approve or send it back, and Shadow
merges approved changes safely into your project.

## Features

- **Multi-agent orchestration** — task queue, leads, tags, approvals, review copies and a live event feed.
- **Isolated workspaces** — every agent edits its own workspace; the project changes only when work is merged.
- **MCP and CLI** — a role-scoped MCP server for lead, worker, reviewer and chief agents, plus a full CLI. Works with Claude Code, OpenCode, Codex or any agent that can run commands.
- **Safe merges** — three-way merging, dry-run previews, merge checks, conflict markers, sync, revert and undo.
- **Scriptable** — stable `--json` output for commands, documented exit codes and command timeouts.
- Runs on **Linux and Windows**.

## Quick Start

```bash
# Build and install
git clone https://github.com/abhirukprashan/shadow.git
cd shadow/shadow
cargo install --locked --path .

# Use Shadow in a project
cd /path/to/project
shadow init
shadow new feature-auth
shadow exec feature-auth -- cargo test
shadow merge feature-auth --check "cargo test"
```

Prebuilt binaries are available on the [Releases](https://github.com/abhirukprashan/shadow/releases) page.

### With Coding Agents

```bash
shadow init --agents
```

Shadow can coordinate a team over the CLI or MCP: a lead creates tasks, workers claim and promote them, and reviewers approve or send them back.

```bash
shadow new login --task --brief "Add a login check"
shadow mcp --lead --agent boss
shadow mcp --worker --agent w1
shadow mcp --reviewer --agent r1
```

## Documentation

- [Agent and multi-agent guide](shadow/docs/guide.md)
- [JSON output reference](shadow/docs/json.md)
- [Manual testing guide](shadow/docs/testing.md)
- [Agent instructions](shadow/src/cli/agents.md)
- `shadow --help`

## Development

Rust 1.89+ is required.

```bash
make test
make build
```

Contributions are welcome on the `dev` branch. Keep changes focused, add tests, and run `make test` before opening a pull request.

## License

Dual-licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option.

Copyright (c) 2026 Abhiruk Perera.
