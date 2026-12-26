// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Sharing file blocks (reflinks), and careful ways to copy, write and link.
//!
//! Linux has `FICLONE` on Btrfs and XFS; Windows shares blocks by itself when copying on
//! a Dev Drive. Everywhere else a copy is a copy.

#![allow(unsafe_code, reason = "calls the system")]

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use std::io::Write;
use std::path::Path;

#[cfg(target_os = "linux")]
use nix::ioctl_write_int;

// FICLONE takes the source fd by value: `ioctl_readwrite!` would pass a pointer,
// fail with EBADF, and quietly turn every clone into a full copy.
#[cfg(target_os = "linux")]
ioctl_write_int!(ficlone, 0x94, 9);

/// Whether every workspace is a full copy: blocks are shared on Linux only.
pub fn is_problematic_fs(fs: &str) -> bool {
    !cfg!(target_os = "linux")
        || !matches!(
            fs.to_ascii_lowercase().as_str(),
            "btrfs" | "xfs" | "bcachefs" | "ocfs2"
        )
}

/// Make `dst` share the blocks of `src`; an error if the filesystem cannot.
#[cfg(target_os = "linux")]
#[expect(clippy::cast_sign_loss, reason = "an open fd is never negative")]
pub fn reflink(src: &Path, dst: &Path) -> Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    let source = OpenOptions::new().read(true).open(src)?;
    let dest = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dst)?;
    // SAFETY: both fds are open, and FICLONE takes the source by value.
    unsafe { ficlone(dest.as_raw_fd(), source.as_raw_fd() as std::ffi::c_ulong) }
        .map_err(anyhow::Error::from)
        .with_context(|| format!("FICLONE failed for {}", src.display()))?;
    // FICLONE shares data only; unlike `fs::copy` it leaves the mode behind.
    dest.set_permissions(source.metadata()?.permissions())?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn reflink(_src: &Path, _dst: &Path) -> Result<()> {
    Err(anyhow::anyhow!(
        "native reflinks are only implemented on Linux"
    ))
}

/// Copy `src` to `dst`, making its folder first.
pub fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

/// Retry `f` for a moment while Windows reports a file as in use: antivirus and
/// indexing open new files briefly.
pub fn retry_busy<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    // Up to 3 s: a program that has a folder open may need that long to let go.
    for _ in 0..60 {
        match f() {
            // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32)) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => return other,
        }
    }
    f()
}

/// Write `bytes` to `path` through a temp file, so a kill never leaves a half-written file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    // The name can be guessed: never write through a link that waits there.
    let _ = std::fs::remove_file(&tmp);
    std::fs::File::create_new(&tmp)?.write_all(bytes)?;
    retry_busy(|| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Fail if `path` is a link (or a junction): Shadow's own files never are.
pub fn refuse_link(path: &Path) -> Result<()> {
    anyhow::ensure!(
        !path.is_symlink(),
        "'{}' is a link; Shadow does not write or delete through links",
        path.display()
    );
    Ok(())
}

/// Open the lock file `path`, making it if needed, without touching what is in it.
pub fn open_lock(path: &Path) -> Result<std::fs::File> {
    refuse_link(path)?;
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?)
}

/// Create a symlink. Links are only tracked on Unix, so elsewhere this is a no-op.
pub fn make_symlink(target: &Path, link: &Path) -> Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("creating symlink {}", link.display()))?;
    #[cfg(not(unix))]
    let _ = (target, link);
    Ok(())
}

/// Link an installed package, or a file in `.bin`, at `link`.
///
/// Symlinks need special rights on Windows, so a package is linked with a
/// junction there. Those only lead to directories, so a file is copied.
pub fn link_package(target: &Path, link: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use anyhow::Context;
        if !target.is_dir() {
            return copy_file(target, link);
        }
        junction::create(target, link)
            .with_context(|| format!("linking {} to {}", link.display(), target.display()))
    }
    #[cfg(not(windows))]
    make_symlink(target, link)
}

#[cfg(test)]
mod tests;
