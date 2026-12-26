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

//! Zeroized secret containers and redacted credential handles.

use std::fmt;

use zeroize::Zeroizing;

/// Redacted placeholder emitted by [`SecretString`] and credential
/// debug formatters.
pub const REDACTED_VALUE: &str = "[REDACTED]";

/// Heap-allocated secret string zeroized automatically on drop.
///
/// Deliberately omits [`fmt::Display`] and `serde::Serialize` so
/// secret values cannot be formatted into logs or serialized into
/// SQLite `server.config` or IPC frames.
#[derive(Clone)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    /// Wrap `value` in a zeroizing secret container.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// Borrow the underlying secret slice for immediate transport
    /// authentication use.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// Return whether the secret string is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Return the byte length of the secret string.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_VALUE)
    }
}

/// Resolved username/password pair tagged with a cache generation.
///
/// The generation counter allows concurrent callers to invalidate a
/// stale entry on authentication failure without clobbering a newer
/// credential resolved by another task.
#[derive(Clone)]
pub struct Credentials {
    username: String,
    password: SecretString,
    generation: u64,
}

impl Credentials {
    /// Construct a new credential bundle for `generation`.
    #[must_use]
    pub fn new(
        username: impl Into<String>,
        password: SecretString,
        generation: u64,
    ) -> Self {
        Self {
            username: username.into(),
            password,
            generation,
        }
    }

    /// Return the resolved account username.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Return the zeroizing secret password handle.
    #[must_use]
    pub fn password(&self) -> &SecretString {
        &self.password
    }

    /// Return the monotonic cache generation of this credential.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &REDACTED_VALUE)
            .field("password", &REDACTED_VALUE)
            .field("generation", &self.generation)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_redacts_debug_output() {
        let secret = SecretString::new("top-secret-password");
        let dbg = format!("{secret:?}");
        assert_eq!(dbg, REDACTED_VALUE);
        assert!(!dbg.contains("top-secret"));
        assert_eq!(secret.expose(), "top-secret-password");
        assert_eq!(secret.len(), 19);
        assert!(!secret.is_empty());
    }

    #[test]
    fn credentials_debug_redacts_username_and_password() {
        let creds = Credentials::new(
            "alice-private",
            SecretString::new("s3cr3t"),
            7,
        );
        let dbg = format!("{creds:?}");
        assert!(!dbg.contains("alice-private"));
        assert!(!dbg.contains("s3cr3t"));
        assert!(dbg.contains("generation: 7"));
        assert_eq!(creds.username(), "alice-private");
        assert_eq!(creds.password().expose(), "s3cr3t");
        assert_eq!(creds.generation(), 7);
    }
}
