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

//! 64 KiB Zstd dictionary training, persistence, and SHA-256 checks.

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::PackError;

/// Default trained Zstd dictionary size (64 KiB, §1.4.2).
pub const DICT_SIZE_BYTES: usize = 64 * 1024;

/// Compute the 8-byte SHA-256 prefix stored in `.nnpk` file headers.
#[must_use]
pub fn sha256_prefix(bytes: &[u8]) -> [u8; 8] {
    let digest = Sha256::digest(bytes);
    let mut prefix = [0u8; 8];
    prefix.copy_from_slice(&digest[0..8]);
    prefix
}

/// Loaded or freshly trained Zstd dictionary for a packfile scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackDict {
    id: u32,
    scope: String,
    bytes: Vec<u8>,
    sha256_prefix: [u8; 8],
}

impl PackDict {
    /// Wrap raw dictionary bytes with an identifier and scope name.
    #[must_use]
    pub fn from_bytes(
        id: u32,
        scope: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Self {
        let prefix = sha256_prefix(&bytes);
        Self {
            id,
            scope: scope.into(),
            bytes,
            sha256_prefix: prefix,
        }
    }

    /// Train a Zstd dictionary (typically 64 KiB) from raw samples.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::DictTrain`] if `samples` are empty or
    /// Zstd dictionary training fails.
    pub fn train<S: AsRef<[u8]>>(
        id: u32,
        scope: impl Into<String>,
        samples: &[S],
        max_size: usize,
    ) -> Result<Self, PackError> {
        if samples.is_empty() {
            return Err(PackError::DictTrain(
                "cannot train dictionary from zero samples"
                    .to_owned(),
            ));
        }
        let dict_bytes = zstd::dict::from_samples(samples, max_size)
            .map_err(|e| PackError::DictTrain(e.to_string()))?;
        Ok(Self::from_bytes(id, scope, dict_bytes))
    }

    /// Load raw dictionary bytes from `path`.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::Io`] if reading `path` fails.
    pub fn load(
        id: u32,
        scope: impl Into<String>,
        path: &Path,
    ) -> Result<Self, PackError> {
        if path.as_os_str().is_empty() {
            return Err(PackError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "dictionary path cannot be empty",
            )));
        }
        let bytes = fs::read(path)?;
        Ok(Self::from_bytes(id, scope, bytes))
    }

    /// Persist raw dictionary bytes to `path` (creating parents).
    ///
    /// # Errors
    ///
    /// Returns [`PackError::Io`] if writing fails.
    pub fn save(&self, path: &Path) -> Result<(), PackError> {
        if path.as_os_str().is_empty() {
            return Err(PackError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "dictionary path cannot be empty",
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, &self.bytes)?;
        Ok(())
    }

    /// Return the dictionary identifier.
    #[must_use]
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Return the scope label (for example `"global"` or `"gmane"`).
    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Return the raw Zstd dictionary bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Return the first 8 bytes of SHA-256 of the dictionary bytes.
    #[must_use]
    pub const fn sha256_prefix(&self) -> [u8; 8] {
        self.sha256_prefix
    }

    /// Return the 8-byte SHA-256 prefix formatted as 16 lowercase
    /// hex digits.
    #[must_use]
    pub fn sha256_prefix_hex(&self) -> String {
        let mut out = String::with_capacity(16);
        for b in self.sha256_prefix {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    /// Verify that this dictionary matches `expected` SHA-256 prefix.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::DictMismatch`] if prefixes differ.
    pub const fn verify_prefix(
        &self,
        expected: [u8; 8],
    ) -> Result<(), PackError> {
        let mut i = 0;
        while i < 8 {
            if self.sha256_prefix[i] != expected[i] {
                return Err(PackError::DictMismatch {
                    expected,
                    actual: self.sha256_prefix,
                });
            }
            i += 1;
        }
        Ok(())
    }
}
