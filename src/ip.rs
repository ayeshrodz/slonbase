//! Client IP addresses: the connection's address, and the address a trusted proxy reports
//! in a header (the settings' `trustedProxy`), and IP ranges (`10.0.0.0/8`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};

use crate::settings::TrustedProxy;

/// The address of the connection (unknown in tests that don't go through a socket).
pub fn remote_ip(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
}

fn parse_ip(raw: &str) -> Option<IpAddr> {
    let raw = raw.trim().trim_matches('"');
    if let Ok(ip) = raw.parse() {
        return Some(ip);
    }
    // `1.2.3.4:5678`, `[::1]:5678`
    raw.parse::<SocketAddr>().ok().map(|a| a.ip())
}

/// The client's address: from the first trusted proxy header that has one, else the
/// connection's. Lists (`X-Forwarded-For: client, proxy1`) use the rightmost address,
/// or the leftmost with `useLeftmostIP` (only safe when the proxy overwrites the header).
pub fn user_ip(
    headers: &HeaderMap,
    remote: Option<IpAddr>,
    proxy: &TrustedProxy,
) -> Option<IpAddr> {
    // with a list of proxies, only a connection from one of them may say who the client is: a
    // client that reaches slonbase directly can't forge its address
    if !proxy.peers.is_empty() && !remote.is_some_and(|ip| in_any(&proxy.peers, ip)) {
        return remote;
    }
    for name in &proxy.headers {
        // every line of the header, in order: some proxies (HAProxy's `option forwardfor`)
        // add their own line instead of appending to the client's
        let lines: Vec<&str> = headers
            .get_all(name.trim())
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let mut parts = lines
            .iter()
            .flat_map(|line| line.split(','))
            .map(str::trim)
            .filter(|p| !p.is_empty());
        let picked = if proxy.use_leftmost_ip {
            parts.next()
        } else if proxy.peers.is_empty() {
            parts.next_back()
        } else {
            // from the right, past the proxies we know: the first address that isn't one is the
            // client (the proxy chain's own hops are not clients)
            parts
                .rev()
                .find(|p| !parse_ip(p).is_some_and(|ip| in_any(&proxy.peers, ip)))
        };
        if let Some(ip) = picked.and_then(parse_ip) {
            return Some(ip);
        }
    }
    remote
}

/// The client of a request: its connection address, headers and user agent.
#[derive(Debug, Clone, Default)]
pub struct Client {
    pub remote: Option<IpAddr>,
    pub headers: HeaderMap,
}

impl Client {
    /// The client's address (see [`user_ip`]).
    pub fn ip(&self, proxy: &TrustedProxy) -> Option<IpAddr> {
        user_ip(&self.headers, self.remote, proxy)
    }

    pub fn user_agent(&self) -> &str {
        self.headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Client {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self {
            remote: remote_ip(&parts.extensions),
            headers: parts.headers.clone(),
        })
    }
}

/// An IP address or a CIDR range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    addr: IpAddr,
    bits: u8,
}

impl Range {
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (ip, bits) = match raw.split_once('/') {
            Some((ip, bits)) => (ip, Some(bits)),
            None => (raw, None),
        };
        let addr: IpAddr = ip.parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let bits = match bits {
            Some(b) => b.parse::<u8>().ok().filter(|b| *b <= max)?,
            None => max,
        };
        Some(Self { addr, bits })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = match (self.addr, ip) {
            // an IPv4-mapped IPv6 address matches IPv4 ranges
            (IpAddr::V4(_), IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => return false,
            },
            (_, ip) => ip,
        };
        match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.bits)).unwrap_or(0);
                u32::from(a) & mask == u32::from(b) & mask
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.bits))
                    .unwrap_or(0);
                u128::from(a) & mask == u128::from(b) & mask
            }
            _ => false,
        }
    }
}

/// Whether `ip` is in any of the ranges (invalid entries are ignored).
pub fn in_any(ranges: &[String], ip: IpAddr) -> bool {
    ranges
        .iter()
        .filter_map(|r| Range::parse(r))
        .any(|r| r.contains(ip))
}

