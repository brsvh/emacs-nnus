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

//! SSRF-hardened feed source classification and DNS/IP validation.
//!
//! # Invariants
//!
//! - `file://` URLs and filesystem paths are accepted **only** when
//!   [`FetchOrigin::UserExplicit`] is set; HTTP redirects and HTML
//!   `<link rel="alternate">` auto-discovery are forbidden from
//!   referencing local files or non-HTTP schemes.
//! - Every resolved IP address for an `http(s)://` host is validated
//!   before TCP connect, and callers connect directly to the
//!   validated [`SocketAddr`] set so DNS rebinding cannot bypass
//!   the check.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use nnus_core::expand_tilde_path;
use tokio::net::lookup_host;
use url::Url;

use crate::FeedError;

/// Provenance of a feed URL being fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOrigin {
    /// Explicitly supplied by the user (`[[feeds]]`, CLI, or `G R`).
    UserExplicit,
    /// Target of an HTTP `30x` `Location` redirect header.
    Redirect,
    /// Target of an HTML `<link rel="alternate">` discovery tag.
    AutoDiscovery,
}

/// Network address filtering policy for outbound feed requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsrfPolicy {
    /// Whether loopback addresses (`127.0.0.0/8`, `::1`) are allowed.
    ///
    /// Always `false` in production; enabled only for local mock
    /// servers in automated tests.
    pub allow_loopback: bool,
}

impl SsrfPolicy {
    /// Strict production policy blocking loopback, private,
    /// link-local, CGNAT, ULA, multicast, and reserved ranges.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            allow_loopback: false,
        }
    }

    /// Test-only policy permitting loopback mock servers while still
    /// blocking RFC 1918, link-local, CGNAT, and non-HTTP schemes.
    #[must_use]
    pub const fn allow_loopback_for_tests() -> Self {
        Self {
            allow_loopback: true,
        }
    }
}

/// Validated, classified feed source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedSource {
    /// Remote `http://` or `https://` URL.
    Http(Url),
    /// User-explicit local filesystem path.
    LocalFile(PathBuf),
}

/// Parse and classify a feed URL or local path under `origin`.
///
/// # Errors
///
/// Returns [`FeedError::InvalidSource`] for malformed inputs or
/// [`FeedError::SsrfBlocked`] when a redirect or HTML discovery
/// attempts to leave `http://`/`https://` (for example `file://`).
pub fn parse_feed_source(
    raw: &str,
    origin: FetchOrigin,
) -> Result<FeedSource, FeedError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(FeedError::InvalidSource(
            "feed source is empty or contains control characters"
                .to_owned(),
        ));
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed == "~"
    {
        if origin != FetchOrigin::UserExplicit {
            return Err(FeedError::SsrfBlocked(format!(
                concat!("local path '{0}' is not allowed for {1:?}"),
                trimmed, origin
            )));
        }
        let path = expand_tilde_path(trimmed).map_err(|err| {
            FeedError::InvalidSource(err.to_string())
        })?;
        return Ok(FeedSource::LocalFile(path));
    }

    let url = Url::parse(trimmed).map_err(|err| {
        FeedError::InvalidSource(format!(
            "invalid URL '{trimmed}': {err}"
        ))
    })?;
    match url.scheme() {
        "http" | "https" => {
            if url.host_str().is_none() {
                return Err(FeedError::InvalidSource(format!(
                    "URL '{trimmed}' is missing a host"
                )));
            }
            Ok(FeedSource::Http(url))
        }
        "file" => {
            if origin != FetchOrigin::UserExplicit {
                return Err(FeedError::SsrfBlocked(format!(
                    concat!(
                        "file:// target '{0}' is forbidden for {1:?}"
                    ),
                    trimmed, origin
                )));
            }
            if let Some(host) = url.host_str()
                && !host.is_empty()
                && !host.eq_ignore_ascii_case("localhost")
            {
                return Err(FeedError::SsrfBlocked(format!(
                    "remote file:// host '{host}' is forbidden"
                )));
            }
            let path = url.to_file_path().map_err(|()| {
                FeedError::InvalidSource(format!(
                    "cannot convert '{trimmed}' to a local path"
                ))
            })?;
            Ok(FeedSource::LocalFile(path))
        }
        scheme => Err(FeedError::SsrfBlocked(format!(
            "scheme '{scheme}://' is not allowed"
        ))),
    }
}

