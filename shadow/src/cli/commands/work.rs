// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Working in a workspace: entering it, running commands, checkpoints.

use super::*;

pub(super) fn cmd_checkout(engine: Engine, args: &CheckoutArgs) -> Result<()> {
    let ws = engine.find(&args.name)?;
    check_unfrozen(&ws)?;
    let ws_path = Path::new(&ws.path);

    // A script or agent cannot use a subshell: print the path instead.
    if !std::io::stdin().is_terminal() {
        engine.touch_workspace(&ws)?;
        println!("{}", ws.path);
        eprintln!(
            "{} non-interactive checkout: workspace path printed; \
             heartbeats refresh while you work via `shadow touch '{}'`",
            "!".yellow(),
            args.name
        );
        return Ok(());
    }

    // Let other commands have the database while the shell runs.
    let _busy = engine.hold(&ws)?;
    drop(engine);

    let shell = shell_path();
    println!(
        "{} entering workspace '{}' ({}) — type 'exit' to return to the project root",
        "➜".cyan(),
        args.name,
        ws_path.display()
    );
    let _guard = Heartbeat::new(ws_path).start_refresher();
    ignore_ctrl_c();
    let status = checkout_command(&shell, ws_path)
        .status()
        .with_context(|| format!("failed to spawn shell '{shell}'"))?;
    if !status.success() {
        eprintln!("{} shell exited with status {status}", "!".yellow());
    }
    Ok(())
}

pub(super) fn cmd_path(engine: &Engine, args: &PathArgs) -> Result<Reply> {
    let ws = engine.find(&args.name)?;
    // Counts as use, so an agent that asks for the path keeps the workspace active.
    engine.touch_workspace(&ws)?;
    Ok(Reply::new(
        json!({"name": ws.name, "path": ws.path}),
        ws.path.clone(),
    ))
}

