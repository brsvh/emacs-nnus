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

//! Fixed 18-byte hexadecimal frame header and raw wire frame codec.

use std::io::{self, Read, Write};

use serde::Serialize;

use crate::ProtoError;

/// Current wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Fixed byte length of every IPC frame header.
pub const HEADER_LEN: usize = 18;

/// Hard wire limit for the JSON payload (4 MiB).
pub const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Hard wire limit for an in-band binary blob (64 MiB).
pub const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;

/// Soft threshold above which payloads prefer `stage/` bypass files
/// when `$XDG_RUNTIME_DIR` is a `tmpfs` (32 KiB).
pub const STAGE_THRESHOLD_BYTES: usize = 32 * 1024;

/// Single-byte frame kind tag in byte 16 of the 18-byte header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    /// Client-to-daemon request (`q`).
    Request = b'q',
    /// Daemon-to-client response (`r`).
    Response = b'r',
    /// Asynchronous daemon-to-client event (`e`).
    Event = b'e',
    /// Error response or protocol error frame (`x`).
    Error = b'x',
}

impl FrameKind {
    /// Parse a frame kind tag from its ASCII byte.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            b'q' => Some(Self::Request),
            b'r' => Some(Self::Response),
            b'e' => Some(Self::Event),
            b'x' => Some(Self::Error),
            _ => None,
        }
    }

    /// Return the ASCII tag byte for this frame kind.
    #[must_use]
    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Decoded 18-byte IPC frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    /// Length in bytes of the UTF-8 JSON envelope.
    pub json_len: usize,
    /// Length in bytes of the trailing raw binary blob.
    pub blob_len: usize,
    /// Frame direction/category tag.
    pub kind: FrameKind,
}

impl FrameHeader {
    /// Construct and validate a [`FrameHeader`] against wire limits.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::JsonTooLarge`] or
    /// [`ProtoError::BlobTooLarge`] if either length exceeds its
    /// hard wire limit.
    pub const fn new(
        kind: FrameKind,
        json_len: usize,
        blob_len: usize,
    ) -> Result<Self, ProtoError> {
        if json_len > MAX_JSON_BYTES {
            return Err(ProtoError::JsonTooLarge(json_len));
        }
        if blob_len > MAX_BLOB_BYTES {
            return Err(ProtoError::BlobTooLarge(blob_len));
        }
        Ok(Self {
            json_len,
            blob_len,
            kind,
        })
    }

    /// Encode this header into its fixed 18-byte wire form.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::JsonTooLarge`] or
    /// [`ProtoError::BlobTooLarge`] if either length exceeds its
    /// hard wire limit.
    pub fn encode(&self) -> Result<[u8; HEADER_LEN], ProtoError> {
        if self.json_len > MAX_JSON_BYTES {
            return Err(ProtoError::JsonTooLarge(self.json_len));
        }
        if self.blob_len > MAX_BLOB_BYTES {
            return Err(ProtoError::BlobTooLarge(self.blob_len));
        }
        let mut out = [0u8; HEADER_LEN];
        write_hex8(&mut out[0..8], self.json_len);
        write_hex8(&mut out[8..16], self.blob_len);
        out[16] = self.kind.as_byte();
        out[17] = b'\n';
        Ok(out)
    }

    /// Decode and validate an 18-byte wire header.
    ///
    /// Enforces strict lowercase hexadecimal digits, a known kind
    /// byte, a trailing LF (`0x0a`), and the 4 MiB / 64 MiB hard
    /// payload limits before any payload buffer is allocated.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::InvalidHeader`],
    /// [`ProtoError::JsonTooLarge`], or [`ProtoError::BlobTooLarge`].
    pub fn decode(
        buf: &[u8; HEADER_LEN],
    ) -> Result<Self, ProtoError> {
        if buf[17] != b'\n' {
            return Err(ProtoError::InvalidHeader);
        }
        let kind = FrameKind::from_byte(buf[16])
            .ok_or(ProtoError::InvalidHeader)?;
        let json_len = parse_hex8(&buf[0..8])?;
        let blob_len = parse_hex8(&buf[8..16])?;
        Self::new(kind, json_len, blob_len)
    }
}

/// Complete owned IPC wire frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    /// Frame category tag.
    pub kind: FrameKind,
    /// UTF-8 JSON envelope bytes.
    pub json: Vec<u8>,
    /// Optional raw binary blob (may contain arbitrary non-UTF-8
    /// bytes).
    pub blob: Vec<u8>,
}

impl RawFrame {
    /// Construct a [`RawFrame`] by serializing `envelope` to JSON.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::Json`], [`ProtoError::JsonTooLarge`],
    /// or [`ProtoError::BlobTooLarge`].
    pub fn from_json<T: Serialize>(
        kind: FrameKind,
        envelope: &T,
        blob: Vec<u8>,
    ) -> Result<Self, ProtoError> {
        let json = serde_json::to_vec(envelope)?;
        let _ = FrameHeader::new(kind, json.len(), blob.len())?;
        Ok(Self { kind, json, blob })
    }

    /// Return the validated 18-byte header for this frame.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::JsonTooLarge`] or
    /// [`ProtoError::BlobTooLarge`].
    pub fn header(&self) -> Result<FrameHeader, ProtoError> {
        FrameHeader::new(self.kind, self.json.len(), self.blob.len())
    }

