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

//! Zero-OpenSSL `rustls` TLS configuration helpers for NNTP.

use std::sync::Arc;

use rustls::crypto::{CryptoProvider, ring};
use rustls::version::{TLS12, TLS13};
use rustls::{ClientConfig, ProtocolVersion, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName};
use tokio_rustls::TlsConnector;

use crate::NntpError;

#[expect(
    deprecated,
    reason = "ring avoids cmake and aws-lc-sys in Nix sandboxes"
)]
fn ring_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// Build a [`TlsConnector`] using the `ring` crypto provider with
/// TLS 1.3 and TLS 1.2 enabled.
///
/// When `custom_roots` is `Some`, only those root certificates are
/// trusted (allowing offline sandbox tests without system CAs).
/// When `None`, system CA certificates are loaded via
/// `rustls-native-certs`.
///
/// # Errors
///
/// Returns [`NntpError::Tls`] if no trusted root certificates are
/// available or the `rustls` client builder fails.
pub(crate) fn build_tls_connector(
    custom_roots: Option<&[CertificateDer<'static>]>,
) -> Result<TlsConnector, NntpError> {
    let mut roots = RootCertStore::empty();
    if let Some(certs) = custom_roots {
        let (added, _) =
            roots.add_parsable_certificates(certs.iter().cloned());
        if added == 0 {
            return Err(NntpError::Tls(
                "custom TLS root store contains no valid certs"
                    .to_owned(),
            ));
        }
    } else {
        let loaded = rustls_native_certs::load_native_certs();
        let (added, _) =
            roots.add_parsable_certificates(loaded.certs);
        if added == 0 {
            return Err(NntpError::Tls(
                "no system CA root certificates available".to_owned(),
            ));
        }
    }

    let cfg =
        ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_protocol_versions(&[&TLS13, &TLS12])
            .map_err(|err| NntpError::Tls(err.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

/// Convert `host` into a `rustls` [`ServerName`] supporting both DNS
/// hostnames and IP literals.
///
/// # Errors
///
/// Returns [`NntpError::Tls`] if `host` is not a valid DNS name or
/// IP address.
pub(crate) fn server_name_for_host(
    host: &str,
) -> Result<ServerName<'static>, NntpError> {
    let clean = host.trim().trim_matches(['[', ']']).to_owned();
    ServerName::try_from(clean).map_err(|err| {
        NntpError::Tls(format!("invalid TLS server name: {err}"))
    })
}

/// Format a negotiated `rustls` protocol version as a short string.
#[must_use]
pub(crate) fn format_protocol_version(
    version: Option<ProtocolVersion>,
) -> Option<String> {
    match version {
        Some(ProtocolVersion::TLSv1_3) => Some("TLSv1.3".to_owned()),
        Some(ProtocolVersion::TLSv1_2) => Some("TLSv1.2".to_owned()),
        Some(other) => Some(format!("{other:?}")),
        None => None,
    }
}
