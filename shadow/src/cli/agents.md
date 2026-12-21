<!-- shadow:start -->
## Working with shadow

Several agents may work on this project at once. Do your work in a workspace of your own, never in the project folder itself.

1. `shadow new <task-name> --task --json` creates one marked `working` and prints its `path`. Edit files there.
2. `shadow exec <task-name> --timeout 10m -- <command>` runs tests and builds in it, stopping the command after the timeout (`s`, `m` or `h`). Do not run `git` in a workspace: it has no repository.
3. `shadow diff <task-name>` shows your changes. In the workspace, `shadow commit -m "..."` saves a checkpoint and `shadow restore <id>` goes back to one.
4. `shadow merge <task-name> --json` merges your changes into the project and removes the workspace.
5. `shadow merge <task-name> --dry-run` shows what a merge would change, and changes nothing.
6. When the task is finished, run `shadow done -m "<one-line summary>"` (or `--failed`) inside the workspace. Other agents use `shadow wait <task-name>` to wait for it; `shadow merge` refuses a workspace still `working` unless `--force`.

If the merge exits with 1 and lists `conflicts`, nothing was merged. Edit each `staged_path` until its `<<<<<<<` and `>>>>>>>` marker lines are gone, then run the same merge again.

Only merge or drop your own workspace. `shadow undo` reverses the latest operation of anyone, so use it only right after your own. `shadow status --json` lists all workspaces.
<!-- shadow:end -->
