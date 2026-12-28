// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! Linux-isolated filesystem probes (`statfs` and `FS_NOCOMP_FL`).
//!
//! All Linux filesystem `statfs` and `FS_IOC_*` syscalls live in this
//! single audited module so `nnusd`, `nnusctl`, and `nnus-pack` share
//! identical probe semantics with minimal `unsafe_code` surface.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Per-session staging quota ceiling (256 MiB).
pub const STAGE_SESSION_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Filesystem probe result for a target path or its nearest ancestor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FsProbe {
    /// Existing path actually probed (target or nearest ancestor).
    pub probed_path: Option<PathBuf>,
    /// Whether the target path itself already exists.
    pub target_exists: bool,
    /// Detected filesystem type label (for example `"tmpfs"`).
    pub fs_type: String,
    /// Whether the probed filesystem is `tmpfs`.
    pub is_tmpfs: bool,
    /// Total filesystem size in bytes, when available.
    pub total_bytes: Option<u64>,
    /// Available unprivileged bytes, when available.
    pub avail_bytes: Option<u64>,
    /// Recommended stage quota (`min(256 MiB, 10% of total)`).
    pub stage_quota_bytes: Option<u64>,
}

/// `FS_NOCOMP_FL` probe result for a pack directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NocompProbe {
    /// Configured pack directory path.
    pub target_path: PathBuf,
    /// Nearest existing directory actually inspected.
    pub probed_path: Option<PathBuf>,
    /// Detected filesystem type label.
    pub fs_type: String,
    /// Whether `FS_IOC_GETFLAGS` succeeded on a btrfs directory.
    pub supported: bool,
    /// Whether `FS_NOCOMP_FL` is currently active on the inspected
    /// directory.
    pub enabled_on_probed: Option<bool>,
    /// Human-readable status note (for example degraded fallback).
    pub note: String,
}

/// Walk upward from `path` until an existing filesystem node is
/// found.
#[must_use]
pub fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(candidate) = cur {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        cur = candidate.parent();
    }
    None
}

/// Check whether `path` has owner-only (`0700`) Unix permissions.
#[must_use]
pub fn is_owner_only_dir(path: &Path) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path).ok()?;
        if !meta.is_dir() {
            return Some(false);
        }
        Some((meta.permissions().mode() & 0o077) == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Probe filesystem type and capacity for `path` (read-only).
#[must_use]
pub fn probe_fs(path: &Path) -> FsProbe {
    let target_exists = path.exists();
    let Some(probed) = nearest_existing_ancestor(path) else {
        return FsProbe {
            probed_path: None,
            target_exists,
            fs_type: "unknown".to_owned(),
            is_tmpfs: false,
            total_bytes: None,
            avail_bytes: None,
            stage_quota_bytes: None,
        };
    };

    #[cfg(target_os = "linux")]
    {
        linux::probe_fs_linux(&probed, target_exists)
    }

    #[cfg(not(target_os = "linux"))]
    {
        FsProbe {
            probed_path: Some(probed),
            target_exists,
            fs_type: "unsupported-os".to_owned(),
            is_tmpfs: false,
            total_bytes: None,
            avail_bytes: None,
            stage_quota_bytes: None,
        }
    }
}

/// Probe whether `path` resides on `tmpfs` and return its 10% global
/// staging quota in bytes (`None` if not `tmpfs`).
#[must_use]
pub fn probe_tmpfs_global_quota(path: &Path) -> Option<u64> {
    let probe = probe_fs(path);
    if !probe.is_tmpfs {
        return None;
    }
    probe.total_bytes.map(|total| total / 10)
}

/// Probe whether `FS_NOCOMP_FL` can be inspected on `path`
/// (read-only).
#[must_use]
pub fn probe_nocomp(path: &Path) -> NocompProbe {
    let fs = probe_fs(path);
    let Some(probed) = fs.probed_path.clone() else {
        return NocompProbe {
            target_path: path.to_path_buf(),
            probed_path: None,
            fs_type: fs.fs_type,
            supported: false,
            enabled_on_probed: None,
            note: "no existing ancestor directory found".to_owned(),
        };
    };

    #[cfg(target_os = "linux")]
    {
        linux::probe_nocomp_linux(path, &probed, fs.fs_type)
    }

    #[cfg(not(target_os = "linux"))]
    {
        NocompProbe {
            target_path: path.to_path_buf(),
            probed_path: Some(probed),
            fs_type: fs.fs_type,
            supported: false,
            enabled_on_probed: None,
            note: "FS_NOCOMP_FL is Linux-only; ignored".to_owned(),
        }
    }
}

/// Create `dir` (and parents) and attempt to apply `FS_NOCOMP_FL`
/// (`chattr +m`) on Linux btrfs to avoid double compression.
///
/// Unsupported filesystems (`EOPNOTSUPP`, `ENOTTY`, `EINVAL`,
/// `EPERM`, `EROFS`) are gracefully ignored and return `Ok(false)`.
///
/// # Errors
///
/// Returns an I/O error if creating `dir` fails or an unexpected
/// kernel error occurs while inspecting flags.
pub fn init_pack_dir(dir: &Path) -> io::Result<bool> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pack directory path cannot be empty",
        ));
    }
    fs::create_dir_all(dir)?;
    try_enable_dir_nocomp(dir)
}

