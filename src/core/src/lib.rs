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

//! Core domain types, configuration schema, secret wrappers, and
//! pure XDG path resolution (L0, zero I/O).
//!
//! `nnus-core` sits at the bottom of the workspace DAG and never
//! depends on networking, SQLite, `tokio`, or `libc`.  All higher
//! layers share its strong identifier newtypes ([`Aid`], [`GroupId`],
//! [`ServerId`], [`Epoch`], [`PackId`], [`PackLoc`]), declarative
//! TOML configuration types ([`NnusConfig`], [`ServerConfig`],
//! [`AgentConfig`]), redacted [`SecretString`] credentials, and
//! strict XDG directory resolution ([`XdgPaths`], [`RuntimePaths`]).
//!
//! # Invariants
//!
//! - [`PackLoc`] packs `(pack_id << 32) | (offset >> 3)` with
//!   mandatory 8-byte alignment and rejects non-aligned offsets.
//! - [`SecretString`] zeroizes memory on drop, prints
//!   `"[REDACTED]"` in `Debug`, and omits `Display`/`Serialize`.
//! - [`XdgPaths`] never creates dotfiles in `$HOME` and never falls
//!   back to `/tmp` for runtime staging.
//!
//! # Examples
//!
//! ```
//! use nnus_core::{PackId, PackLoc};
//!
//! let pid = PackId::new(3)?;
//! let loc = PackLoc::new(pid, 64)?;
//! assert_eq!(loc.pack_id(), pid);
//! assert_eq!(loc.offset(), 64);
//! # Ok::<(), nnus_core::CoreError>(())
//! ```

pub mod auth;
pub mod config;
pub mod error;
pub mod ids;
pub mod pack;
pub mod secret;
pub mod time;
pub mod xdg;

pub use auth::{
    AuthError, AuthFuture, CredentialSource, pass_candidate_suffixes,
};
pub use config::{
    AgentCategoryConfig, AgentConfig, AgentFetchMode, AuthConfig,
    AuthMode, BackgroundAuthPolicy, BodyStorage, CommandOutputFormat,
    CompressMode, DEFAULT_ACTIVE_TTL_SECS, DEFAULT_AGENT_CATEGORY,
    DEFAULT_AGENT_RECENT_COUNT, DEFAULT_AUTH_TIMEOUT_SECS,
    DEFAULT_DESCRIPTION_TTL_SECS, DEFAULT_EXPIRABLE_WAIT_DAYS,
    DEFAULT_EXPIRE_READ_DAYS, DEFAULT_EXPIRE_UNREAD_DAYS,
    DEFAULT_FEED_INTERVAL_SECS, DEFAULT_IDLE_TIMEOUT_SECS,
    DEFAULT_IMAP_IDLE_RENEW_SECS, DEFAULT_IO_TIMEOUT_SECS,
    DEFAULT_LOCAL_MAX_CONNS, DEFAULT_OVERVIEW_DEPTH,
    DEFAULT_REMOTE_MAX_CONNS, FeedConfig, GeneralConfig,
    MAX_AUTH_TIMEOUT_SECS, MAX_FEED_BACKOFF_SECS,
    MAX_IMAP_IDLE_RENEW_SECS, MAX_SERVER_CONNS,
    MIN_REMOTE_FEED_INTERVAL_SECS, MailExpiryAction,
    MaildirDeleteMode, MaildirLayout, NnusConfig, RedactedAuthConfig,
    RedactedServerConfig, RefreshPolicy, ServerConfig, ServerKind,
    TlsMode, is_disallowed_tmp_path, is_loopback_host,
    validate_category_name, validate_server_name,
};
pub use error::CoreError;
pub use ids::{Aid, Epoch, GroupId, PackId, PackLoc, ServerId};
pub use pack::{
    OpenPackRepairOutcome, OpenPackRepairRequest, PackRepairer,
};
pub use secret::{Credentials, REDACTED_VALUE, SecretString};
pub use time::now_unix_secs;
pub use xdg::{
    RuntimePaths, XdgPaths, expand_tilde_path, expand_tilde_path_with,
};

/// Package name.
pub const PACKAGE_NAME: &str = "nnus";

/// Package version.
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Soft byte threshold above which payloads use `stage/` when
/// available.
pub const STAGE_BYPASS_THRESHOLD: usize = 32 * 1024;

/// Hard wire limit for IPC JSON headers (4 MiB).
pub const WIRE_MAX_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Hard wire limit for IPC binary payloads (64 MiB).
pub const WIRE_MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_metadata_is_non_empty() {
        assert_eq!(PACKAGE_NAME, "nnus");
        assert!(!PACKAGE_VERSION.is_empty());
    }
}
