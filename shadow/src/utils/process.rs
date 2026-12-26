// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Finding, running and stopping other programs.

#![allow(unsafe_code, reason = "calls the system")]

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs};

use uuid::Uuid;

/// The shell for `shadow checkout`: `$SHELL`, which Git Bash sets on Windows too.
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

/// The file that `name` runs on Windows, below `dir` if it is a path. Windows itself
/// finds only `.exe`, but most Node tools are `.cmd` files.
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
        use nix::{sys::signal::kill, unistd::Pid};
        // Pid 0 and negative ones mean whole groups, so they are never alive here.
        i32::try_from(pid).is_ok_and(|pid| pid > 0 && kill(Pid::from_raw(pid), None).is_ok())
    }
}

/// Stops process `pid`, and what it started: on Windows always, on unix with `group`.
pub fn kill_tree(pid: u32, group: bool) {
    #[cfg(windows)]
    {
        let _ = group;
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, kill, killpg},
            unistd::Pid,
        };
        // Pid 0 is our own group, and -1 every process of the user.
        if let Ok(pid @ 1..) = i32::try_from(pid) {
            let pid = Pid::from_raw(pid);
            let _ = if group {
                killpg(pid, Signal::SIGKILL)
            } else {
                kill(pid, Signal::SIGKILL)
            };
        }
    }
}

pub fn checkout_command(shell: &str, dir: &Path) -> Command {
    let mut command = Command::new(shell);
    command.current_dir(dir);
    command.env("SHADOW_WORKSPACE_PATH", dir);
    command
}

/// The last characters a child wrote, and whether earlier ones were cut.
#[derive(Default)]
pub(crate) struct Captured {
    pub text: String,
    pub truncated: bool,
}

/// A private file for the output of a child, deleted when dropped. Not a pipe: a background
/// process that the child leaves behind would keep us waiting.
struct Spool(PathBuf);

impl Spool {
    fn new() -> io::Result<(fs::File, Self)> {
        let path = env::temp_dir().join(format!("shadow-out-{}", Uuid::new_v4().simple()));
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        Ok((options.open(&path)?, Self(path)))
    }

    /// The last `keep` characters, and whether earlier ones were cut.
    fn tail(&self, keep: usize) -> Captured {
        let (bytes, cut) = self.last_bytes(4 * keep as u64 + 4); // a character is at most four
        // A cut can go through a character: skip the rest of it.
        let rest = |b: &&u8| cut && **b & 0xC0 == 0x80;
        let skip = bytes.iter().take_while(rest).count();
        let text = String::from_utf8_lossy(&bytes[skip..]);
        let extra = text.chars().count().saturating_sub(keep);
        Captured {
            text: text.chars().skip(extra).collect(),
            truncated: cut || extra > 0,
        }
    }

    /// Up to `max` bytes from the end, and whether there are more before them.
    fn last_bytes(&self, max: u64) -> (Vec<u8>, bool) {
        use std::io::{Read, Seek, SeekFrom};
        let mut bytes = Vec::new();
        let Ok(mut file) = fs::File::open(&self.0) else {
            return (bytes, false);
        };
        let len = file.metadata().map_or(0, |m| m.len());
        let start = len.saturating_sub(max);
        let _ = file.seek(SeekFrom::Start(start));
        let _ = file.take(len - start).read_to_end(&mut bytes);
        (bytes, start > 0)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Keep our own handles from the child: Windows hands down every inheritable one, and
/// whoever reads our stdout would wait for the background processes too.
fn keep_own_handles() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle has no preconditions; a null or invalid handle
            // only makes SetHandleInformation fail, which is fine here.
            unsafe {
                SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Wait for `child` to end; none if `limit` passed or process `watch` ended first.
fn wait_for(
    child: &mut Child,
    limit: Option<Duration>,
    watch: Option<u32>,
) -> io::Result<Option<ExitStatus>> {
    if limit.is_none() && watch.is_none() {
        return child.wait().map(Some);
    }
    let start = Instant::now();
    for tick in 1u32.. {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        // Checked once a second: on unix each check starts a process.
        let gone = watch.is_some_and(|pid| tick.is_multiple_of(10) && !alive(pid));
        if gone || limit.is_some_and(|limit| start.elapsed() >= limit) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(None)
}

/// When to stop a command, and what to keep of its output.
#[derive(Default)]
pub(crate) struct Limits {
    pub time: Option<Duration>,
    /// Return the last characters it wrote, instead of showing them.
    pub keep: Option<usize>,
    /// Stop it when this process ends.
    pub watch: Option<u32>,
}

/// A command that ended, or was stopped.
pub(crate) struct Finished {
    /// None if it was stopped.
    status: Option<ExitStatus>,
    pub out: Captured,
    pub err: Captured,
}

impl Finished {
    pub fn stopped(&self) -> bool {
        self.status.is_none()
    }

    /// Its exit code; 124 if it was stopped, as with timeout(1).
    pub fn code(&self) -> i32 {
        self.status.map_or(124, |s| s.code().unwrap_or(1))
    }
}

/// Run `command`, called `program` in messages. At a limit it is killed with its children.
pub(crate) fn run_command(
    command: &mut Command,
    program: &str,
    limits: &Limits,
) -> io::Result<Finished> {
    // Its own group lets the kill reach its children, but takes it out of reach of
    // Ctrl-C, so only when nobody is at the terminal.
    // shortcut: at a terminal only the command itself is stopped, not what it started.
    let limited = limits.time.is_some() || limits.watch.is_some();
    let group = cfg!(unix) && limited && !io::stdin().is_terminal();
    #[cfg(unix)]
    if group {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut spools = None;
    if let Some(keep) = limits.keep {
        let ((out, out_spool), (err, err_spool)) = (Spool::new()?, Spool::new()?);
        command.stdin(Stdio::null()).stdout(out).stderr(err);
        keep_own_handles();
        spools = Some((out_spool, err_spool, keep));
    }
    let mut child = command.spawn()?;
    let status = wait_for(&mut child, limits.time, limits.watch)?;
    if status.is_none() {
        kill_tree(child.id(), group);
        child.wait()?;
        if let Some(limit) = limits.time {
            eprintln!(
                "'{program}' did not finish within {}s and was stopped",
                limit.as_secs()
            );
        }
    }
    let (out, err) = spools
        .map(|(out, err, keep)| (out.tail(keep), err.tail(keep)))
        .unwrap_or_default();
    Ok(Finished { status, out, err })
}

#[cfg(test)]
mod tests;
