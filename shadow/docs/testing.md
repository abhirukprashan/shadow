# Testing Shadow by hand

Real-world checks for Linux and Windows. Each scenario lists the commands and
what you should see. Linux commands are bash; where PowerShell differs, it is
shown below. Run the scenarios in order: later ones reuse earlier setup.

## 0. Build and the automated tests

```bash
git clone https://github.com/abhirukprashan/shadow && cd shadow/shadow
git checkout dev
cargo build --release
cargo test --locked                                # every test must pass
cargo clippy --locked --all-targets -- -D warnings # no warnings
export PATH="$PWD/target/release:$PATH"            # PowerShell: $env:PATH = "$PWD\target\release;$env:PATH"
shadow --version
```

Every scenario starts in a new empty project:

```bash
mkdir -p /tmp/sh-test && cd /tmp/sh-test && rm -rf demo && mkdir demo && cd demo
printf 'line one\nline two\nline three\n' > notes.txt
printf 'fn main() {}\n' > main.rs
shadow init
```

PowerShell:

```powershell
$t = "$env:TEMP\sh-test\demo"; Remove-Item -Recurse -Force $t -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $t | Out-Null; Set-Location $t
"line one`nline two`nline three`n" | Set-Content -NoNewline notes.txt
"fn main() {}`n" | Set-Content -NoNewline main.rs
shadow init
```

## 1. One workspace, start to finish

```bash
shadow new fix
shadow exec fix -- sh -c 'echo "line four" >> notes.txt'   # PowerShell: shadow exec fix -- cmd /c "echo line four>>notes.txt"
shadow status            # fix: 1 file changed
shadow diff fix          # + line four
cat notes.txt            # the project is unchanged: three lines
shadow merge fix --dry-run   # shows what would change; changes nothing
shadow merge fix
cat notes.txt            # now four lines
shadow undo              # the merge is rolled back
cat notes.txt            # three lines again
```

Check: the project only changes at `merge`, and `undo` puts it back exactly.

## 2. Checkpoints and restore

```bash
shadow new cp
cd "$(shadow path cp)"         # PowerShell: Set-Location (shadow path cp)
echo "draft 1" > draft.txt && shadow commit -m "first draft"
echo "draft 2" > draft.txt && shadow commit -m "second draft"
shadow log                     # two checkpoints with ids
shadow restore <id of first draft>
cat draft.txt                  # draft 1
cd - && shadow drop cp
```

## 3. Two workspaces, a conflict, and resolving it

```bash
shadow new a && shadow new b
shadow exec a -- sh -c 'sed -i "s/line two/line two from A/" notes.txt'
shadow exec b -- sh -c 'sed -i "s/line two/line two from B/" notes.txt'
shadow merge a                 # clean
shadow merge b                 # exit 1: conflict on notes.txt
shadow conflicts               # lists notes.txt for b
shadow resolve b notes.txt --take b      # or --take project
shadow merge b                 # now clean; notes.txt has B's line
```

On Windows, edit with a small script instead of sed, for example:
`shadow exec a -- powershell -c "(gc notes.txt) -replace 'line two','line two from A' | sc notes.txt"`.

Also try: instead of resolving, `shadow merge b --abort` drops the pending
merge and leaves the project as it was.

## 4. Sync: bring project changes into a workspace

```bash
shadow new long
echo "new in project" > added.txt          # someone changes the project
shadow sync long                           # long now has added.txt
ls "$(shadow path long)"
shadow undo                                # the sync is undone
```

Conflict case: edit `notes.txt` both in the project and in `long`, then
`shadow sync long`: sync reports the conflict and writes markers into the
workspace copy. Fix the file in the workspace, then sync or merge again.
A workspace made with `--parent` cannot be synced (that is refused on purpose).

## 5. Agents: tasks, review and the queue

Three terminals play leader, worker and reviewer, in the same project.

Leader:
```bash
shadow new login --task --brief "Add a login check to main.rs" --reviews 1
shadow status
shadow wait login --state approved --timeout 10m   # blocks until approved
```

Worker (terminal 2):
```bash
shadow claim --agent w1 --json      # {"name":"login","role":"worker","path":...}
shadow exec login --agent w1 -- sh -c 'echo "// login check" >> main.rs'
shadow promote login --agent w1 -m "added the check"
shadow exec login --agent w1 -- true   # refused: a task in review is frozen
```

Reviewer (terminal 3):
```bash
shadow claim --agent r1 --role reviewer --json   # path is a private copy: login.review-r1
shadow diff login
shadow demote login --agent r1 -m "needs a test"  # back to working; the copy is removed
```

Worker again: `shadow task login` shows the findings; fix, then promote again.
Reviewer: claim again, then `shadow approve login --agent r1 -m "looks good"`.
The leader's `wait` returns; then `shadow merge login`.

Check these refusals (each must fail with a clear message):
- `shadow approve login --agent w1 -m x` (an owner cannot approve its own work)
- `shadow merge login` before approval (use `--force` to override)
- `shadow merge login.review-r1` (a review copy is never merged)
- `shadow claim --agent w2` when nothing is waiting: exit status 3

## 6. JSON for scripts

Every command takes `--json` and prints one JSON value. On failure it prints
`{"error": "...", "code": N}`. Exit codes: 0 ok, 1 error or conflict,
3 nothing to claim, 124 timeout. The shapes are in `docs/json.md`.

```bash
shadow status --json
shadow exec fix --json -- echo hi     # {"exit_code":0,"stdout":"hi\n",...}
shadow merge nope --json; echo $?     # {"error":...,"code":1} and 1
```

## 7. The MCP server

`shadow mcp` speaks MCP over stdin/stdout, one JSON message per line.
You can drive it by hand (tool calls run in the background, so keep stdin open
for a moment, or the server exits before it answers):

```bash
(printf '%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}' \
 '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
 '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
 '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"new","arguments":{"name":"t1","brief":"try it"}}}' \
 ; sleep 3) | shadow mcp --lead --agent boss
