//! Extract a client IP key from request headers.
//!
//! Rate limiters and the admin lockout key on the caller's IP, taken from
//! `X-Forwarded-For`. Each proxy in front of us appends the address it saw to
//! the right of that header, while anything to the left came from the client
//! and can be forged. So the trustworthy entry is counted from the right:
//! with one proxy (the default) it is the last entry.
//!
//! - `CLIENT_IP_HEADER` overrides the header name (default `x-forwarded-for`),
//!   e.g. for a proxy that sets a single-value `True-Client-IP`.
//! - `CLIENT_IP_TRUSTED_PROXIES` is how many proxies append to the header
//!   (default 1). Set it to 2 if two layers each add an entry.

use std::net::IpAddr;
use std::sync::OnceLock;

use axum::http::HeaderMap;

static CLIENT_IP_HEADER: OnceLock<String> = OnceLock::new();
static TRUSTED_PROXIES: OnceLock<usize> = OnceLock::new();

fn header_name() -> &'static str {
    CLIENT_IP_HEADER.get_or_init(|| {
        std::env::var("CLIENT_IP_HEADER")
            .unwrap_or_else(|_| "x-forwarded-for".to_string())
            .to_lowercase()
    })
}

fn trusted_proxies() -> usize {
    *TRUSTED_PROXIES.get_or_init(|| {
        std::env::var("CLIENT_IP_TRUSTED_PROXIES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1)
            .max(1)
    })
}

/// The entry `trusted_proxies` places from the right of a comma-separated
/// forwarded-for value. Falls back to the leftmost entry when the header has
/// fewer entries than expected.
fn pick_hop(value: &str, trusted_proxies: usize) -> Option<&str> {
    let hops: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .collect();
    let index = hops.len().saturating_sub(trusted_proxies.max(1));
    hops.get(index).copied()
}

/// Group an address so one host cannot mint a new key per address. IPv4 stays
/// as written. IPv6 is grouped by its /64, which is the block an end host is
/// normally assigned. Unparseable values are kept as written.
fn bucket_key(ip: &str) -> String {
    let Ok(addr) = ip.parse::<IpAddr>() else {
        return ip.to_string();
    };
    let v6 = match addr {
        IpAddr::V4(v4) => return v4.to_string(),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
    };
    match v6 {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", seg[0], seg[1], seg[2], seg[3])
        }
    }
}

/// Return a stable string key representing the requesting client.
///
/// Falls back to `"unknown"` when the header is absent or empty so all
/// header-less requests share a single bucket.
pub fn client_key(headers: &HeaderMap) -> String {
    trusted_hop(headers)
        .map(bucket_key)
        .unwrap_or_else(|| "unknown".to_string())
}

/// The caller's address, with IPv4-mapped IPv6 unwrapped to IPv4.
pub fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    trusted_hop(headers)?
        .parse::<IpAddr>()
        .ok()
        .map(|ip| ip.to_canonical())
}

fn trusted_hop(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header_name())
        .and_then(|v| v.to_str().ok())
        .and_then(|v| pick_hop(v, trusted_proxies()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_proxy_uses_the_entry_it_appended() {
        assert_eq!(pick_hop("1.2.3.4, 5.6.7.8", 1), Some("5.6.7.8"));
    }

    #[test]
    fn a_forged_leftmost_entry_is_ignored() {
        // Client sent "X-Forwarded-For: 9.9.9.9"; the proxy appended the real IP.
        assert_eq!(pick_hop("9.9.9.9, 1.2.3.4", 1), Some("1.2.3.4"));
        assert_eq!(pick_hop("6.6.6.6, 9.9.9.9, 1.2.3.4", 1), Some("1.2.3.4"));
    }

    #[test]
    fn two_proxies_skip_the_inner_proxy_entry() {
        assert_eq!(pick_hop("9.9.9.9, 1.2.3.4, 10.0.0.1", 2), Some("1.2.3.4"));
    }

    #[test]
    fn short_header_falls_back_to_first_entry() {
        assert_eq!(pick_hop("1.2.3.4", 2), Some("1.2.3.4"));
    }

    #[test]
    fn trims_whitespace_and_empty_entries() {
        assert_eq!(pick_hop(" 1.2.3.4 , ", 1), Some("1.2.3.4"));
    }

    #[test]
    fn ipv6_addresses_in_one_prefix_share_a_key() {
        assert_eq!(
            bucket_key("2001:db8:1:2::1"),
            bucket_key("2001:db8:1:2::abcd")
        );
        assert_ne!(bucket_key("2001:db8:1:2::1"), bucket_key("2001:db8:1:3::1"));
    }

    #[test]
    fn ipv4_and_mapped_ipv6_stay_separate_from_a_prefix() {
        assert_eq!(bucket_key("1.2.3.4"), "1.2.3.4");
        assert_eq!(bucket_key("::ffff:1.2.3.4"), "1.2.3.4");
    }

    #[test]
    fn falls_back_to_unknown() {
        assert_eq!(pick_hop("", 1), None);
        assert_eq!(client_key(&HeaderMap::new()), "unknown");
    }
}
