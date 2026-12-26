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

//! Layer-0 credential provider contract and pure lookup helpers.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use thiserror::Error;

use crate::secret::Credentials;

/// Boxed `Send` future used by [`CredentialSource`] methods.
pub type AuthFuture<'a, T> =
    Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors returned by credential resolution and validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthError {
    /// No credentials are configured for the named server.
    #[error("no credentials configured for server '{0}'")]
    NotConfigured(String),

    /// External credential helper or lookup failed.
    #[error("credential lookup failed: {0}")]
    ProviderFailed(String),

    /// Credential file permissions or path violated security rules.
    #[error("insecure credential source: {0}")]
    InsecureSource(String),

    /// External credential command exceeded its timeout.
    #[error("credential lookup timed out after {0}s")]
    Timeout(u64),

    /// Remote server rejected the supplied credentials.
    #[error("authentication failed for server '{0}'")]
    AuthenticationFailed(String),
}

/// Abstract asynchronous credential provider consumed by protocol
/// clients without depending on higher-layer sync or daemon crates.
pub trait CredentialSource: fmt::Debug + Send + Sync {
    /// Resolve credentials for `server`, reusing a cached entry when
    /// available.
    fn resolve<'a>(
        &'a self,
        server: &'a str,
    ) -> AuthFuture<'a, Result<Credentials, AuthError>>;

    /// Invalidate a cached entry for `server` if its generation still
    /// matches `failed_generation`.
    fn invalidate<'a>(
        &'a self,
        server: &'a str,
        failed_generation: u64,
    ) -> AuthFuture<'a, ()>;
}

/// Generate candidate relative entry suffixes for password-store
/// lookup following Emacs `auth-source-pass.el` precedence.
///
/// Domains are walked from full hostname toward parent domains while
/// keeping at least two labels so a bare TLD is never matched.
#[must_use]
pub fn pass_candidate_suffixes(
    host: &str,
    port: Option<u16>,
    username: Option<&str>,
) -> Vec<String> {
    let clean_host = host.trim().trim_end_matches('.');
    if clean_host.is_empty() {
        return Vec::new();
    }

    let mut domains = Vec::new();
    let labels: Vec<&str> = clean_host.split('.').collect();
    if labels.len() <= 2 {
        domains.push(clean_host.to_owned());
    } else {
        for start in 0..=(labels.len() - 2) {
            domains.push(labels[start..].join("."));
        }
    }

    let mut out = Vec::new();
    for domain in domains {
        if let Some(user) = username.filter(|u| !u.is_empty()) {
            if let Some(p) = port {
                out.push(format!("{user}@{domain}:{p}"));
                out.push(format!("{domain}:{p}/{user}"));
            }
            out.push(format!("{user}@{domain}"));
            out.push(format!("{domain}/{user}"));
        }
        if let Some(p) = port {
            out.push(format!("{domain}:{p}"));
        }
        out.push(domain);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_suffixes_follow_auth_source_pass_order() {
        let s = pass_candidate_suffixes(
            "news.example.org",
            Some(563),
            Some("alice"),
        );
        assert_eq!(
            s,
            vec![
                "alice@news.example.org:563",
                "news.example.org:563/alice",
                "alice@news.example.org",
                "news.example.org/alice",
                "news.example.org:563",
                "news.example.org",
                "alice@example.org:563",
                "example.org:563/alice",
                "alice@example.org",
                "example.org/alice",
                "example.org:563",
                "example.org",
            ]
        );
    }

    #[test]
    fn pass_suffixes_handle_missing_user_and_port() {
        let s = pass_candidate_suffixes("localhost", None, None);
        assert_eq!(s, vec!["localhost"]);
    }
}
