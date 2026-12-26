// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! `init`: setting shadow up in a project.

use super::*;

/// The section about shadow in a project's AGENTS.md.
const AGENTS: &str = include_str!("../agents.md");

fn write_agents_md(root: &Path, json: bool) -> Result<()> {
    let path = root.join("AGENTS.md");
    anyhow::ensure!(
        path.symlink_metadata().map_or(true, |md| md.is_file()),
        "'{}' is not a regular file; replace it with one and run `shadow init --agents` again",
        path.display()
    );
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    // Replace an earlier section, or add one at the end.
    let (start, end) = ("<!-- shadow:start -->", "<!-- shadow:end -->");
    let old = text
        .find(start)
        .and_then(|from| Some(from..from + text[from..].find(end)? + end.len()));
    match old {
        Some(range) => text.replace_range(range, AGENTS.trim_end()),
        None => {
            if !text.is_empty() {
                text = format!("{}\n\n", text.trim_end());
            }
            text.push_str(AGENTS);
        }
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    if !json {
        println!("{} explained shadow in {}", "✓".green(), path.display());
    }
    Ok(())
}

pub(super) fn cmd_init(engine: &Engine, args: &InitArgs) -> Result<Reply> {
    if args.agents {
        write_agents_md(engine.root(), args.json)?;
    }
    let fs_name = engine.fs_name();
    let reflinks = !crate::co_w::fs_utils::is_problematic_fs(fs_name);
    let (root, metadata) = (engine.root().display(), engine.db_path().display());
    let mut text = format!(
        "initialized shadow metadata\n  root:       {root}\n  metadata:   {metadata}\n  filesystem: {fs_name}\n"
    );
    text += &match reflinks {
        true => format!("  {} native reflink CoW available", "✓".green()),
        false => format!(
            "  {} filesystem '{fs_name}' does not support native CoW reflinks; \
             workspaces will be full copies",
            "!".yellow()
        ),
    };
    if let Some(one_drive) = env::var_os("OneDrive")
        && let Ok(one_drive) = canonicalize(Path::new(&one_drive))
        && canonicalize(engine.root())?.starts_with(one_drive)
    {
        text += &format!(
            "\n  {} this project is inside OneDrive, which may upload every workspace and \
             lock files while doing so; a folder outside OneDrive works better",
            "!".yellow()
        );
    }
    Ok(Reply::done(
        json!({"root": root.to_string(), "metadata": metadata.to_string(), "filesystem": fs_name, "reflinks": reflinks}),
        text,
    ))
}