/// Attempt to enable `FS_NOCOMP_FL` on an existing directory.
///
/// Returns `Ok(true)` if the flag was applied, or `Ok(false)` on
/// non-Linux platforms and filesystems that do not support it.
///
/// # Errors
///
/// Returns an I/O error if opening `dir` fails or an unexpected
/// ioctl error occurs.
pub fn try_enable_dir_nocomp(dir: &Path) -> io::Result<bool> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pack directory path cannot be empty",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        linux::try_enable_dir_nocomp_linux(dir)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, c_int};
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{FsProbe, NocompProbe, STAGE_SESSION_MAX_BYTES};

    const FS_COMPR_FL: c_int = 0x0000_0004;
    const FS_NOCOMP_FL: c_int = 0x0000_0400;

    #[cfg(target_pointer_width = "64")]
    const FS_IOC_GETFLAGS: libc::Ioctl = 0x8008_6601 as libc::Ioctl;
    #[cfg(target_pointer_width = "32")]
    const FS_IOC_GETFLAGS: libc::Ioctl = 0x8004_6601 as libc::Ioctl;

    #[cfg(target_pointer_width = "64")]
    const FS_IOC_SETFLAGS: libc::Ioctl = 0x4008_6602 as libc::Ioctl;
    #[cfg(target_pointer_width = "32")]
    const FS_IOC_SETFLAGS: libc::Ioctl = 0x4004_6602 as libc::Ioctl;

    fn fs_type_name(magic: i64) -> String {
        match magic {
            m if m == libc::TMPFS_MAGIC => "tmpfs".to_owned(),
            m if m == libc::BTRFS_SUPER_MAGIC => "btrfs".to_owned(),
            m if m == libc::EXT4_SUPER_MAGIC => "ext4".to_owned(),
            m if m == libc::XFS_SUPER_MAGIC => "xfs".to_owned(),
            m if m == libc::OVERLAYFS_SUPER_MAGIC => {
                "overlayfs".to_owned()
            }
            other => format!("0x{other:x}"),
        }
    }

    fn is_unsupported_ioctl(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(
                libc::EOPNOTSUPP
                    | libc::ENOTTY
                    | libc::EINVAL
                    | libc::EPERM
                    | libc::EROFS
            )
        )
    }

    fn get_inode_flags(file: &File) -> io::Result<c_int> {
        let mut flags: c_int = 0;
        #[expect(
            unsafe_code,
            reason = "Linux FS_IOC_GETFLAGS ioctl for FS_NOCOMP_FL"
        )]
        let rc: c_int = unsafe {
            // SAFETY: `file.as_raw_fd()` is a live open descriptor
            // and `&mut flags` is valid writable `c_int` storage for
            // Linux `fs/ioctl.c` `FS_IOC_GETFLAGS`.
            libc::ioctl(
                file.as_raw_fd(),
                FS_IOC_GETFLAGS,
                &mut flags as *mut c_int,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(flags)
    }

    pub(super) fn probe_fs_linux(
        probed: &Path,
        target_exists: bool,
    ) -> FsProbe {
        let Ok(c_path) = CString::new(probed.as_os_str().as_bytes())
        else {
            return FsProbe {
                probed_path: Some(probed.to_path_buf()),
                target_exists,
                fs_type: "invalid-path".to_owned(),
                is_tmpfs: false,
                total_bytes: None,
                avail_bytes: None,
                stage_quota_bytes: None,
            };
        };

        let mut buf = MaybeUninit::<libc::statfs>::uninit();
        #[expect(
            unsafe_code,
            reason = "Linux statfs syscall for tmpfs and quota probe"
        )]
        let rc = unsafe {
            // SAFETY: `c_path` is a valid NUL-terminated path and
            // `buf` points to writable `statfs` storage.
            libc::statfs(c_path.as_ptr(), buf.as_mut_ptr())
        };

        if rc != 0 {
            return FsProbe {
                probed_path: Some(probed.to_path_buf()),
                target_exists,
                fs_type: "statfs-error".to_owned(),
                is_tmpfs: false,
                total_bytes: None,
                avail_bytes: None,
                stage_quota_bytes: None,
            };
        }

        #[expect(
            unsafe_code,
            reason = "statfs succeeded so buffer is initialized"
        )]
        let stat = unsafe {
            // SAFETY: `libc::statfs` returned 0; `buf` is init.
            buf.assume_init()
        };

        let magic = stat.f_type;
        let is_tmpfs = magic == libc::TMPFS_MAGIC;
        let bsize = u64::try_from(stat.f_bsize).ok();
        let total_bytes =
            bsize.and_then(|bs| stat.f_blocks.checked_mul(bs));
        let avail_bytes =
            bsize.and_then(|bs| stat.f_bavail.checked_mul(bs));
        let stage_quota_bytes = total_bytes
            .map(|total| (total / 10).min(STAGE_SESSION_MAX_BYTES));

        FsProbe {
            probed_path: Some(probed.to_path_buf()),
            target_exists,
            fs_type: fs_type_name(magic),
            is_tmpfs,
            total_bytes,
            avail_bytes,
            stage_quota_bytes,
        }
    }

    pub(super) fn probe_nocomp_linux(
        target: &Path,
        probed: &Path,
        fs_type: String,
    ) -> NocompProbe {
        let file = match File::open(probed) {
            Ok(f) => f,
            Err(err) => {
                return NocompProbe {
                    target_path: target.to_path_buf(),
                    probed_path: Some(probed.to_path_buf()),
                    fs_type,
                    supported: false,
                    enabled_on_probed: None,
                    note: format!("unable to open directory: {err}"),
                };
            }
        };

        match get_inode_flags(&file) {
            Ok(flags) => {
                let is_btrfs = fs_type == "btrfs";
                let enabled = (flags & FS_NOCOMP_FL) != 0;
                let note = if is_btrfs {
                    if enabled {
                        "FS_NOCOMP_FL active on btrfs".to_owned()
                    } else {
                        concat!(
                            "btrfs supports FS_NOCOMP_FL ",
                            "(applied on pack dir init)"
                        )
                        .to_owned()
                    }
                } else {
                    format!(
                        concat!(
                            "FS_IOC_GETFLAGS readable on {}; ",
                            "FS_NOCOMP_FL is only needed on btrfs"
                        ),
                        fs_type
                    )
                };
                NocompProbe {
                    target_path: target.to_path_buf(),
                    probed_path: Some(probed.to_path_buf()),
                    fs_type,
                    supported: is_btrfs,
                    enabled_on_probed: Some(enabled),
                    note,
                }
            }
            Err(err) if is_unsupported_ioctl(&err) => NocompProbe {
                target_path: target.to_path_buf(),
                probed_path: Some(probed.to_path_buf()),
                fs_type,
                supported: false,
                enabled_on_probed: None,
                note: format!(
                    concat!(
                        "FS_NOCOMP_FL unsupported on filesystem ",
                        "(gracefully ignored: {})"
                    ),
                    err
                ),
            },
            Err(err) => NocompProbe {
                target_path: target.to_path_buf(),
                probed_path: Some(probed.to_path_buf()),
                fs_type,
                supported: false,
                enabled_on_probed: None,
                note: format!("FS_IOC_GETFLAGS failed: {err}"),
            },
        }
    }

    pub(super) fn try_enable_dir_nocomp_linux(
        dir: &Path,
    ) -> io::Result<bool> {
        let file = File::open(dir)?;
        let flags = match get_inode_flags(&file) {
            Ok(f) => f,
            Err(err) if is_unsupported_ioctl(&err) => {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };

        if (flags & FS_NOCOMP_FL) != 0 && (flags & FS_COMPR_FL) == 0 {
            return Ok(true);
        }

        let mut next_flags: c_int =
            (flags & !FS_COMPR_FL) | FS_NOCOMP_FL;
        #[expect(
            unsafe_code,
            reason = "Linux FS_IOC_SETFLAGS ioctl for FS_NOCOMP_FL"
        )]
        let set_rc: c_int = unsafe {
            // SAFETY: `file.as_raw_fd()` is a live open directory fd
            // and `&mut next_flags` points to valid `c_int` storage.
            libc::ioctl(
                file.as_raw_fd(),
                FS_IOC_SETFLAGS,
                &mut next_flags as *mut c_int,
            )
        };
        if set_rc != 0 {
            let err = io::Error::last_os_error();
            if is_unsupported_ioctl(&err) {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_ancestor_falls_back_to_existing_parent() {
        let path = Path::new("/nonexistent-nnus-probe-dir/a/b/c");
        let ancestor = nearest_existing_ancestor(path);
        assert_eq!(ancestor.as_deref(), Some(Path::new("/")));
    }

    #[test]
    fn nocomp_gracefully_handles_non_btrfs_or_tmpfs() {
        if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR")
            && !rt.is_empty()
        {
            let probe = probe_nocomp(Path::new(&rt));
            assert!(!probe.supported);
            let res = try_enable_dir_nocomp(Path::new(&rt));
            assert!(matches!(res, Ok(false)));
        }
    }
}
