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

//! Linux-isolated `FS_NOCOMP_FL` setup for `.nnpk` directories.

use std::fs;
use std::io;
use std::path::Path;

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
    use std::ffi::c_int;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::path::Path;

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

    pub(super) fn try_enable_dir_nocomp_linux(
        dir: &Path,
    ) -> io::Result<bool> {
        let file = File::open(dir)?;
        let mut flags: c_int = 0;
        #[expect(
            unsafe_code,
            reason = "Linux FS_IOC_GETFLAGS ioctl for FS_NOCOMP_FL"
        )]
        let get_rc: c_int = unsafe {
            // SAFETY: `file.as_raw_fd()` is a live open directory fd
            // and `&mut flags` points to valid `c_int` storage as
            // expected by Linux `fs/ioctl.c` `FS_IOC_GETFLAGS`.
            libc::ioctl(
                file.as_raw_fd(),
                FS_IOC_GETFLAGS,
                &mut flags as *mut c_int,
            )
        };
        if get_rc != 0 {
            let err = io::Error::last_os_error();
            if is_unsupported_ioctl(&err) {
                return Ok(false);
            }
            return Err(err);
        }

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