```

PowerShell: put the same lines in an array and pipe it:
`@('{...}', '{...}') | shadow mcp --lead --agent boss`.

Check:
- `tools/list` for `--lead` has new, status, wait, merge… but not claim or promote.
- `shadow mcp --worker --agent w1` lists claim, exec, promote… but not merge.
- `shadow mcp --reviewer --agent r1` lists claim, read, approve, demote.
- A worker calling `merge` gets an error; a line of bad JSON gets error -32700.

With Claude Code, add the servers like this (one per agent):

```bash
claude mcp add shadow-lead -- shadow mcp --lead --agent boss
claude mcp add shadow-w1   -- shadow mcp --worker --agent w1
claude mcp add shadow-r1   -- shadow mcp --reviewer --agent r1
```

Then give the leader a task ("make two tasks and merge them when approved"),
and tell the worker and reviewer agents to claim work through their tools.

## 8. Reverts, events, leads and tags

```bash
shadow new r1 && shadow exec r1 -- sh -c 'echo more >> notes.txt'
shadow merge r1
shadow revert r1               # takes the merge back with a new merge
shadow log --ops               # operation ids; `shadow revert --op <id>` takes back any
shadow events --json           # each event has a seq that only grows; --since <seq>, --follow
shadow new t1 --task --agent boss --tag docs   # boss leads t1
shadow --agent other merge t1  # exit 1: only boss or the chief may
shadow tag t1 --add urgent --remove docs
shadow status --tag urgent
```

Check: a revert keeps later changes to the same files (three-way); event
numbers only grow; a led task refuses merge, drop and reassign by others.

## 9. Safety checks worth repeating on each OS

- Ctrl-C during `shadow exec ... -- sleep 30` stops the command.
- `shadow exec x --timeout 2s -- sleep 30` stops after 2 s with exit 124.
- A symlink in the project pointing outside it is never followed by a merge.
- Replace `.shadow/undo` or `.shadow-workspaces` with a link: every command refuses and names it.
- Kill a merge half-way (close the terminal), then run any shadow command:
  it recovers, and the project is either fully merged or untouched.
- Two `shadow claim` at the same moment never get the same task.

## 10. The load test

An on-demand test runs 10 agents, 2 reviewers, a lead and a person editing
files at once for about 60 seconds, then checks that nothing was lost:

```bash
cargo test --locked --test load -- --ignored --nocapture   # about 70 s
```

It prints claims per second, merges per minute and the slowest command.

If anything differs from what is written here, note the OS, the command and
its output, and open an issue.