    /// Append the wire representation of this frame to `out`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::JsonTooLarge`] or
    /// [`ProtoError::BlobTooLarge`].
    pub fn encode_into(
        &self,
        out: &mut Vec<u8>,
    ) -> Result<(), ProtoError> {
        let hdr = self.header()?.encode()?;
        out.reserve(HEADER_LEN + self.json.len() + self.blob.len());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&self.json);
        out.extend_from_slice(&self.blob);
        Ok(())
    }

    /// Encode this frame into a fresh byte vector.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::JsonTooLarge`] or
    /// [`ProtoError::BlobTooLarge`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(
            HEADER_LEN + self.json.len() + self.blob.len(),
        );
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// Write this frame to a synchronous [`Write`] stream and flush.
    ///
    /// # Errors
    ///
    /// Returns wire-limit or underlying I/O errors.
    pub fn write_to(
        &self,
        writer: &mut impl Write,
    ) -> Result<(), ProtoError> {
        let hdr = self.header()?.encode()?;
        writer.write_all(&hdr)?;
        writer.write_all(&self.json)?;
        if !self.blob.is_empty() {
            writer.write_all(&self.blob)?;
        }
        writer.flush()?;
        Ok(())
    }

    /// Read the next frame from a synchronous [`Read`] stream.
    ///
    /// Returns `Ok(None)` on a clean EOF at a frame boundary.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::InvalidHeader`],
    /// [`ProtoError::JsonTooLarge`], [`ProtoError::BlobTooLarge`],
    /// [`ProtoError::UnexpectedEof`], or [`ProtoError::Io`].
    pub fn read_from(
        reader: &mut impl Read,
    ) -> Result<Option<Self>, ProtoError> {
        let mut hdr_buf = [0u8; HEADER_LEN];
        let mut read = 0usize;
        while read < HEADER_LEN {
            match reader.read(&mut hdr_buf[read..]) {
                Ok(0) if read == 0 => return Ok(None),
                Ok(0) => return Err(ProtoError::UnexpectedEof),
                Ok(n) => read += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(e) => return Err(ProtoError::Io(e)),
            }
        }

        let header = FrameHeader::decode(&hdr_buf)?;
        let mut json = vec![0u8; header.json_len];
        read_exact_eof(reader, &mut json)?;
        let mut blob = vec![0u8; header.blob_len];
        read_exact_eof(reader, &mut blob)?;

        Ok(Some(Self {
            kind: header.kind,
            json,
            blob,
        }))
    }
}

fn read_exact_eof(
    reader: &mut impl Read,
    buf: &mut [u8],
) -> Result<(), ProtoError> {
    match reader.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            Err(ProtoError::UnexpectedEof)
        }
        Err(e) => Err(ProtoError::Io(e)),
    }
}

fn write_hex8(dst: &mut [u8], val: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut n = val as u32;
    for slot in dst.iter_mut().rev() {
        *slot = HEX[(n & 0x0f) as usize];
        n >>= 4;
    }
}

fn parse_hex8(src: &[u8]) -> Result<usize, ProtoError> {
    if src.len() != 8 {
        return Err(ProtoError::InvalidHeader);
    }
    let mut acc: u32 = 0;
    for &b in src {
        let nibble = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a' + 10),
            _ => return Err(ProtoError::InvalidHeader),
        };
        acc = (acc << 4) | nibble;
    }
    usize::try_from(acc).map_err(|_| ProtoError::InvalidHeader)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn header_round_trips_exact_18_bytes() -> Result<(), ProtoError> {
        let hdr = FrameHeader::new(FrameKind::Request, 0x1a, 0x00ff)?;
        let raw = hdr.encode()?;
        assert_eq!(&raw, b"0000001a000000ffq\n");
        let decoded = FrameHeader::decode(&raw)?;
        assert_eq!(decoded, hdr);
        Ok(())
    }

    #[test]
    fn header_rejects_uppercase_bad_kind_and_bad_lf() {
        assert!(matches!(
            FrameHeader::decode(b"0000000A00000000q\n"),
            Err(ProtoError::InvalidHeader)
        ));
        assert!(matches!(
            FrameHeader::decode(b"0000000a00000000z\n"),
            Err(ProtoError::InvalidHeader)
        ));
        assert!(matches!(
            FrameHeader::decode(b"0000000a00000000q\r"),
            Err(ProtoError::InvalidHeader)
        ));
    }

    #[test]
    fn header_rejects_hard_wire_limits() {
        // 4 MiB + 1 JSON
        assert!(matches!(
            FrameHeader::decode(b"0040000100000000r\n"),
            Err(ProtoError::JsonTooLarge(4_194_305))
        ));
        // 64 MiB + 1 blob
        assert!(matches!(
            FrameHeader::decode(b"0000000204000001r\n"),
            Err(ProtoError::BlobTooLarge(67_108_865))
        ));
        // Exact ceilings are allowed.
        assert!(FrameHeader::decode(b"0040000004000000r\n").is_ok());
    }

    #[test]
    fn raw_frame_preserves_arbitrary_binary_blob()
    -> Result<(), ProtoError> {
        let blob =
            vec![0x00, 0x80, 0xff, 0xe9, 0x0d, 0x0a, 0xc3, 0x28];
        let frame = RawFrame {
            kind: FrameKind::Response,
            json: br#"{"i":1,"r":{"ok":true}}"#.to_vec(),
            blob: blob.clone(),
        };
        let bytes = frame.to_bytes()?;
        let mut cursor = Cursor::new(bytes);
        let decoded = RawFrame::read_from(&mut cursor)?;
        assert_eq!(decoded, Some(frame));
        assert_eq!(RawFrame::read_from(&mut cursor)?, None);
        Ok(())
    }

    #[test]
    fn truncated_stream_returns_unexpected_eof() {
        let mut cursor = Cursor::new(b"0000000a00000000r\nabc");
        assert!(matches!(
            RawFrame::read_from(&mut cursor),
            Err(ProtoError::UnexpectedEof)
        ));
    }
}