pub(super) fn cmd_exec(engine: Engine, args: &ExecArgs) -> Result<()> {
    let cmd = &args.cmd;
    if cmd.is_empty() {
        anyhow::bail!("no command specified; usage: shadow exec <name> -- <cmd...>");
    }
    let ws = engine
        .find(&args.name)
        .and_then(|ws| engine.for_caller(ws))?;
    check_unfrozen(&ws)?;
    if !args.json {
        eprintln!("running in {} ({})", ws.name, ws.path);
    }
    let ws_path = Path::new(&ws.path);
    let root = engine.root().to_path_buf();
    // Let other commands have the database while this one runs.
    let _busy = engine.hold(&ws)?;
    drop(engine);

    // Build output stays in the workspace. The npm download cache is safe to share.
    let artifacts = ws_path.join(".shadow-artifacts");
    std::fs::create_dir_all(&artifacts)?;

    let target = artifacts.join("target");
    if Path::new(&cmd[0]).file_stem() == Some("cargo".as_ref()) {
        match reuse_dependencies(&root, ws_path, &target, &cmd[1..]) {
            Ok(true) => eprintln!("reusing the dependencies compiled in the project"),
            Ok(false) => {}
            Err(e) => eprintln!(
                "{} could not reuse the project's compiled dependencies: {e:#}",
                "!".yellow()
            ),
        }
    }

    let program = if cfg!(windows) {
        find_program(&cmd[0], ws_path)
    } else {
        None
    };
    let mut command = std::process::Command::new(program.unwrap_or_else(|| (&cmd[0]).into()));
    command.args(&cmd[1..]);
    command.current_dir(ws_path);
    command.env("CARGO_TARGET_DIR", target);
    command.env("NODE_PATH", ws_path.join("node_modules"));
    command.env("SHADOW_WORKSPACE", &ws.name);
    command.env("SHADOW_WORKSPACE_PATH", ws_path);

    let _guard = Heartbeat::new(ws_path).start_refresher();

    ignore_ctrl_c();
    let (status, stdout, stderr) = run_command(
        &mut command,
        args.timeout,
        &cmd[0],
        args.json.then_some(20_000),
        args.exit_with,
    )
    .with_context(|| format!("failed to spawn '{}'", cmd[0]))?;
    // A timeout is 124, as with timeout(1); a stopped process has no status.
    let code = status.map_or(124, |s| s.code().unwrap_or(1));
    if args.json {
        println!(
            "{}",
            json!({"exit_code": code, "stdout": stdout.text, "stderr": stderr.text, "timed_out": status.is_none(), "truncated": stdout.truncated || stderr.truncated})
        );
    }
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

pub(super) fn cmd_diff(engine: Engine, args: &DiffArgs) -> Result<()> {
    let ws = engine.find(&args.name)?;
    // Only files are read from here on, so release the database for other commands.
    let _reading = engine.reading_lock()?;
    drop(engine);
    let ws_path = Path::new(&ws.path);

    let mut changes = workspace_changes(ws_path)?;
    changes.retain(|c| args.path.as_ref().is_none_or(|p| c.path.starts_with(p)));
    if args.json {
        let rows: Vec<_> = changes
            .iter()
            .map(|c| json!({"path": c.path, "change": format!("{:?}", c.kind).to_lowercase()}))
            .collect();
        return Reply::list(&rows, Vec::new())?.print(true);
    }
    if changes.is_empty() {
        println!("No changes in '{}' relative to base.", args.name);
        return Ok(());
    }

    let base_dir = ws_path.join(BASELINE_DIR);
    for change in &changes {
        let (label, marker) = match change.kind {
            ChangeKind::Added => ("added", "+".green()),
            ChangeKind::Modified => ("modified", "~".yellow()),
            ChangeKind::Deleted => ("deleted", "-".red()),
        };
        println!("{} {} ({label})", marker, change.path.bold());

        if change.kind != ChangeKind::Modified {
            continue;
        }
        let read = |dir: &Path| {
            Blob::read(dir, &change.path)?
                .with_context(|| format!("'{}' is missing in {}", change.path, dir.display()))
        };
        let (old, new) = (read(&base_dir)?, read(ws_path)?);
        if old.kind != new.kind {
            println!("  {:?} -> {:?}", old.kind, new.kind);
        }
        match (as_text(&old.bytes), as_text(&new.bytes)) {
            (Some(old), Some(new)) => print_line_diff(old, new),
            _ if old.bytes != new.bytes => println!("  binary content differs"),
            _ => {}
        }
    }
    Ok(())
}

/// Print the changed lines in colour, with 3 lines around them.
fn print_line_diff(old: &str, new: &str) {
    const CONTEXT: usize = 3;
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let ops = compare(&old, &new);
    for (i, op) in ops.iter().enumerate() {
        let (left, right) = (&old[op.old_range()], &new[op.new_range()]);
        if op.tag() != DiffTag::Equal {
            left.iter()
                .for_each(|l| println!("{}", format!("- {l}").red()));
            right
                .iter()
                .for_each(|r| println!("{}", format!("+ {r}").green()));
            continue;
        }
        // Context after the change before and before the change after.
        let head = if i == 0 { 0 } else { CONTEXT.min(left.len()) };
        let last = i + 1 == ops.len();
        let tail = if last {
            0
        } else {
            CONTEXT.min(left.len() - head)
        };
        left[..head].iter().for_each(|l| println!("  {l}"));
        if !last && i > 0 && head + tail < left.len() {
            println!("  {}", "...".dimmed());
        }
        left[left.len() - tail..]
            .iter()
            .for_each(|l| println!("  {l}"));
    }
}

pub(super) fn cmd_commit(engine: &Engine, ws: &Workspace, args: &CommitArgs) -> Result<Reply> {
    let commit = engine.commit_as(ws, &args.message)?;
    Ok(Reply::done(
        json!({"id": commit.id, "message": args.message}),
        format!(
            "checkpoint {} {}",
            &commit.id.to_string()[..8],
            args.message
        ),
    ))
}

pub(super) fn cmd_log(engine: &Engine, args: &LogArgs) -> Result<Reply> {
    if args.ops {
        return cmd_ops(engine);
    }
    let workspaces = engine.list()?;
    let (mut rows, mut lines) = (Vec::new(), Vec::new());
    for c in engine.commits()? {
        let ws = workspaces.iter().find(|w| w.id == c.workspace_id);
        let name = ws.map(|w| w.name.as_str());
        rows.push(
            json!({"id": c.id, "workspace": name, "message": c.message, "timestamp": c.timestamp}),
        );
        lines.push(format!(
            "{} {} {}: {}",
            c.timestamp.format("%Y-%m-%d %H:%M:%S"),
            c.id.to_string()[..8].yellow(),
            name.unwrap_or("(removed)"),
            c.message
        ));
    }
    if lines.is_empty() {
        lines.push("No checkpoints yet. Use `shadow commit -m \"...\"`.".into());
    }
    Reply::list(&rows, lines)
}

/// The operations, newest first: id, time, kind and what they did (`log --ops`).
fn cmd_ops(engine: &Engine) -> Result<Reply> {
    let (mut rows, mut lines) = (Vec::new(), Vec::new());
    for op in engine.db().operations()?.into_iter().rev() {
        rows.push(json!({"id": op.id, "operation": op.operation, "timestamp": op.timestamp, "details": op.details}));
        lines.push(format!(
            "{} {} {:<18} {}",
            op.id,
            op.timestamp.format("%Y-%m-%d %H:%M:%SZ"),
            op.operation,
            op.details.unwrap_or_default()
        ));
    }
    Reply::list(&rows, lines)
}

pub(super) fn cmd_restore(engine: &Engine, args: &RestoreArgs) -> Result<Reply> {
    let commit = engine.restore(&args.checkpoint)?;
    Ok(Reply::done(
        json!({"id": commit.id, "message": commit.message}),
        format!(
            "restored checkpoint {} {}",
            &commit.id.to_string()[..8],
            commit.message
        ),
    ))
}

pub(super) fn cmd_drop(engine: &Engine, args: &DropArgs) -> Result<Reply> {
    let name = &args.name;
    engine.check_lead(&engine.find(name)?)?;
    engine.drop(name)?;
    Ok(Reply::done(
        json!({"name": name}),
        format!("dropped '{name}'"),
    ))
}

pub(super) fn cmd_undo(engine: &Engine) -> Result<Reply> {
    let op = engine.undo()?;
    Ok(Reply::new(
        json!({"operation": op.operation, "details": op.details}),
        format!(
            "{} undid: {}",
            "↶".yellow(),
            op.details.unwrap_or(op.operation)
        ),
    ))
}