/// Return `true` when `ip` is globally routable (not loopback,
/// private, link-local, CGNAT, ULA, multicast, or reserved).
#[must_use]
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            is_public_v6(v6)
        }
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    if v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_documentation()
    {
        return false;
    }
    let [a, b, c, _] = v4.octets();
    // 0.0.0.0/8 ("this network")
    if a == 0 {
        return false;
    }
    // 100.64.0.0/10 (Carrier-Grade NAT, RFC 6598)
    if a == 100 && (b & 0xc0) == 64 {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments)
    if a == 192 && b == 0 && c == 0 {
        return false;
    }
    // 192.88.99.0/24 (deprecated 6to4 relay anycast, RFC 7526)
    if a == 192 && b == 88 && c == 99 {
        return false;
    }
    // 198.18.0.0/15 (benchmarking, RFC 2544)
    if a == 198 && (b & 0xfe) == 18 {
        return false;
    }
    // 240.0.0.0/4 (reserved for future use)
    if a >= 240 {
        return false;
    }
    true
}

fn is_public_v6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || v6.is_unique_local()
        || v6.is_unicast_link_local()
    {
        return false;
    }
    let seg = v6.segments();
    // Deprecated site-local fec0::/10 (RFC 3879)
    if (seg[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // IPv4-compatible ::/96 (RFC 4291)
    if seg[0..6] == [0; 6] {
        return false;
    }
    // IPv4-translated ::ffff:0:0:0/96 (RFC 2765)
    if seg[0..4] == [0; 4] && seg[4] == 0xffff && seg[5] == 0 {
        return false;
    }
    // Discard-only 100::/64 (RFC 6666)
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return false;
    }
    // Teredo tunneling 2001:0000::/32 (RFC 4380)
    if seg[0] == 0x2001 && seg[1] == 0x0000 {
        return false;
    }
    // Benchmarking 2001:0002::/48 (RFC 5180)
    if seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0 {
        return false;
    }
    // ORCHID 2001:10::/28 (RFC 4843) and ORCHIDv2 2001:20::/28
    // (RFC 7343)
    if seg[0] == 0x2001
        && ((seg[1] & 0xfff0) == 0x0010
            || (seg[1] & 0xfff0) == 0x0020)
    {
        return false;
    }
    // Documentation 2001:db8::/32 (RFC 3849)
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    // Deprecated 6to4 2002::/16 (RFC 3056 / RFC 7526): embeds an
    // arbitrary IPv4 address in segments 1..=2.
    if seg[0] == 0x2002 {
        return false;
    }
    // SRv6 SID prefix 5f00::/16 (RFC 9602)
    if seg[0] == 0x5f00 {
        return false;
    }
    // Well-known NAT64 prefix 64:ff9b::/96 (RFC 6052): check
    // embedded IPv4 address.
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0; 4] {
        let embedded = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return is_public_v4(embedded);
    }
    // Local-use NAT64 prefix 64:ff9b:1::/48 (RFC 8215)
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
        return false;
    }
    true
}

/// Validate a single resolved IP address against `policy`.
///
/// # Errors
///
/// Returns [`FeedError::SsrfBlocked`] when `ip` is disallowed.
pub fn validate_ip(
    ip: IpAddr,
    policy: SsrfPolicy,
) -> Result<(), FeedError> {
    if is_public_ip(ip) {
        return Ok(());
    }
    if policy.allow_loopback && is_loopback_ip(ip) {
        return Ok(());
    }
    Err(FeedError::SsrfBlocked(format!(
        "address {ip} is not publicly routable"
    )))
}

