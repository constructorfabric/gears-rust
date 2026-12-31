//! Resolve the client address of a request: the peer, or the entry a known
//! number of trusted reverse proxies wrote into the forwarding headers.
//!
//! IP-keyed throttling keys on it; the gateway also hands it to handlers as
//! `toolkit::http::ClientIp`.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Request};
use http::HeaderMap;

/// Request extension: the listener the request arrived on has no reverse proxy
/// in front of it, whatever `trusted_proxy_hops` says for the server's other
/// listener. [`resolve`] then uses the peer address and ignores the forwarding
/// headers, which are the caller's own. The gateway's internal listener inserts
/// it (ADR-0013 `cpt-cf-adr-encryption-between-processes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPeer;

/// The client address, or `None` when neither a trusted forwarding header nor
/// the peer address gives one.
///
/// Client-supplied forwarding headers (`X-Forwarded-For` / `X-Real-IP`) are
/// only honored when the listener sits behind a known number of trusted reverse
/// proxies, given by `trusted_proxy_hops`:
///
/// - `0` (the default): the headers are fully client-controlled and are
///   ignored. The peer address from `ConnectInfo` is used, so a caller cannot
///   spoof or rotate the address.
/// - `n >= 1`: the address is the `X-Forwarded-For` entry `n` positions from
///   the right — the value appended by the outermost trusted proxy, which an
///   untrusted client cannot forge (any spoofed entries it prepends only shift
///   this index further right). When `X-Forwarded-For` is absent or too short,
///   or that entry is not an IP address, the immediate (trusted) proxy's
///   `X-Real-IP` is used, then the peer address.
///
/// A proxy may append its entry as a separate `X-Forwarded-For` field line
/// rather than to the client's line, so the entries of every line are read,
/// in order. An entry that is not valid UTF-8 is unparseable but keeps its
/// position. More than one `X-Real-IP` line is ambiguous (the client may have
/// sent one of them) and is ignored, as is a non-UTF-8 one.
///
/// A request marked [`DirectPeer`] is resolved as with `0`.
#[must_use]
pub fn resolve(req: &Request, trusted_proxy_hops: usize) -> Option<IpAddr> {
    if trusted_proxy_hops == 0 || req.extensions().get::<DirectPeer>().is_some() {
        return peer_ip(req);
    }
    let headers = req.headers();
    let entries = forwarded_for(headers);
    if let Some(idx) = entries.len().checked_sub(trusted_proxy_hops)
        && let Some(Some(ip)) = entries.get(idx)
    {
        return Some(*ip);
    }
    real_ip(headers).or_else(|| peer_ip(req))
}

/// Every `X-Forwarded-For` entry across all field lines, left to right;
/// `None` for an entry that is not an IP address.
fn forwarded_for(headers: &HeaderMap) -> Vec<Option<IpAddr>> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        // Split bytes: `,` never occurs inside a multi-byte UTF-8 sequence.
        .flat_map(|line| line.as_bytes().split(|b| *b == b','))
        .map(<[u8]>::trim_ascii)
        .filter(|entry| !entry.is_empty())
        .map(parse_ip)
        .collect()
}

/// The single `X-Real-IP` line, when it is an IP address.
fn real_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let mut lines = headers.get_all("x-real-ip").iter();
    match (lines.next(), lines.next()) {
        (Some(line), None) => parse_ip(line.as_bytes().trim_ascii()),
        _ => None,
    }
}

fn parse_ip(entry: &[u8]) -> Option<IpAddr> {
    std::str::from_utf8(entry).ok()?.parse().ok()
}

fn peer_ip(req: &Request) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::body::Body;

    fn request(headers: &[(&str, &str)], peer: Option<&str>) -> Request {
        let mut builder = Request::builder().uri("/");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(Body::empty()).unwrap();
        if let Some(peer) = peer {
            req.extensions_mut()
                .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        }
        req
    }

    fn resolved(hops: usize, req: &Request) -> Option<String> {
        resolve(req, hops).map(|ip| ip.to_string())
    }

    #[test]
    fn forwarding_headers_count_only_behind_trusted_proxies() {
        let req = request(
            &[
                ("x-forwarded-for", "9.9.9.9, 203.0.113.7, 10.0.0.1"),
                ("x-real-ip", "198.51.100.9"),
            ],
            Some("192.168.1.5:1234"),
        );
        assert_eq!(resolved(0, &req).as_deref(), Some("192.168.1.5"));
        assert_eq!(resolved(1, &req).as_deref(), Some("10.0.0.1"));
        assert_eq!(resolved(2, &req).as_deref(), Some("203.0.113.7"));
        assert_eq!(
            resolved(4, &req).as_deref(),
            Some("198.51.100.9"),
            "too few entries fall back to X-Real-IP"
        );
    }

    /// On a listener without a proxy in front the peer address is used, however
    /// many hops the server's other listener trusts.
    #[test]
    fn a_direct_peer_is_never_taken_from_the_headers() {
        let mut req = request(
            &[
                ("x-forwarded-for", "203.0.113.7"),
                ("x-real-ip", "203.0.113.8"),
            ],
            Some("10.0.0.5:4000"),
        );
        assert_eq!(resolved(1, &req).as_deref(), Some("203.0.113.7"));
        req.extensions_mut().insert(DirectPeer);
        for hops in [0, 1, 2] {
            assert_eq!(resolved(hops, &req).as_deref(), Some("10.0.0.5"), "{hops}");
        }
    }

    #[test]
    fn no_address_without_a_peer_or_trusted_header() {
        let req = request(&[("x-forwarded-for", "203.0.113.7")], None);
        assert_eq!(resolved(0, &req), None);
    }
}
