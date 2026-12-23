<!-- shadow:start -->
## Working with shadow

Several agents may work on this project at once. Do your work in a workspace of your own, never in the project folder itself.

Every command but `checkout` and `touch` takes `--json`: stdout is then one JSON value, and a failure prints `{"error", "code"}` (see `docs/json.md`).

1. `shadow new <task-name> --task --json` creates one marked `working` and prints its `path`. Edit files there.
2. `shadow exec <task-name> --timeout 10m -- <command>` runs tests and builds in it, stopping the command after the timeout (`s`, `m` or `h`). Do not run `git` in a workspace: it has no repository.
3. `shadow diff <task-name>` shows your changes. In the workspace, `shadow commit -m "..."` saves a checkpoint and `shadow restore <id>` goes back to one.
4. `shadow merge <task-name> --json` merges your changes into the project and removes the workspace.
5. `shadow merge <task-name> --dry-run` shows what a merge would change, and changes nothing.
6. `shadow sync <task-name>` brings the project's changes made since the workspace was made into it. Conflicts are left as markers in the file and listed in `.shadow-sync-conflicts.json`: resolve them, then merge. `--clean-only` syncs only when nothing conflicts; `shadow sync --all` does that for every idle task and reports the rest without touching them. A merge leaves other tasks "behind" (status shows it); they catch up on `claim` and `promote` (promote is refused if the task conflicts with the project). `shadow revert <ws>` takes the latest merge of a workspace back with a new merge, also after later merges; it is refused, listing the files, when the project changed them since.
7. When the task is finished, run `shadow promote <task-name> -m "<one-line summary>"` (or `shadow fail`). Pass `--agent <your-name>` (or set `SHADOW_AGENT`) on every command. The task is then in review and frozen: `exec`, `commit`, `sync` and `restore` are refused until a reviewer runs `shadow approve <task-name> -m "..."` (as an agent other than the owner) or `shadow demote <task-name> -m "<findings>"`. `shadow wait <task-name>` returns on review, approved or failed (`--state review` also ends on approval). `shadow merge` refuses a task unless it is approved, unless `--force`. A task edited after its promote cannot be approved or merged: demote it and promote again. Agent names are letters, digits, `.`, `-`, `_` (up to 64), case ignored.

To take work from the queue, run `shadow claim --agent <name> --json` (it prints the `path` and `brief`; exit 3 means nothing is waiting). A reviewer runs `shadow claim --agent <name> --role reviewer --json` and tests in the copy at its `path`. `shadow release <task-name> -m "<note>"` gives a claimed task back (an owner only while it is working; a reviewer while it holds the review). A review copy is for testing only: it cannot be merged or promoted, so approve or demote its task.

If the merge exits with 1 and lists `conflicts`, nothing was merged. Edit each `staged_path` until its `<<<<<<<` and `>>>>>>>` marker lines are gone, then run the same merge again. `shadow conflicts <ws> --json` lists them. `shadow resolve <ws> <path> --take project` (or `--take <ws>`) replaces a staged file with that side's whole file. `shadow merge <ws> --abort` forgets the pending merge; running the same merge again is how you continue.

`shadow merge a b c` merges several workspaces in the order given, each on top of the last. `shadow merge --approved` merges every approved task, first come, first served. A task that conflicts is sent back to work with a note; a plain workspace that conflicts stops the queue: resolve it, then `shadow merge --continue` (or `--abort`). While a queue waits, other merges are refused; a task that is demoted or dropped meanwhile is skipped, not merged. `--check "<cmd>"` runs a shell command on the merged result in a temporary copy first (`--check-timeout`, default 10m): if it fails, nothing is merged and a task goes back to work with the note.

`shadow events --json` lists what changed (claims, promotions, approvals, merges, syncs). Each event has a `seq` that only grows: `--since <seq>` returns only newer ones, `--follow` keeps printing them, and `--agent <name>` keeps the events of your tasks and your own.

Leaders: `shadow new <task> --task --agent <leader>` makes that leader the task's lead. A task with a lead can be merged, dropped, reassigned, reverted, tagged or demoted (by someone other than its reviewer) only by that lead, and `sync --all` skips it for others; `--chief` (or `SHADOW_CHIEF=1`) does any of that. A caller with no `--agent` (a person at the terminal) acts as the chief. `shadow reassign <task> <agent> --lead <leader>` hands a task to another lead. `merge --approved --agent <leader>` takes that leader's tasks (and unled ones). `--tag` (repeatable, up to 10, letters digits `-` `_`) on `new`, `claim`, `status`, `wait` and `events` selects by tags; `shadow tag <task> --add x --remove y` changes them.

Only merge or drop your own workspace. `shadow undo` reverses the latest operation of anyone, so use it only right after your own. `shadow status --json` lists all workspaces.
<!-- shadow:end -->
