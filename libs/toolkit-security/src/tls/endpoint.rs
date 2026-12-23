//! Which endpoints stay on the host (ADR-0013, "Exemptions").

use std::net::IpAddr;

/// Whether `host` is a loopback IP literal: an address in `127.0.0.0/8` or
/// `::1`, optionally in brackets. A host name is never one, `localhost`
/// included: what it resolves to is not known here and can change.
#[must_use]
pub fn is_loopback_ip_literal(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

/// Whether a client that dials `endpoint` in plaintext never leaves the host:
/// a Unix domain socket (`unix:`), or a URI whose host is a loopback IP
/// literal (see [`is_loopback_ip_literal`]).
///
/// This is the client-side exemption of ADR-0013: such an endpoint may be
/// dialled without TLS even when TLS is required between processes. It accepts
/// only what the clients really dial locally:
///
/// - `unix:` in lowercase, the one prefix `tonic::transport::Endpoint` opens
///   as a socket. Any other spelling (`UNIX:`) is a plain URI to tonic, which
///   dials its host over TCP.
/// - Not a Windows named pipe (`pipe:`, `npipe:`). Only grpc-hub's listener
///   knows those schemes; no client connects to a pipe, and tonic would dial
///   `pipe://host:port` over TCP.
///
/// Anything that cannot be parsed is not local.
#[must_use]
pub fn is_local_endpoint(endpoint: &str) -> bool {
    if endpoint.starts_with("unix:") {
        return true;
    }
    let Some((_, rest)) = endpoint.split_once(':') else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => &host_port[..=end],
            None => return false,
        }
    } else {
        // An unbracketed IPv6 address is not a valid authority.
        if host_port.matches(':').count() > 1 {
            return false;
        }
        host_port.split(':').next().unwrap_or_default()
    };
    is_loopback_ip_literal(host)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    /// The client-side exemption matrix of ADR-0013: loopback IP literals and
    /// UDS are local; host names, `localhost` included, other addresses, and
    /// every scheme that tonic would dial over TCP are not.
    #[test]
    fn local_endpoint_matrix() {
        let local = [
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            "http://127.10.20.30:80/base",
            "http://[::1]:8080/x",
            "https://[::1]",
            "http://user:pw@127.0.0.1:1/",
            "unix:///var/run/gears.sock",
            "unix:/var/run/gears.sock",
        ];
        for endpoint in local {
            assert!(is_local_endpoint(endpoint), "{endpoint} must be local");
        }
        let remote = [
            "http://localhost:8080",
            "http://LOCALHOST",
            "http://orders.gears.svc:8080",
            "http://10.0.0.1:8080",
            "http://0.0.0.0:8080",
            "http://[::]:8080",
            "http://[::ffff:127.0.0.1]:8080",
            "http://127.0.0.1.nip.io",
            "http://::1:8080",
            "http://[::1",
            "127.0.0.1:8080",
            "",
            "not a uri",
            // tonic opens a socket for a lowercase `unix:` only and dials the
            // host of these over TCP.
            "UNIX://hub.example:50051",
            "Unix://hub.example:50051",
            "uNiX:/var/run/gears.sock",
            " unix:///var/run/gears.sock",
            "pipe://hub.example:50051",
            "npipe://hub.example:50051",
            "PIPE://hub.example:50051",
            "NPipe://hub.example:50051",
            // No client in the workspace connects to a named pipe.
            r"pipe://\\.\pipe\gears",
            r"npipe://\\.\pipe\gears",
        ];
        for endpoint in remote {
            assert!(!is_local_endpoint(endpoint), "{endpoint} must not be local");
        }
    }

    #[test]
    fn loopback_literal() {
        assert!(is_loopback_ip_literal("127.0.0.1"));
        assert!(is_loopback_ip_literal("[::1]"));
        assert!(is_loopback_ip_literal("::1"));
        assert!(!is_loopback_ip_literal("localhost"));
        assert!(!is_loopback_ip_literal("128.0.0.1"));
    }
}
