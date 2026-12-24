// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Filesystem helpers: type detection and content hashing.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Chunk size for streaming file reads (keeps peak memory constant regardless
/// of file size).
const HASH_CHUNK: usize = 64 * 1024;

/// Stream a file through SHA-256, returning `(hex digest, size in bytes)`.
///
/// Unlike a whole-file `fs::read` + hash, this uses constant memory and works
/// on files much larger than RAM.
pub fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

/// Like [`Path::canonicalize`], but on Windows without the `\\?\` prefix, which
/// many programs cannot handle in a path or as their working directory.
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if cfg!(windows)
        && let Some(plain) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"))
    {
        if let Some(share) = plain.strip_prefix(r"UNC\") {
            return Ok(format!(r"\\{share}").into());
        }
        if plain.as_bytes().get(1) == Some(&b':') {
            return Ok(plain.into());
        }
    }
    Ok(path)
}

/// Detect the filesystem name for the volume containing `path`.
///
/// Falls back to `"unknown"` rather than failing so callers can always choose a
/// safe copy-based strategy.
pub fn detect_fs_name(path: &Path) -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = nix::sys::statfs::statfs(path) {
            return magic_to_name(stat.filesystem_type().0);
        }
        "unknown".to_string()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = path;
        "apfs".to_string()
    }
    #[cfg(windows)]
    {
        windows_fs_name(path).unwrap_or_else(|| "unknown".to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        "unknown".to_string()
    }
}

#[cfg(windows)]
fn windows_fs_name(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};

    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut volume = vec![0u16; path.len().max(261)];
    let mut name = [0u16; 261];
    // SAFETY: both strings are NUL-terminated, and every buffer is passed with
    // its real length. The null pointers are for results we do not want.
    let found = unsafe {
        GetVolumePathNameW(path.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
            && GetVolumeInformationW(
                volume.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            ) != 0
    };
    let len = name.iter().position(|c| *c == 0)?;
    found.then(|| String::from_utf16_lossy(&name[..len]).to_ascii_lowercase())
}

/// Map a Linux `statfs.f_type` magic to a human-readable name.
#[cfg(target_os = "linux")]
fn magic_to_name(magic: i64) -> String {
    // Magic constants (from `linux/magic.h`). Some only exist on certain libc
    // versions, so compare numerically.
    const EXT2: i64 = 0xEF53;
    const BTRFS: i64 = 0x9123_683E;
    const XFS: i64 = 0x5846_5342;
    const ZFS: i64 = 0x2FC1_2FC1;
    const TMPFS: i64 = 0x0102_1994;
    const NFS: i64 = 0x6969;
    const MSDOS: i64 = 0x4d44;

    match magic {
        EXT2 => "ext4".to_string(),
        BTRFS => "btrfs".to_string(),
        XFS => "xfs".to_string(),
        ZFS => "zfs".to_string(),
        TMPFS => "tmpfs".to_string(),
        NFS => "nfs".to_string(),
        MSDOS => "vfat".to_string(),
        _ => format!("unknown(0x{magic:x})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_a_name() {
        let name = detect_fs_name(Path::new("."));
        assert!(!name.is_empty());
        assert!(!cfg!(windows) || name != "unknown");
    }

    #[test]
    #[cfg(windows)]
    fn canonical_paths_are_plain() {
        let dir = tempfile::tempdir().unwrap();
        let path = canonicalize(dir.path()).unwrap();
        assert!(!path.to_str().unwrap().starts_with(r"\\"), "{path:?}");
        assert!(path.is_dir());
    }
}
