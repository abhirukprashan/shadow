// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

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

#[cfg(unix)]
#[test]
fn write_atomic_does_not_write_through_a_planted_link() {
    let dir = tempfile::tempdir().unwrap();
    let (path, outside) = (dir.path().join("lock"), dir.path().join("outside"));
    std::fs::write(&outside, "keep").unwrap();
    for seq in 0..500 {
        let tmp = dir
            .path()
            .join(format!("lock.{}.{seq}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&outside, tmp).unwrap();
    }
    write_atomic(&path, b"new").unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
}
