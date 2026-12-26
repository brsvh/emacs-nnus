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

//! 8-bit `message.mime_class` bitmask definitions and detection.

use serde::{Deserialize, Serialize};

/// 8-bit classification bitmask matching SQLite `message.mime_class`
/// and Tantivy multi-value `mclass` (§3.3 / §3.5).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct MimeClass(u32);

impl MimeClass {
    /// Bit 0: `multipart/*` container present.
    pub const MULTIPART: u32 = 1 << 0;
    /// Bit 1: `text/html` part present.
    pub const HTML: u32 = 1 << 1;
    /// Bit 2: non-inline attachment present.
    pub const ATTACHMENT: u32 = 1 << 2;
    /// Bit 3: `multipart/signed` or inline PGP signed message.
    pub const SIGNED: u32 = 1 << 3;
    /// Bit 4: `multipart/encrypted`, `pkcs7-mime`, or inline PGP.
    pub const ENCRYPTED: u32 = 1 << 4;
    /// Bit 5: unified or git diff patch detected.
    pub const PATCH: u32 = 1 << 5;
    /// Bit 6: non-UTF-8/ASCII charset or invalid raw 8-bit UTF-8.
    pub const NON_UTF8: u32 = 1 << 6;
    /// Bit 7: inline binary encoding (`yEnc` or `uuencode`).
    pub const BINARY: u32 = 1 << 7;

    /// Construct an empty [`MimeClass`].
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Construct from a raw bitmask (masked to bits `0..=7`).
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits & 0xFF)
    }

    /// Return the raw `u32` bitmask.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Return the bitmask as `i64` for SQLite `message.mime_class`.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0 as i64
    }

    /// Set one or more flag bits.
    pub fn insert(&mut self, bit: u32) {
        self.0 |= bit & 0xFF;
    }

    /// Return `true` if all bits in `bit` are set.
    #[must_use]
    pub const fn contains(self, bit: u32) -> bool {
        (self.0 & bit) == bit
    }

    /// Return the list of set bit indices (`0..=7`), used for
    /// Tantivy multi-value `mclass` indexing.
    #[must_use]
    pub fn bit_positions(self) -> Vec<u8> {
        let mut out = Vec::new();
        for b in 0..8u8 {
            if (self.0 & (1u32 << b)) != 0 {
                out.push(b);
            }
        }
        out
    }
}

/// Detect unified or git patch content inside decoded text.
#[must_use]
pub fn has_patch_lines(text: &str) -> bool {
    let mut saw_minus = false;
    let mut saw_plus = false;
    for line in text.split('\n') {
        if line.starts_with("diff --git ") {
            return true;
        }
        if line.starts_with("--- ") {
            saw_minus = true;
            saw_plus = false;
        } else if saw_minus && line.starts_with("+++ ") {
            saw_plus = true;
        } else if (saw_plus && line.starts_with("@@ "))
            || (line.starts_with("@@ -") && line.contains(" @@"))
        {
            return true;
        }
    }
    false
}

/// Detect inline OpenPGP clearsigned headers.
#[must_use]
pub fn has_inline_pgp_signed(text: &str) -> bool {
    text.split('\n')
        .any(|l| l.trim_end() == "-----BEGIN PGP SIGNED MESSAGE-----")
}

/// Detect inline OpenPGP encrypted message blocks.
#[must_use]
pub fn has_inline_pgp_encrypted(text: &str) -> bool {
    text.split('\n')
        .any(|l| l.trim_end() == "-----BEGIN PGP MESSAGE-----")
}

/// Detect anchored `yEnc` (`=ybegin `..`=yend`) or `uuencode`
/// (`begin 644 name`..`end`) inline binary payloads in `O(N)` time.
#[must_use]
pub fn has_binary_encoding(text: &str) -> bool {
    let lines: Vec<&str> = text.split('\n').collect();
    let last_yend =
        lines.iter().rposition(|l| l.starts_with("=yend"));
    let last_uu_end =
        lines.iter().rposition(|l| l.trim_end() == "end");
    if last_yend.is_none() && last_uu_end.is_none() {
        return false;
    }
    for (idx, &line) in lines.iter().enumerate() {
        if line.starts_with("=ybegin ")
            && last_yend.is_some_and(|e| e > idx)
        {
            return true;
        }
        if last_uu_end.is_some_and(|e| e > idx)
            && let Some(rest) = line.strip_prefix("begin ")
        {
            let bytes = rest.as_bytes();
            if bytes.len() >= 5
                && bytes[0].is_ascii_digit()
                && bytes[1].is_ascii_digit()
                && bytes[2].is_ascii_digit()
                && bytes[3] == b' '
                && !rest[4..].trim().is_empty()
                && bytes[0] <= b'7'
                && bytes[1] <= b'7'
                && bytes[2] <= b'7'
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_patches_yenc_uuencode_and_inline_pgp() {
        assert!(has_patch_lines(
            "diff --git a/foo.c b/foo.c\n@@ -1 +1 @@\n-a\n+b\n"
        ));
        assert!(has_patch_lines(
            "--- a/foo.c\n+++ b/foo.c\n@@ -1,2 +1,2 @@\n-x\n+y\n"
        ));
        assert!(!has_patch_lines("normal prose without diffs\n"));
        assert!(has_binary_encoding(concat!(
            "=ybegin line=128 size=1234 name=test.bin\n",
            "data\n=yend size=1234\n"
        )));
        assert!(!has_binary_encoding(
            "=ybegin line=128 size=1234 name=test.bin\njust prose\n"
        ));
        assert!(has_binary_encoding(
            "begin 644 archive.tar.gz\nM0123\nend\n"
        ));
        assert!(!has_binary_encoding(
            "begin 644 archive.tar.gz\nprose without close\n"
        ));
        assert!(!has_binary_encoding("begin the discussion now\n"));
        assert!(has_inline_pgp_signed(
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n"
        ));
        assert!(has_inline_pgp_encrypted(
            "-----BEGIN PGP MESSAGE-----\n..."
        ));
    }
}
