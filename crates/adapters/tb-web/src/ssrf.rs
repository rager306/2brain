//! Exhaustive SSRF IP allowlist/denylist, URL validator, and strict RFC 3986 percent-encoder.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use http::Uri;
use http::uri::Scheme;
use tb_app::ResearchPortError;

/// Hard upper bound on any fetched web response body (`2 MiB`).
pub const MAX_FETCH_BYTES: usize = 2 * 1024 * 1024;

/// Validated outbound fetch or search endpoint with host/port/path cleanly separated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedUrl {
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
    pub canonical_url: String,
    pub(crate) plain_http_test: bool,
}

/// Return `true` ONLY for globally routable public unicast IP addresses.
///
/// - IPv4: rejects all IANA special-use, loopback, private, CGNAT, link-local/IMDS, documentation,
///   benchmark, multicast, and reserved ranges.
/// - IPv6: strictly allowlists `2000::/3` (Global Unicast) minus IANA special-use sub-blocks,
///   automatically blocking `::`, `::1`, `::/96`, `::ffff:0:0/96`, `::ffff:0:0:0/96`,
///   `64:ff9b::/96`, `64:ff9b:1::/48`, `100::/64`, `fc00::/7`, `fe80::/10`, `fec0::/10`, `ff00::/8`.
#[must_use]
pub fn is_globally_routable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_globally_routable_v4(v4),
        IpAddr::V6(v6) => is_globally_routable_v6(v6),
    }
}

/// IANA IPv4 special-use / non-public `(network, netmask)` pairs in host byte order.
const BLOCKED_V4_CIDRS: &[(u32, u32)] = &[
    (0x0000_0000, 0xFF00_0000), // 0.0.0.0/8
    (0x0A00_0000, 0xFF00_0000), // 10.0.0.0/8
    (0x6440_0000, 0xFFC0_0000), // 100.64.0.0/10 (CGNAT)
    (0x7F00_0000, 0xFF00_0000), // 127.0.0.0/8 (loopback)
    (0xA9FE_0000, 0xFFFF_0000), // 169.254.0.0/16 (link-local / IMDS)
    (0xAC10_0000, 0xFFF0_0000), // 172.16.0.0/12
    (0xC000_0000, 0xFFFF_FF00), // 192.0.0.0/24
    (0xC000_0200, 0xFFFF_FF00), // 192.0.2.0/24 (TEST-NET-1)
    (0xC058_6300, 0xFFFF_FF00), // 192.88.99.0/24 (6to4 relay)
    (0xC0A8_0000, 0xFFFF_0000), // 192.168.0.0/16
    (0xC612_0000, 0xFFFE_0000), // 198.18.0.0/15 (benchmarking)
    (0xC633_6400, 0xFFFF_FF00), // 198.51.100.0/24 (TEST-NET-2)
    (0xCB00_7100, 0xFFFF_FF00), // 203.0.113.0/24 (TEST-NET-3)
    (0xE000_0000, 0xE000_0000), // 224.0.0.0/3 (multicast + reserved + broadcast)
];

/// IANA IPv6 special-use sub-blocks carved out of Global Unicast `2000::/3`:
/// `(seg0, seg1_mask, seg1_expected)`.
const BLOCKED_V6_SPECIAL: &[(u16, u16, u16)] = &[
    (0x2001, 0xFE00, 0x0000), // 2001::/23 (IETF protocol assignments / Teredo / benchmarking)
    (0x2001, 0xFFFF, 0x0DB8), // 2001:db8::/32 (documentation)
    (0x2002, 0x0000, 0x0000), // 2002::/16 (6to4)
    (0x3FFF, 0xF000, 0x0000), // 3fff::/20 (documentation)
    (0x5F00, 0x0000, 0x0000), // 5f00::/16 (SRv6)
];

fn is_globally_routable_v4(ip: Ipv4Addr) -> bool {
    let bits = u32::from(ip);
    !BLOCKED_V4_CIDRS
        .iter()
        .any(|&(net, mask)| (bits & mask) == net)
}

fn is_globally_routable_v6(ip: Ipv6Addr) -> bool {
    let [s0, s1, ..] = ip.segments();
    // Strictly allowlist Global Unicast 2000::/3 minus IANA special-use sub-blocks.
    if (s0 & 0xE000) != 0x2000 {
        return false;
    }
    !BLOCKED_V6_SPECIAL
        .iter()
        .any(|&(p0, m1, v1)| s0 == p0 && (s1 & m1) == v1)
}

struct RawUrlInput<'a> {
    raw: &'a str,
    allow_test_http: bool,
    strip_trailing_slash: bool,
}

/// Validate an untrusted external fetch URL (HTTPS port `443` only, no userinfo/zone IDs, public IP).
pub fn validate_fetch_url(raw: &str) -> Result<ValidatedUrl, ResearchPortError> {
    parse_validated_url(RawUrlInput {
        raw,
        allow_test_http: false,
        strip_trailing_slash: false,
    })
}

