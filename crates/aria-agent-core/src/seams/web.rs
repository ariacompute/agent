//! Web seam: search + fetch only.
//!
//! dsh registers several providers (`web-search-deepseek`, `web-fetch-http`) on
//! one seam and lets `tool-web` keep the model-facing names stable. Same shape
//! here, plus a hard SSRF gate: no loopback, private, link-local or
//! single-label host ever reaches a provider ([`is_public_url`]).

use super::{SeamError, SeamResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebResult {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub snippet: String,
}

#[async_trait]
pub trait WebSeam: Send + Sync {
    async fn search(&self, query: &str, limit: usize) -> SeamResult<Vec<WebResult>>;
    /// Fetch a URL and return its body as text (already size-capped by the
    /// provider). Must reject non-public URLs.
    async fn fetch(&self, url: &str) -> SeamResult<String>;
}

/// Provider for deployments without network access: fail closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoWeb;

#[async_trait]
impl WebSeam for NoWeb {
    async fn search(&self, _query: &str, _limit: usize) -> SeamResult<Vec<WebResult>> {
        Err(SeamError::Unavailable(
            "no web provider is configured for this deployment".into(),
        ))
    }

    async fn fetch(&self, _url: &str) -> SeamResult<String> {
        Err(SeamError::Unavailable(
            "no web provider is configured for this deployment".into(),
        ))
    }
}

/// Maximum accepted response body for a fetch (1 MiB).
pub const MAX_FETCH_BYTES: usize = 1024 * 1024;

/// SSRF gate: allow only absolute `http(s)` URLs with a public, multi-label host.
///
/// Deliberately string-based (no DNS resolution): a provider must not be handed
/// an obviously internal target, and resolution-time rebinding is the provider's
/// own responsibility. What a string *denotes* is still resolved locally, because
/// a socket layer connects to the address, not to the spelling: IPv4-mapped and
/// IPv4-compatible IPv6 are folded to their IPv4 address, the one-to-four part
/// `inet_aton` forms (`127.1`, `0x7f.1`, `0177.0.0.1`, `2130706433`) are parsed,
/// and a trailing dot is dropped before any name or address test.
pub fn is_public_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    // Split an explicit port and IPv6 brackets.
    let (host, bracketed) = match authority.strip_prefix('[') {
        Some(stripped) => match stripped.split_once(']') {
            Some((h, _)) => (h, true),
            None => return false,
        },
        None => (authority.split(':').next().unwrap_or(""), false),
    };
    if host.is_empty() {
        return false;
    }
    let host = host.to_ascii_lowercase();
    // Brackets are IPv6-only in a URL, and a zone id (`%25eth0`) names a link,
    // not a host any public provider is allowed to reach.
    if bracketed && host.parse::<std::net::Ipv6Addr>().is_err() {
        return false;
    }
    if host.contains('%') {
        return false;
    }
    // `printer.local.` and `127.0.0.1.` are the same targets as their dotless
    // spellings: `getaddrinfo` ignores the root dot.
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return false;
    }
    if host.ends_with(".local") || host.ends_with(".internal") || host.ends_with(".home.arpa") {
        return false;
    }
    if let Some(ip) = host_ip(host) {
        return is_public_ip(ip);
    }
    // Require a dotted domain so `intranet`-style single labels are refused.
    if !host.contains('.') {
        return false;
    }
    // The last label of a public name carries letters. A numeric tail is either
    // an alternate IPv4 spelling the parser above could not reduce, or a name no
    // resolver can serve — neither is a public host.
    let tld = host.rsplit('.').next().unwrap_or("");
    tld.chars().any(char::is_alphabetic)
}

/// The address a host denotes, following `getaddrinfo` rather than
/// `IpAddr::from_str` alone.
fn host_ip(host: &str) -> Option<std::net::IpAddr> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    legacy_ipv4(host).map(std::net::IpAddr::V4)
}

/// `inet_aton`-compatible IPv4 parsing: one to four dot-separated parts, each
/// decimal, `0x` hex or leading-zero octal. The last part fills the remaining
/// bytes, so `127.1` is `127.0.0.1` and `1.2.65535` is `1.2.255.255`.
fn legacy_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut parsed = [0u64; 4];
    for (index, part) in parts.iter().enumerate() {
        parsed[index] = legacy_ipv4_part(part)?;
    }
    let tail_bytes = 4 - (parts.len() - 1);
    let tail = parsed[parts.len() - 1];
    if tail >= 1u64 << (8 * tail_bytes) {
        return None;
    }
    let mut value = 0u64;
    for part in &parsed[..parts.len() - 1] {
        if *part > 0xff {
            return None;
        }
        value = (value << 8) | part;
    }
    value = (value << (8 * tail_bytes)) | tail;
    Some(std::net::Ipv4Addr::from(value as u32))
}

