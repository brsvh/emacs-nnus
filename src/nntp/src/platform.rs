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

//! Linux `TCP_QUICKACK` socket helper for NNTP pipelining (§4.2).

use tokio::net::TcpStream;

/// Re-arm Linux `TCP_QUICKACK` on `stream` to avoid 40 ms delayed
/// ACK stalls during NNTP pipelining.  `TCP_QUICKACK` is non-sticky
/// on Linux and must be called after each `read()`.  No-op elsewhere.
#[cfg(target_os = "linux")]
pub(crate) fn enable_quickack(stream: &TcpStream) {
    use std::os::fd::AsRawFd;

    let fd = stream.as_raw_fd();
    let val: libc::c_int = 1;
    let ptr = std::ptr::from_ref(&val).cast::<libc::c_void>();
    let len = size_of::<libc::c_int>() as libc::socklen_t;

    // SAFETY: `fd` is a valid, live socket descriptor owned by
    // `stream` for the duration of this call; `ptr` points to an
    // initialized `c_int` readable for `len` bytes.
    #[expect(
        unsafe_code,
        reason = "Linux TCP_QUICKACK setsockopt disables delayed ACK"
    )]
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            ptr,
            len,
        )
    };
}

/// Non-Linux fallback: `TCP_QUICKACK` is Linux-specific.
#[cfg(not(target_os = "linux"))]
pub(crate) fn enable_quickack(_stream: &TcpStream) {}