/// Whether an address is one where cloud platforms serve their instance metadata (and so the
/// credentials of the machine): link-local (`169.254.0.0/16`, `fe80::/10`, which holds AWS's,
/// Google's, Azure's and DigitalOcean's), AWS's IPv6 one (`fd00:ec2::/32`) and Alibaba's.
pub fn is_metadata(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4 == Ipv4Addr::new(100, 100, 100, 200),
        IpAddr::V6(v6) => match embedded_v4(v6) {
            Some(v4) => is_metadata(IpAddr::V4(v4)),
            None => {
                let s = v6.segments();
                (s[0] & 0xffc0) == 0xfe80 || (s[0] == 0xfd00 && s[1] == 0x0ec2)
            }
        },
    }
}

/// The IPv4 address an IPv6 one stands for, where a network may deliver to it: mapped,
/// compatible and translated addresses, NAT64 (`64:ff9b::/96` and the local `64:ff9b:1::/48`,
/// taken as holding it in the last 32 bits) and 6to4 (`2002::/16`).
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let v4 = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        Some(Ipv4Addr::new(a, b, c, d))
    };
    match s {
        [0x2002, high, low, ..] => v4(high, low),
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x64, 0xff9b, 1, _, _, _, high, low] => {
            v4(high, low)
        }
        [0, 0, 0, 0, 0, 0xffff, high, low] | [0, 0, 0, 0, 0xffff, 0, high, low] => v4(high, low),
        // (not `::` and `::1`, which are IPv6's own)
        [0, 0, 0, 0, 0, 0, high, low] if high != 0 => v4(high, low),
        _ => None,
    }
}

