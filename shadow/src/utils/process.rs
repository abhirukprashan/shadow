// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Finding, running and stopping other programs.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs};

use uuid::Uuid;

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
        use nix::{sys::signal::kill, unistd::Pid};
        // Pid 0 would mean our own group, so it is never alive here.
        pid != 0 && kill(Pid::from_raw(pid as i32), None).is_ok()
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
        // Pid 0 would signal our own group.
        if pid != 0 {
            let pid = Pid::from_raw(pid as i32);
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

/// A private temporary file that a child writes its output to. A file, not a
/// pipe: a background process the command started cannot keep us waiting.
fn spool() -> io::Result<(fs::File, PathBuf)> {
    let path = env::temp_dir().join(format!("shadow-out-{}", Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    Ok((options.open(&path)?, path))
}

/// Windows hands every inheritable handle to a child, our own stdout pipe too: a
/// background process the command starts would keep whoever reads us waiting.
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

/// The last `keep` characters of a spooled output, and whether earlier ones were cut.
fn tail_of(path: &Path, keep: usize) -> Captured {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    let mut start = 0;
    if let Ok(mut file) = fs::File::open(path) {
        let len = file.metadata().map_or(0, |m| m.len());
        start = len.saturating_sub(4 * keep as u64 + 4); // a character is at most four bytes
        let _ = file.seek(SeekFrom::Start(start));
        let _ = file.take(len - start).read_to_end(&mut bytes);
    }
    let _ = fs::remove_file(path);
    let skip = if start > 0 {
        bytes.iter().take_while(|b| *b & 0xC0 == 0x80).count()
    } else {
        0
    };
    let text = String::from_utf8_lossy(&bytes[skip..]);
    let count = text.chars().count();
    Captured {
        text: text.chars().skip(count.saturating_sub(keep)).collect(),
        truncated: start > 0 || count > keep,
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

/// Run `command` and wait for it. Past `limit`, its whole process tree is stopped and the
/// status is `None`. With `keep`, the last characters of its stdout and stderr are returned
/// instead of shown.
pub(crate) fn run_command(
    command: &mut Command,
    limit: Option<Duration>,
    program: &str,
    keep: Option<usize>,
    watch: Option<u32>,
) -> io::Result<(Option<ExitStatus>, Captured, Captured)> {
    if limit.is_none() && keep.is_none() && watch.is_none() {
        return Ok((
            Some(command.status()?),
            Captured::default(),
            Captured::default(),
        ));
    }
    // Its own group lets the kill reach its children, but takes it out of reach of
    // Ctrl-C, so only when nobody is at the terminal.
    // shortcut: at a terminal only the command itself is stopped, not what it started.
    let group = cfg!(unix) && (limit.is_some() || watch.is_some()) && !io::stdin().is_terminal();
    #[cfg(unix)]
    if group {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let spools = match keep {
        Some(_) => {
            let ((out, out_path), (err, err_path)) = (spool()?, spool()?);
            command.stdin(Stdio::null()).stdout(out).stderr(err);
            keep_own_handles();
            Some((out_path, err_path))
        }
        None => None,
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            // The program did not start, so nothing else will remove the spool files.
            for path in spools.iter().flat_map(|(out, err)| [out, err]) {
                let _ = fs::remove_file(path);
            }
            return Err(e);
        }
    };
    let status = wait_for(&mut child, limit, watch)?;
    if status.is_none() {
        kill_tree(child.id(), group);
        child.wait()?;
        if let Some(limit) = limit {
            eprintln!(
                "'{program}' did not finish within {}s and was stopped",
                limit.as_secs()
            );
        }
    }
    let (out, err) = match (spools, keep) {
        (Some((o, e)), Some(keep)) => (tail_of(&o, keep), tail_of(&e, keep)),
        _ => Default::default(),
    };
    Ok((status, out, err))
}