/// Validate an operator-configured HTTPS search endpoint base URL (rejects `@`, `?`, `#`, non-443).
pub fn validate_search_endpoint(raw: &str) -> Result<ValidatedUrl, ResearchPortError> {
    if raw.contains('?') || raw.contains('#') {
        return Err(ResearchPortError::PolicyViolation(
            "search endpoint must not contain query '?' or fragment '#'".to_owned(),
        ));
    }
    parse_validated_url(RawUrlInput {
        raw,
        allow_test_http: false,
        strip_trailing_slash: true,
    })
}

#[cfg(test)]
pub(crate) fn validate_test_loopback_url(raw: &str) -> Result<ValidatedUrl, ResearchPortError> {
    parse_validated_url(RawUrlInput {
        raw,
        allow_test_http: true,
        strip_trailing_slash: false,
    })
}

fn parse_uri_with_scheme(input: RawUrlInput<'_>) -> Result<(Uri, bool), ResearchPortError> {
    let trimmed = input.raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(ResearchPortError::PolicyViolation(
            "URL must be 1..=2048 non-empty bytes".to_owned(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ResearchPortError::PolicyViolation(
            "URL contains whitespace or control characters".to_owned(),
        ));
    }
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let uri: Uri = no_frag
        .parse()
        .map_err(|e| ResearchPortError::PolicyViolation(format!("invalid URL: {e}")))?;
    let scheme = uri
        .scheme()
        .ok_or_else(|| ResearchPortError::PolicyViolation("URL missing scheme".to_owned()))?;
    let is_https = *scheme == Scheme::HTTPS;
    let is_test_http = input.allow_test_http && *scheme == Scheme::HTTP;
    if !is_https && !is_test_http {
        return Err(ResearchPortError::SsrfBlocked(format!(
            "URL scheme must be https:// (got '{scheme}')"
        )));
    }
    Ok((uri, is_https))
}

fn resolve_validated_port(
    auth: &http::uri::Authority,
    is_https: bool,
) -> Result<u16, ResearchPortError> {
    match auth.port_u16() {
        Some(p) if is_https && p != 443 => Err(ResearchPortError::SsrfBlocked(format!(
            "non-443 HTTPS port '{p}' is forbidden for untrusted fetch"
        ))),
        Some(p) => Ok(p),
        None if is_https => Ok(443),
        None => Ok(80),
    }
}

fn parse_validated_url(input: RawUrlInput<'_>) -> Result<ValidatedUrl, ResearchPortError> {
    let strip_trailing_slash = input.strip_trailing_slash;
    let (uri, is_https) = parse_uri_with_scheme(input)?;
    let auth = uri
        .authority()
        .ok_or_else(|| ResearchPortError::PolicyViolation("URL missing host".to_owned()))?;
    if auth.as_str().contains('@') {
        return Err(ResearchPortError::SsrfBlocked(
            "URL userinfo '@' is forbidden".to_owned(),
        ));
    }
    let raw_host = auth.host();
    if raw_host.is_empty() || raw_host.contains('%') {
        return Err(ResearchPortError::SsrfBlocked(
            "URL host is empty or contains forbidden zone ID '%'".to_owned(),
        ));
    }
    let port = resolve_validated_port(auth, is_https)?;
    let host_unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    validate_host_literal(host_unbracketed, !is_https)?;

    let pq = uri
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned());
    let path_and_query = if strip_trailing_slash {
        pq.trim_end_matches('/').to_owned()
    } else {
        pq
    };
    let host_lower = host_unbracketed.to_ascii_lowercase();
    let authority_host = if host_lower.contains(':') {
        format!("[{host_lower}]")
    } else {
        host_lower.clone()
    };
    let canonical_url = if is_https {
        format!("https://{authority_host}{path_and_query}")
    } else {
        format!("http://{authority_host}:{port}{path_and_query}")
    };
    Ok(ValidatedUrl {
        host: host_lower,
        port,
        path_and_query,
        canonical_url,
        plain_http_test: !is_https,
    })
}

fn validate_host_literal(host: &str, allow_test_loopback: bool) -> Result<(), ResearchPortError> {
    let norm = host.trim_end_matches('.');
    let is_localhost =
        norm.eq_ignore_ascii_case("localhost") || norm.to_ascii_lowercase().ends_with(".localhost");
    if is_localhost && !allow_test_loopback {
        return Err(ResearchPortError::SsrfBlocked(
            "localhost host is forbidden".to_owned(),
        ));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if allow_test_loopback && ip.is_loopback() {
            return Ok(());
        }
        if !is_globally_routable_ip(ip) {
            return Err(ResearchPortError::SsrfBlocked(format!(
                "non-public IP '{ip}' is blocked by SSRF policy"
            )));
        }
    }
    Ok(())
}

/// Strict RFC 3986 percent-encoding for query parameter values (prevents `&`/`#` parameter pollution).
#[must_use]
pub fn percent_encode_rfc3986(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