/// Whether an address is on the public internet: not loopback, private, link-local
/// (cloud metadata services), shared, reserved, documentation or multicast.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // the local NAT64 prefix leads into the network it is used on, whatever it holds
            if s[..3] == [0x64, 0xff9b, 1] {
                return false;
            }
            if let Some(v4) = embedded_v4(v6) {
                return is_public_v4(v4);
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xff80) == 0xfe80 // link-local and site-local
                || s[..4] == [0x100, 0, 0, 0] // discard
                || (s[0] == 0x2001 && s[1] == 0) // Teredo
                || (s[0] == 0x2001 && s[1] == 0x0db8)) // documentation
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64) // shared address space (CGNAT)
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b & 0xfe) == 18) // benchmarking
        || a >= 240) // reserved
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn metadata_addresses() {
        for ip in [
            "169.254.169.254",
            "169.254.0.1",
            "100.100.100.200",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::a9fe:a9fe",
            "2002:a9fe:a9fe::",
            "::ffff:0:169.254.169.254",
            "::169.254.169.254",
        ] {
            assert!(is_metadata(ip.parse().unwrap()), "{ip}");
        }
        // private addresses are not (self-hosted S3 lives on them)
        for ip in [
            "10.0.0.5",
            "127.0.0.1",
            "192.168.1.1",
            "::1",
            "93.184.216.34",
            "fd12::1",
        ] {
            assert!(!is_metadata(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn ranges() {
        let r = Range::parse("10.0.0.0/8").unwrap();
        assert!(r.contains("10.1.2.3".parse().unwrap()));
        assert!(!r.contains("11.0.0.1".parse().unwrap()));
        assert!(r.contains("::ffff:10.0.0.1".parse().unwrap()));
        let one = Range::parse("192.168.1.5").unwrap();
        assert!(one.contains("192.168.1.5".parse().unwrap()));
        assert!(!one.contains("192.168.1.6".parse().unwrap()));
        let v6 = Range::parse("fd00::/8").unwrap();
        assert!(v6.contains("fd12::1".parse().unwrap()));
        assert!(!v6.contains("fe80::1".parse().unwrap()));
        assert!(
            Range::parse("0.0.0.0/0")
                .unwrap()
                .contains("8.8.8.8".parse().unwrap())
        );
        for bad in ["", "10.0.0.0/33", "nope", "::/129"] {
            assert!(Range::parse(bad).is_none(), "{bad}");
        }
        assert!(in_any(
            &["bad".into(), "127.0.0.0/8".into()],
            "127.0.0.1".parse().unwrap()
        ));
    }

    #[test]
    fn public_addresses() {
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "192.0.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1::808:808",
            "2002:a00:1::",
            "2002:7f00:1::1",
            "::ffff:0:10.0.0.1",
            "::10.0.0.1",
            "fec0::1",
            "100::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn proxy_headers() {
        let remote: Option<IpAddr> = Some("10.0.0.1".parse().unwrap());
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 198.51.100.7"),
        );
        let none = TrustedProxy::default();
        assert_eq!(
            user_ip(&headers, remote, &none),
            remote,
            "untrusted headers are ignored"
        );
        let mut proxy = TrustedProxy {
            headers: vec!["X-Forwarded-For".into()],
            use_leftmost_ip: false,
            peers: vec![],
        };
        assert_eq!(
            user_ip(&headers, remote, &proxy),
            Some("198.51.100.7".parse().unwrap())
        );
        proxy.use_leftmost_ip = true;
        assert_eq!(
            user_ip(&headers, remote, &proxy),
            Some("203.0.113.9".parse().unwrap())
        );
        // a proxy that adds its own line: the client's line comes first
        let mut lines = HeaderMap::new();
        lines.append("x-forwarded-for", HeaderValue::from_static("1.1.1.1"));
        lines.append("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
        proxy.use_leftmost_ip = false;
        assert_eq!(
            user_ip(&lines, remote, &proxy),
            Some("198.51.100.7".parse().unwrap()),
            "the last line is the proxy's"
        );
        proxy.use_leftmost_ip = true;
        headers.insert("x-forwarded-for", HeaderValue::from_static("garbage"));
        assert_eq!(user_ip(&headers, remote, &proxy), remote);
        headers.insert("x-real-ip", HeaderValue::from_static("[2001:db8::1]:443"));
        proxy.headers = vec!["X-Real-IP".into()];
        assert_eq!(
            user_ip(&headers, remote, &proxy),
            Some("2001:db8::1".parse().unwrap())
        );
    }

    #[test]
    fn headers_only_from_trusted_peers() {
        let proxy = TrustedProxy {
            headers: vec!["X-Forwarded-For".into()],
            use_leftmost_ip: false,
            peers: vec!["10.0.0.0/8".into(), "192.168.1.5".into()],
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 198.51.100.7"),
        );
        // a connection from a listed proxy: its header is believed
        let proxy_ip: Option<IpAddr> = Some("10.1.2.3".parse().unwrap());
        assert_eq!(
            user_ip(&headers, proxy_ip, &proxy),
            Some("198.51.100.7".parse().unwrap())
        );
        // a client reaching slonbase directly, with a forged header: ignored
        let direct: Option<IpAddr> = Some("203.0.113.50".parse().unwrap());
        assert_eq!(user_ip(&headers, direct, &proxy), direct);
        // an unknown peer address (no socket) isn't trusted either
        assert_eq!(user_ip(&headers, None, &proxy), None);
        // a chain of proxies: trusted hops are skipped from the right, the first other
        // address is the client (a client can't make itself look like a proxy to escape it,
        // and can't put a forged address to the right of the real one)
        let mut chain = HeaderMap::new();
        chain.insert(
            "x-forwarded-for",
            HeaderValue::from_static("6.6.6.6, 198.51.100.7, 10.9.9.9, 192.168.1.5"),
        );
        assert_eq!(
            user_ip(&chain, proxy_ip, &proxy),
            Some("198.51.100.7".parse().unwrap())
        );
        // without a list the headers are believed from anyone, as before (and Health warns)
        let open = TrustedProxy {
            peers: vec![],
            ..proxy.clone()
        };
        assert_eq!(
            user_ip(&headers, direct, &open),
            Some("198.51.100.7".parse().unwrap())
        );
    }
}
