<h1 align="center">
  Shadow
</h1>

<p align="center">
  Development and contributing guide.
</p>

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
- Shadow is dual-licensed under the Apache License, Version 2.0 or the MIT license, at
  your option; by contributing you agree that your changes are released under the same
  terms.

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

## Testing

```bash
# Run unit tests
cargo test

# Run integration tests
cargo test --test integration
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Copyright (c) 2026 Abhiruk Perera.
