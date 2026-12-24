// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Low-level copy-on-write reflink primitives and filesystem probing.
//!
//! On Linux we use the `FICLONE` ioctl, which is supported by CoW filesystems
//! such as Btrfs and XFS. Recent Windows versions clone by themselves when copying
//! within a ReFS volume (a Dev Drive). When unsupported (Ext4/NTFS/FAT32/…) the caller falls
//! back to a byte copy so the engine never panics.

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use std::path::Path;

#[cfg(target_os = "linux")]
use nix::ioctl_write_int;

// `FICLONE` (`_IOW(0x94, 9, int)`): the ioctl *argument* is the source fd
// passed **by value** (`ioctl(dst_fd, FICLONE, src_fd)`), not a pointer —
// `ioctl_write_int!` is the matching nix variant. (`ioctl_readwrite!` would
// pass `&mut fd`, which the kernel misinterprets as an fd number and rejects
// with EBADF, silently degrading every clone to a full copy.)
#[cfg(target_os = "linux")]
ioctl_write_int!(ficlone, 0x94, 9);

/// Sharing file contents is only implemented on Linux, so elsewhere every workspace is a full copy.
pub fn is_problematic_fs(fs: &str) -> bool {
    !cfg!(target_os = "linux")
        || !matches!(
            fs.to_ascii_lowercase().as_str(),
            "btrfs" | "xfs" | "bcachefs" | "ocfs2"
        )
}

/// Attempt a native reflink of `src` onto `dst`.
///
/// Returns an error (rather than panicking) when the operation is unsupported
/// so callers can transparently fall back to [`copy_file`].
#[cfg(target_os = "linux")]
pub fn reflink(src: &Path, dst: &Path) -> Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    let source = OpenOptions::new().read(true).open(src)?;
    let dest = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dst)?;
    // SAFETY: `dest` is a valid open fd; the source fd is passed by value as
    // the ioctl argument, exactly as `FICLONE` expects.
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

/// Copy `src` onto `dst`, preserving the parent directory.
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
    std::fs::write(&tmp, bytes)?;
    retry_busy(|| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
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
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn classifies_filesystems() {
        assert!(is_problematic_fs("ext4"));
        assert!(is_problematic_fs("NTFS"));
        assert!(is_problematic_fs("ReFS"));
        assert!(is_problematic_fs("overlay"));
        assert!(is_problematic_fs("nfs"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_copy_on_write_filesystems_share_contents() {
        for fs in ["btrfs", "XFS", "bcachefs", "ocfs2"] {
            assert!(!is_problematic_fs(fs), "{fs}");
        }
    }

    #[test]
    fn copy_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.txt");
        let dst = dir.path().join("nested/b.txt");
        std::fs::write(&src, b"hello shadow").unwrap();
        copy_file(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"hello shadow");
    }

    /// Exercise the real `FICLONE` path. On CoW filesystems (btrfs/xfs) this
    /// must succeed; elsewhere it may only fail with the classic
    /// "unsupported operation" errnos. Any other errno (notably `EBADF`/`EINVAL`)
    /// indicates a broken ioctl call shape rather than an unsupporting
    /// filesystem — that regression silently degraded every workspace to
    /// full copies, so it must fail the test.
    #[cfg(target_os = "linux")]
    #[test]
    fn reflink_uses_a_correct_ficlone_call() {
        use nix::errno::Errno;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, vec![7u8; 1 << 20]).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&src, PermissionsExt::from_mode(0o750)).unwrap();

        match reflink(&src, &dst) {
            Ok(()) => {
                assert_eq!(std::fs::read(&dst).unwrap(), vec![7u8; 1 << 20]);
                assert_eq!(std::fs::metadata(&src).unwrap().len(), 1 << 20);
                let mode = std::fs::metadata(&dst).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o750);
            }
            Err(e) => {
                let errno = e.chain().find_map(|c| c.downcast_ref::<Errno>()).copied();
                assert!(
                    matches!(
                        errno,
                        Some(Errno::EOPNOTSUPP)
                            | Some(Errno::ENOTTY)
                            | Some(Errno::EXDEV)
                            | Some(Errno::ENOSYS)
                    ),
                    "reflink failed with an errno that suggests a broken ioctl \
                     (expected only 'filesystem does not support reflink'): {errno:?}: {e:#}"
                );
            }
        }
    }
}