/// Resolve `url`'s host via system DNS and validate **every**
/// returned socket address against `policy`.
///
/// Returns `(host_name, validated_socket_addrs)` so the caller can
/// connect directly to the validated addresses while passing
/// `host_name` for HTTP `Host` and TLS SNI.
///
/// # Errors
///
/// Returns [`FeedError::InvalidSource`], [`FeedError::Io`], or
/// [`FeedError::SsrfBlocked`] if resolution fails or any returned
/// address violates `policy`.
///
/// # Cancellation
///
/// Dropping the returned future aborts awaiting the DNS lookup with
/// no state mutation or resource leak.
pub async fn resolve_and_validate_addrs(
    url: &Url,
    policy: SsrfPolicy,
) -> Result<(String, Vec<SocketAddr>), FeedError> {
    let raw_host = url.host_str().ok_or_else(|| {
        FeedError::InvalidSource(format!(
            "URL '{}' has no host",
            url.as_str()
        ))
    })?;
    let host = raw_host.trim_matches(['[', ']']).to_owned();
    let port = url.port_or_known_default().ok_or_else(|| {
        FeedError::InvalidSource(format!(
            "URL '{}' has no known port",
            url.as_str()
        ))
    })?;

    if let Ok(ip) = host.parse::<IpAddr>() {
        validate_ip(ip, policy)?;
        return Ok((host, vec![SocketAddr::new(ip, port)]));
    }

    let resolved: Vec<SocketAddr> =
        lookup_host((host.as_str(), port))
            .await
            .map_err(FeedError::Io)?
            .collect();
    if resolved.is_empty() {
        return Err(FeedError::Http(format!(
            "DNS returned no addresses for '{host}'"
        )));
    }
    for addr in &resolved {
        validate_ip(addr.ip(), policy)?;
    }
    Ok((host, resolved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_loopback_cgnat_ula_and_mapped_ips() {
        let blocked = [
            "127.0.0.1",
            "127.0.0.2",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.5",
            "::ffff:169.254.169.254",
            "::ffff:0:127.0.0.1",
            "::ffff:0:10.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "2002:7f00:0001::1",
            "2002:a9fe:a9fe::1",
            "2002:0a00:0001::1",
            "fec0::1",
            "feff::1",
            "2001:0000::1",
            "2001:0002::1",
            "2001:0010::1",
            "2001:0020::1",
            "5f00::1",
            "192.88.99.1",
        ];
        for s in blocked {
            let ip: IpAddr =
                s.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert!(!is_public_ip(ip), "expected {s} to be blocked");
            assert!(
                validate_ip(ip, SsrfPolicy::strict()).is_err(),
                "expected strict policy to reject {s}"
            );
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700::1111",
        ];
        for s in allowed {
            let ip: IpAddr = s
                .parse()
                .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            assert!(is_public_ip(ip), "expected {s} to be public");
            assert!(validate_ip(ip, SsrfPolicy::strict()).is_ok());
        }

        // Loopback test policy allows 127.0.0.1 & ::1 but still
        // rejects RFC 1918 and link-local metadata endpoints.
        assert!(
            validate_ip(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                SsrfPolicy::allow_loopback_for_tests(),
            )
            .is_ok()
        );
        assert!(
            validate_ip(
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                SsrfPolicy::allow_loopback_for_tests(),
            )
            .is_err()
        );
    }

    #[test]
    fn restricts_file_urls_to_user_explicit_origin() {
        assert!(matches!(
            parse_feed_source(
                "file:///tmp/feed.xml",
                FetchOrigin::UserExplicit
            ),
            Ok(FeedSource::LocalFile(_))
        ));
        assert!(matches!(
            parse_feed_source(
                "/var/local/feed.xml",
                FetchOrigin::UserExplicit
            ),
            Ok(FeedSource::LocalFile(_))
        ));
        assert!(matches!(
            parse_feed_source(
                "file:///etc/passwd",
                FetchOrigin::Redirect
            ),
            Err(FeedError::SsrfBlocked(_))
        ));
        assert!(matches!(
            parse_feed_source(
                "file:///etc/passwd",
                FetchOrigin::AutoDiscovery
            ),
            Err(FeedError::SsrfBlocked(_))
        ));
        assert!(matches!(
            parse_feed_source(
                "gopher://127.0.0.1:70/",
                FetchOrigin::UserExplicit
            ),
            Err(FeedError::SsrfBlocked(_))
        ));
    }
}
