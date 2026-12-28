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

//! Underlying TCP/TLS stream and RFC 4978 DEFLATE codec wrappers.
//!
//! # Transport Invariants
//!
//! - [`BaseStream::Upgrading`] acts as a transient placeholder while
//!   `std::mem::replace` moves a plain [`TcpStream`] into a
//!   `tokio_rustls` TLS handshake during `STARTTLS`; failure leaves
//!   the stream closed (`BrokenPipe`).
//! - [`DeflateCodec`] implements RFC 4978 raw DEFLATE (`zlib_header =
//!   false`) with `Z_SYNC_FLUSH` per command/response boundary and
//!   absorbs any pipelined bytes arriving after
//!   `OK [COMPRESSIONACTIVE]`.

use std::fmt;
use std::io;

use flate2::{
    Compress, Compression, Decompress, FlushCompress, FlushDecompress,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use super::READ_CHUNK_BYTES;
use crate::ImapError;
use crate::tls::format_protocol_version;

pub(super) enum BaseStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    Upgrading,
}

impl fmt::Debug for BaseStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(_) => f.write_str("BaseStream::Plain"),
            Self::Tls(_) => f.write_str("BaseStream::Tls"),
            Self::Upgrading => f.write_str("BaseStream::Upgrading"),
        }
    }
}

impl BaseStream {
    pub(super) const fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    pub(super) fn tls_version(&self) -> Option<String> {
        match self {
            Self::Tls(s) => format_protocol_version(
                s.get_ref().1.protocol_version(),
            ),
            Self::Plain(_) | Self::Upgrading => None,
        }
    }

    pub(super) async fn read(
        &mut self,
        dst: &mut [u8],
    ) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(dst).await,
            Self::Tls(s) => s.read(dst).await,
            Self::Upgrading => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream is upgrading",
            )),
        }
    }

    pub(super) async fn write_all_and_flush(
        &mut self,
        src: &[u8],
    ) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(src).await,
            Self::Tls(s) => {
                s.write_all(src).await?;
                s.flush().await
            }
            Self::Upgrading => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream is upgrading",
            )),
        }
    }
}

pub(super) struct DeflateCodec {
    compressor: Compress,
    decompressor: Decompress,
    pub(super) raw_in: Vec<u8>,
    raw_pos: usize,
    pub(super) read_scratch: Vec<u8>,
    write_scratch: Vec<u8>,
}

impl fmt::Debug for DeflateCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeflateCodec")
            .field("buffered_in", &(self.raw_in.len() - self.raw_pos))
            .finish()
    }
}

impl DeflateCodec {
    pub(super) fn new(leftover: Vec<u8>) -> Self {
        // RFC 4978 raw DEFLATE stream (zlib_header = false).
        Self {
            compressor: Compress::new(Compression::default(), false),
            decompressor: Decompress::new(false),
            raw_in: leftover,
            raw_pos: 0,
            read_scratch: vec![0u8; 64 * 1024],
            write_scratch: vec![0u8; 8192],
        }
    }

    pub(super) fn compress_sync(
        &mut self,
        plain: &[u8],
    ) -> Result<Vec<u8>, ImapError> {
        let mut out = Vec::with_capacity(plain.len() + 16);
        let mut in_pos = 0usize;
        let tmp_len = self.write_scratch.len();

        loop {
            let before_in = self.compressor.total_in();
            let before_out = self.compressor.total_out();
            let _status = self
                .compressor
                .compress(
                    &plain[in_pos..],
                    &mut self.write_scratch,
                    FlushCompress::Sync,
                )
                .map_err(|e| ImapError::Compression(e.to_string()))?;
            let consumed =
                (self.compressor.total_in() - before_in) as usize;
            let produced =
                (self.compressor.total_out() - before_out) as usize;
            in_pos += consumed;
            out.extend_from_slice(&self.write_scratch[..produced]);
            if in_pos >= plain.len() && produced < tmp_len {
                break;
            }
        }
        Ok(out)
    }

    /// Inflate at most `max_out` bytes from `raw_in` into `dst` to
    /// defend against compression-bomb payloads.
    pub(super) fn inflate_step(
        &mut self,
        dst: &mut Vec<u8>,
        max_out: usize,
    ) -> Result<usize, ImapError> {
        if self.raw_pos >= self.raw_in.len() {
            return Ok(0);
        }
        let cap = max_out.clamp(4096, READ_CHUNK_BYTES);
        let old_len = dst.len();
        dst.resize(old_len + cap, 0);
        let before_in = self.decompressor.total_in();
        let before_out = self.decompressor.total_out();
        let res = self.decompressor.decompress(
            &self.raw_in[self.raw_pos..],
            &mut dst[old_len..],
            FlushDecompress::Sync,
        );
        let consumed =
            (self.decompressor.total_in() - before_in) as usize;
        let produced =
            (self.decompressor.total_out() - before_out) as usize;
        self.raw_pos += consumed;
        if self.raw_pos == self.raw_in.len() {
            self.raw_in.clear();
            self.raw_pos = 0;
        } else if self.raw_pos >= 1024 * 1024 {
            self.raw_in.drain(..self.raw_pos);
            self.raw_pos = 0;
        }
        dst.truncate(old_len + produced);
        if let Err(err) = res {
            return Err(ImapError::Compression(err.to_string()));
        }
        Ok(produced)
    }
}
