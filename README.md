<h1 align="center">
  Shadow
</h1>

<p align="center">
  One project. A workspace for everyone.
  <br />
  <a href="#about">About</a>
  ·
  <a href="#installation">Installation</a>
  ·
  <a href="#quick-start">Quick Start</a>
  ·
  <a href="#coding-agents-and-editors">For Agents &amp; Editors</a>
  ·
  <a href="#cli-reference">CLI Reference</a>
  ·
  <a href="#contributing">Contributing</a>
  ·
  <a href="#license">License</a>
</p>

## About

Each workspace is a full copy of the project in its own folder. Work in it, run its
tests, then merge the changes back. Two agents never edit the same file on disk, and
changes to the same lines are reported as conflicts instead of overwriting each other.

Workspaces keep work apart. **They are not a security sandbox**: a command run in one
has the same access to your computer as any other program.

### Key Features

- **Cheap workspaces**: on Linux with Btrfs, XFS or another filesystem that can share file contents, a workspace
  takes almost no space until you edit it. Elsewhere files are copied. Installed packages, caches and build output
  are never copied (see [Dependencies](#dependencies)).
- **Safe merges**: changes to different lines are merged automatically. A workspace merged into the project
  either goes through or leaves the project as it was.
- **Conflicts for people and agents**: a JSON list of conflicts, Git-style conflict markers for text conflicts
  that have a common base, and staged files where there is content to resolve.
- **Undo** for the latest `new`, `commit`, `restore`, `merge` or `drop`.
- **Made for several agents at once**: commands wait for each other, a workspace in use cannot be promoted or
  dropped, `--json` output, and instructions for agents with `shadow init --agents`.

## System Requirements

- **Operating System**:
  - **Linux**: any filesystem; Btrfs and XFS make workspaces nearly free.
  - **Windows**: 10 or 11, on any drive; workspaces are full copies there. See [Windows](#windows).
- **Rust Toolchain**: Rust 1.89+ (stable).

## Installation

### Build from Source (Cargo)

```bash
git clone https://github.com/abhirukprashan/shadow.git
cd shadow/shadow
cargo install --locked --path .
```

### Windows

```powershell
git clone https://github.com/abhirukprashan/shadow.git
cd shadow\shadow
cargo install --locked --path .
```

This needs a linker: either the Visual Studio Build Tools, or Rust's own GNU toolchain
(`rustup toolchain install stable-x86_64-pc-windows-gnu`, then `cargo +stable-x86_64-pc-windows-gnu install ...`).

### Build via Makefile

```bash
make build
make install
```

## Quick Start

### 1. Initialize Project

```bash
cd /path/to/project
shadow init
```

### 2. Create & Enter Workspaces

```bash
# Spawn a new CoW workspace
shadow new feature-auth

# Enter interactive subshell
shadow checkout feature-auth
# (Run commands, build code, type 'exit' to return to project root)
```

### 3. Isolated Execution & Checkpoints

```bash
# Run isolated commands directly from project root
shadow exec feature-auth -- cargo test

# Save a checkpoint (from inside the workspace)
cd "$(shadow path feature-auth)"
shadow commit -m "Implemented feature X"
```

### 4. Merge Workflows

```bash
# Promote workspace back to root main
shadow merge feature-auth

# Combine two workspaces into a new one
shadow merge ws1 ws2 --out combined
```

## Coding Agents and Editors

Any agent, editor or script that can run commands can use Shadow.

```bash
shadow init --agents
```

This adds a short section on working with Shadow to the project's `AGENTS.md`, which Codex, Cursor and many
other agents read. For Claude Code, add a line `@AGENTS.md` to `CLAUDE.md`. Run it again after an update:
only that section is replaced.

- **Several agents at once**: give each its own workspace and start it there, e.g.
  `shadow exec fix-login -- <agent command>`. Merge when it has finished.
- **Editors**: open the folder that `shadow path <name>` prints.
- **Scripts**: `new`, `status`, `diff`, `log` and `merge` take `--json`. The exit status is 0 on success,
  non-zero on errors and conflicts, and that of the command for `exec`. Messages go to stderr.
- **Git**: commit from the project folder, after merging. A workspace has no repository, so that Git commands
  run there cannot change the project's.

## CLI Reference

| Command | Description |
| :--- | :--- |
| `shadow init` | Initialize `.shadow/` metadata store. With `--agents`, also explain Shadow in `AGENTS.md`. |
| `shadow new <name>` | Create a new workspace (optional `--parent <ws>`). Warns when the project tree is large (> 1 GiB or > 50k files), since every workspace clones all of it. |
| `shadow checkout <name>` | Spawn an interactive terminal subshell inside the workspace directory. In non-interactive contexts (scripts/agents) prints the workspace path instead. |
| `shadow path <name>` | Print the workspace directory path; also refreshes its heartbeat (keep-alive). Ideal for `cd "$(shadow path <name>)"`. |
| `shadow touch <name>` | Refresh a workspace's heartbeat without entering it. |
| `shadow exec <name> -- <cmd>` | Execute a non-interactive command inside the workspace. |
| `shadow status` | Display workspaces, ages, lineages, and modified file deltas (statuses: `active`, `idle` when not used for 90 seconds, `merged`). Human output shows only the latest five merged workspaces; `--json` lists all of them. |
| `shadow diff <name>` | Show what the workspace changed since it was created. |
| `shadow commit -m "<msg>"` | Save the files of the workspace you are in as a checkpoint. |
| `shadow log` | List checkpoints. |
| `shadow restore <id>` | Put a workspace's files back to a checkpoint (id from `shadow log`). The current files are saved as a checkpoint first. |
| `shadow merge <source>` | Merges the workspace into the project. The workspace directory is removed and its record stays listed as `merged`. Exits with status 1 if there are conflicts. Refused while an `exec` or `checkout` runs in it. |
| `shadow merge <s> <t> --out <o>` | Combines two workspaces into a new workspace based on the current project root. Each side contributes what it changed since it was created. |
| `shadow undo` | Roll back the latest `new`, `commit`, `restore`, `merge` or `drop` in the project, whoever ran it. Refuses to undo a merge if the merged files have been changed since, or a `new` if there is work in the workspace. |
| `shadow drop <name>` | Remove a workspace. Its files are kept for `shadow undo`, and their disk space is freed, only once the next operation is run. |

## Disk Footprint

On Linux, with a reflink-capable filesystem (Btrfs, XFS), creating a workspace — including
its pristine merge-base snapshot — costs only a few kilobytes of metadata:

| | Real disk cost |
| :--- | :--- |
| Working tree | ~0 (extents shared with the project) |
| Baseline (merge-base) copy | ~0 (also reflinked) |
| Files you edit in the workspace | Only the modified extents (CoW) |

Two notes:

- `du` double-counts shared extents and will show the full logical size.
  For the *actual* cost on Btrfs, use `btrfs filesystem du -s <workspace>/*`.
- On filesystems without reflink support (ext4, tmpfs, overlayfs), shadow
  falls back to full copies — each workspace then costs roughly twice the
  tracked tree (working copy + baseline). `shadow new` warns for very large
  trees.

```bash
shadow new demo
btrfs filesystem du -s .shadow-workspaces/demo_*/   # Exclusive ≈ 0
shadow drop demo
```

## Project Architecture

```text
shadow/
├── src/
│   ├── co_w/         # Low-level reflink/copy operations and filesystem detection
│   ├── engine/       # Workspace lifecycle, discovery, heartbeats, snapshotting
│   ├── storage/      # Embedded redb metadata store with atomic transaction retry logic
│   ├── merger/       # Diff3 merging, conflict handling, atomic root staging swaps
│   └── cli/          # Clap-powered CLI interface and interactive subshell runner
├── Makefile          # Standard build, test, and installation targets
└── Cargo.toml        # Workspace dependencies & package metadata
```

## Workspace Layout

```text
my-project/
├── .shadow/             # Database, staged merges, files kept for undo
└── .shadow-workspaces/  # The workspaces
```

Both ignore themselves in Git.

## What Is Tracked

File contents, the executable bit, and relative symlinks that stay inside the project without an interior
`..` component. Other symlinks are copied into workspaces but never merged back.

## Dependencies

These folders are never copied, tracked or merged: `node_modules/`, Python virtual
environments, `target/` next to a `Cargo.toml`, `pom.xml` or `build.sbt`, `.next`,
`.nuxt`, `.svelte-kit`, `.turbo`, `.parcel-cache`, `.gradle`, `.tox`, `__pycache__`,
and any folder with a `CACHEDIR.TAG` file.

- **Node**: install once in the project, before creating workspaces. Each workspace gets
  a `node_modules/` with a link to every installed package, so nothing is copied. In a
  monorepo, links to its own packages lead to the workspace's version of them.
  If a workspace needs different packages, install them there as usual: `npm` and `bun`
  replace the links and leave the project alone. Do not edit files inside an installed
  package from a workspace (e.g. with `patch-package`) without installing there first,
  because a linked package is the project's own copy.
- **Rust**: build once in the project. For a normal `cargo build` or `cargo test`, the first
  `shadow exec <name> -- cargo ...` in a workspace copies the dependencies compiled there, so only your own
  packages are compiled again.
- **Python**: activate the project's virtual environment, then work in the workspace.

## Windows

Every command works the same. What differs:

- **Copies**: NTFS cannot share file contents, so a workspace holds two copies of the tracked files.
  Installed Node packages are still linked, not copied.
- **Shell**: `shadow checkout` opens `$SHELL` if set (Git Bash sets it), otherwise PowerShell.
  In PowerShell, enter a workspace with `cd (shadow path <name>)`.
- **Commands**: `shadow exec` finds `.exe`, `.cmd` and `.bat` files. For a command built into the shell,
  use `shadow exec <name> -- cmd /c <command>`.
- **Files in use**: Windows does not move files that a program has open. A merge checks this first and
  changes nothing if it cannot finish. Close the program, or leave the workspace folder, and try again.
- **Letter case**: a file never overwrites one whose name differs only in upper and lower case.
- **Symlinks** in the project are not copied into workspaces.
- **OneDrive**: keep projects outside it. It may upload every workspace and lock files meanwhile.
- **WSL**: use a project from either Windows or WSL, not both.

## Settings

There is no settings file. Shadow detects the drive, shell and programs itself.

| Variable | Effect |
| :--- | :--- |
| `SHELL` | Shell that `shadow checkout` opens. |
| `SHADOW_EDITOR`, `EDITOR` | Editor named in the hint for opening a conflict. |
| `SHADOW_HEADLESS` | If set, a conflicted merge only names the conflict manifest. |

## Conflict Resolution Pipeline

When merge conflicts occur, Shadow:

1. **Aborts Merge**: Preserves both source and target environments to prevent corruption.
2. **Injects Markers**: For text conflicts with a common base, writes standard Git-compatible conflict markers
   (`<<<<<<<`, `=======`, `>>>>>>>`) into copies under `.shadow/staging/<workspace>/`
   (`<a>+<b>` for two) for native IDE plugin compatibility.
3. **Generates Manifest**: Writes `.shadow/conflicts/<workspace>.json` with machine-readable conflict details
   for headless AI agents.
4. **TTY Editor Targets**: Suggests editor commands when executed in an interactive terminal.

To resolve, edit the staged files until the `<<<<<<<` and `>>>>>>>` marker lines that shadow wrote are gone, then run the
same merge command again. Half-finished edits are kept between attempts. If either
side of a file changes after you resolved it, that file is reported as a conflict
again rather than overwriting the newer version.

For conflicts without markers (binary files, or a file deleted on one side), make the
workspace and the project root agree on that file, or save a changed file at the staged
path when one exists, then merge again.

Files that differ only in line endings (CRLF and LF) are not treated as content conflicts.

## Contributing

Contributions are welcome. Development happens on the `dev` branch; `main` holds released code.

### Workflow

1. Fork or clone the repository and start from `dev`:

   ```bash
   git clone https://github.com/abhirukprashan/shadow.git
   cd shadow
   git checkout dev
   git pull
   git checkout -b my-change
   ```

2. Make your changes in `shadow/`. Keep each commit focused and give it a clear title.
   Commits must be signed.

3. Run the tests from the repository root:

   ```bash
   make test
   # or
   cargo test --locked --manifest-path shadow/Cargo.toml
   ```

   The same suite runs on Linux and Windows in CI. You can also check the release build with
   `make build`.

4. Open a pull request against `dev`, not `main`. Pull requests need one approval, resolved
   conversations, a linear history and passing `test (ubuntu-latest)` and
   `test (windows-latest)` checks.

5. Once changes have been tested on `dev`, they are merged or rebased into `main` for release.

### Guidelines

- Keep changes focused, and add or update tests for behaviour changes.
- Follow the style of the surrounding code.
- Update `README.md` when behaviour or commands change.
- Shadow is licensed under GPL-3.0-only; by contributing you agree that your changes are
  released under the same license.

## Working on

- Preserve the project's line-ending style (CRLF vs LF) when only the workspace changed a file and in integration merges.
- Refuse integration (`merge <a> <b> --out <o>`) while either source workspace is in use by `exec` or `checkout`.
- Make integration merges atomic and recoverable after being killed, like promotion merges.
- Produce Git-style conflict markers for add/add text conflicts instead of treating them as binary.
- Remove checkpoints when their workspace is merged or dropped.
- Detect file-vs-directory path conflicts during integration cleanly instead of failing with a raw `File exists` error or leaving partial staging behind.
- Correct diff3 line ranges for insertion conflicts and make `code --goto` editor hints point to the actual staged marker line.
- Handle non-UTF-8 and backslash-containing Unix filenames without lossy conversion.
- Cargo dependency reuse: skip it when `--target` is used, support `--manifest-path=<path>`, and resolve the profile for bare `cargo bench`.
- Report copy-only mode correctly on overlayfs, NFS, and unknown filesystems.
- Return exit status 1 for all CLI parse errors.
- Make the latest-five merged-workspace limit consistent between human and `--json` status output.
- Handle the remaining edge cases: busy workspaces during `restore`, stray ancestor `.shadow` directories, conservative symlink target rejection, and cleanup of orphaned saved conflict resolutions.
- Add MCP support so agents can create, inspect, run commands in, diff and merge workspaces through a Model Context Protocol server instead of typing CLI commands.
- Add conflict tools to list conflicts, choose the project or workspace version for a file, and continue or abort a merge without editing markers by hand.
- Add a dry-run merge preview that reports the paths and conflicts a merge would produce before anything is changed.
- Add workspace sync so a long-running workspace can pull in the latest project changes and surface conflicts early.
- Allow new workspaces to start from a saved checkpoint, not only from another workspace.
- Track a description and owner on each workspace so people and agents can see who is working on what.
- Add workspace expiry and a cleanup command for idle, merged and dropped workspaces, old checkpoints and undo data, with age filters and a dry-run mode.
- Support a project `.shadowignore` file for excluding custom generated or large folders beyond the built-in dependency list.
- Add project hooks for workspace creation, before and after merges, and conflict resolution so setup, formatting and notifications can run automatically.
- Add command timeouts to `shadow exec` so a stuck build or agent command cannot hold a workspace forever.
- Add machine-readable output for every command with a documented JSON schema, so agents and scripts can rely on stable fields.
- Add shell completions and prompt integration that shows the current workspace and changed file count.
- Support macOS workspaces with APFS copy-on-write cloning, matching the cheap workspaces available on Linux.
- Allow workspace changes to be exported and imported as patches for review, CI and moving work between machines.

## Testing

```bash
# Run unit tests
cargo test

# Run integration tests
cargo test --test integration
```

## License

Licensed under the GNU General Public License v3.0 only (GPL-3.0-only). See `LICENSE` for details.

Copyright (c) 2026 Abhiruk Perera.
