// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! Finding and starting programs in a workspace.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The shell used for `shadow checkout`, honouring `$SHELL`, which Git Bash
/// sets on Windows too.
pub fn shell_path() -> String {
    env::var("SHELL").unwrap_or_else(|_| {
        let default = if !cfg!(windows) {
            "/bin/sh"
        } else if find_program("pwsh", Path::new("")).is_some() {
            "pwsh"
        } else {
            "powershell"
        };
        default.to_string()
    })
}

/// Find the file that `name` runs on Windows, looking in `dir` when it is a
/// relative path. Windows itself only finds `.exe` files, but npm, bun and most
/// other Node tools are `.cmd` files.
pub fn find_program(name: &str, dir: &Path) -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = if name.contains(['/', '\\']) {
        vec![dir.to_path_buf()]
    } else {
        env::split_paths(&path).collect()
    };
    let known = [".com", ".exe", ".bat", ".cmd"];
    let has_extension = known.iter().any(|ext| name.to_lowercase().ends_with(ext));
    let extensions: &[&str] = if has_extension { &[""] } else { &known };
    dirs.iter()
        .flat_map(|dir| {
            extensions
                .iter()
                .map(move |ext| dir.join(format!("{name}{ext}")))
        })
        .find(|file| file.is_file())
}

/// Leave Ctrl+C to the program running in the workspace.
///
/// Windows sends it to every program in the window, so shadow would quit and
/// leave its parent shell fighting with the workspace's over the keyboard.
pub fn ignore_ctrl_c() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
        };
        unsafe extern "system" fn handler(event: u32) -> i32 {
            matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) as i32
        }
        // SAFETY: the handler is a plain function that touches no shared state.
        // Unlike ignoring the signal, it is not inherited by child processes.
        unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
    }
}

/// Whether process `pid` still runs; a child stops with the process that started it.
pub fn alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: the handle is only read here, then closed.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0;
            let running = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
            CloseHandle(h);
            running
        }
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Stops process `pid`, and what it started: on Windows always, on unix with `group`.
pub fn kill_tree(pid: u32, group: bool) {
    let mut k = Command::new(if cfg!(windows) { "taskkill" } else { "kill" });
    if cfg!(windows) {
        k.args(["/T", "/F", "/PID", &pid.to_string()]);
    } else if group {
        k.args(["-KILL", "--", &format!("-{pid}")]);
    } else {
        k.args(["-KILL", &pid.to_string()]);
    }
    let _ = k
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub fn checkout_command(shell: &str, dir: &Path) -> Command {
    let mut command = Command::new(shell);
    command.current_dir(dir);
    command.env("SHADOW_WORKSPACE_PATH", dir);
    command
}