/// One `inet_aton` component: decimal, `0x` hex or leading-zero octal. Signs and
/// empty components are not part of the grammar, so they fail here rather than
/// reaching a resolver that might read them differently.
fn legacy_ipv4_part(part: &str) -> Option<u64> {
    let (digits, radix) =
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_public_v4(v4),
        // `to_ipv4` folds both `::ffff:a.b.c.d` (mapped) and `::a.b.c.d`
        // (compatible, deprecated) — the two spellings a socket layer connects
        // as IPv4. `::1` therefore becomes `0.0.0.1` and is still refused.
        std::net::IpAddr::V6(v6) => match v6.to_ipv4() {
            Some(v4) => is_public_v4(v4),
            None => {
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local())
            }
        },
    }
}

fn is_public_v4(v4: std::net::Ipv4Addr) -> bool {
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_documentation()
        || v4.octets()[0] == 0
        || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_web_is_fail_closed() {
        let web = NoWeb;
        assert!(matches!(
            web.search("q", 3).await,
            Err(SeamError::Unavailable(_))
        ));
        assert!(matches!(
            web.fetch("https://example.com").await,
            Err(SeamError::Unavailable(_))
        ));
    }

    #[test]
    fn public_urls_are_allowed() {
        for url in [
            "https://example.com",
            "https://example.com/a?b=c#d",
            "http://sub.example.co.uk:8080/path",
            "https://93.184.216.34/x",
            "https://[2606:4700:4700::1111]/",
            // A root dot is the same public name, and a mapped IPv6 literal is
            // the same public address — normalisation must not become a blanket
            // denial.
            "https://example.com./",
            "https://93.184.216.34./",
            "https://1.1.1.1/",
            "https://[::ffff:8.8.8.8]/",
        ] {
            assert!(is_public_url(url), "{url} should be allowed");
        }
    }

    #[test]
    fn internal_targets_are_rejected() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com",
            "gopher://example.com",
            "https://localhost/admin",
            "https://foo.localhost/",
            "https://printer.local/",
            "https://svc.internal/",
            "https://127.0.0.1/",
            "https://10.1.2.3/",
            "https://172.16.0.1/",
            "https://192.168.1.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://0.0.0.0/",
            "https://[::1]/",
            "https://[fd00::1]/",
            "https://[fe80::1]/",
            "https://intranet/",
            "https://user:pass@example.com/",
            "https:///nohost",
            "https://[::1/nohost]",
            "https://:80/path",
            "https://0x7f.1/",
            "not-a-url",
            // Alternate IPv4 / IPv6 spellings a socket layer resolves to the
            // internal address the plain form is refused for.
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[::127.0.0.1]/",
            "http://127.1/",
            "http://10.1/",
            "http://127.0.0.1./",
            "http://localhost./",
            "http://printer.local./",
            "http://2130706433/",
            "http://0177.0.0.1/",
            "http://[example.com]/",
            "http://[::ffff:127.0.0.1%25eth0]/",
            "http://./",
            "http://ex%61mple.com/",
        ] {
            assert!(!is_public_url(url), "{url} should be rejected");
        }
    }

    #[test]
    fn legacy_ipv4_normalises_inet_aton_spellings() {
        use std::net::Ipv4Addr;

        for (host, expected) in [
            ("127.0.0.1", Ipv4Addr::new(127, 0, 0, 1)),
            ("127.1", Ipv4Addr::new(127, 0, 0, 1)),
            ("10.1", Ipv4Addr::new(10, 0, 0, 1)),
            ("0x7f.1", Ipv4Addr::new(127, 0, 0, 1)),
            ("0177.0.0.1", Ipv4Addr::new(127, 0, 0, 1)),
            ("1.2.65535", Ipv4Addr::new(1, 2, 255, 255)),
            ("8.8.8.8", Ipv4Addr::new(8, 8, 8, 8)),
            ("2130706433", Ipv4Addr::new(127, 0, 0, 1)),
        ] {
            assert_eq!(legacy_ipv4(host), Some(expected), "{host}");
        }
        for host in [
            "1.2.3.4.5",
            "1.2.65536",
            "1..2",
            "0x",
            "-1.2.3.4",
            "256.0.0.1",
        ] {
            assert_eq!(legacy_ipv4(host), None, "{host} must not parse");
        }
        assert_eq!(legacy_ipv4(""), None);
    }

    #[test]
    fn max_fetch_bytes_is_one_mib() {
        assert_eq!(MAX_FETCH_BYTES, 1024 * 1024);
    }
}
