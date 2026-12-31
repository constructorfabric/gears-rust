//! Which endpoints stay on the host (ADR-0013, "Exemptions"), and how an
//! endpoint is shown in errors and logs.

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

/// Whether `endpoint` names a Unix domain socket by an absolute path:
/// `unix:/path` or `unix:///path`, the two forms that
/// `tonic::transport::Endpoint` opens as a socket.
///
/// The scheme is lowercase: any other spelling (`UNIX:`) is a plain URI to
/// tonic, which dials its host over TCP. A relative path (`unix:name`,
/// `unix://name`) depends on the working directory and is not accepted.
#[must_use]
pub fn is_unix_socket_endpoint(endpoint: &str) -> bool {
    endpoint.strip_prefix("unix:").is_some_and(|rest| {
        let path = rest.strip_prefix("//").unwrap_or(rest);
        path.starts_with('/') && !path.ends_with('/') && !path.contains(['\0', '?', '#'])
    })
}

/// Whether a client that dials `endpoint` in plaintext never leaves the host:
/// a Unix domain socket (see [`is_unix_socket_endpoint`]), or an `http` or
/// `https` URI whose host is a loopback IP literal (see
/// [`is_loopback_ip_literal`]).
///
/// This is the client-side exemption of ADR-0013: such an endpoint may be
/// dialled without TLS even when TLS is required between processes. No other
/// scheme is local, whatever its host: tonic opens `unix://127.0.0.1:50051` as
/// a socket at a relative path, and it would dial a Windows named pipe
/// (`pipe:`, `npipe:`; only grpc-hub's listener knows these) over TCP.
/// Anything that cannot be parsed is not local.
#[must_use]
pub fn is_local_endpoint(endpoint: &str) -> bool {
    if is_unix_socket_endpoint(endpoint) {
        return true;
    }
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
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

/// What [`redact_endpoint`] returns for a value it cannot take apart.
pub const UNPARSABLE_ENDPOINT: &str = "<unparsable endpoint>";

/// `endpoint` for an error message or a log event: `scheme://host[:port]`.
///
/// A configured endpoint can carry credentials in its userinfo, path, query or
/// fragment, so none of these is returned. A Unix socket is shown as
/// `unix:<socket>`. The result is [`UNPARSABLE_ENDPOINT`] when a part is not
/// what its place requires, or when an `@` after the authority suggests a
/// password with an unencoded `/`, `?` or `#`: then no part of the value is
/// known to be safe.
#[must_use]
pub fn redact_endpoint(endpoint: &str) -> String {
    if endpoint.starts_with("unix:") {
        return "unix:<socket>".to_owned();
    }
    scheme_host_port(endpoint).unwrap_or_else(|| UNPARSABLE_ENDPOINT.to_owned())
}

fn scheme_host_port(endpoint: &str) -> Option<String> {
    let (scheme, rest) = endpoint.split_once("://")?;
    let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(authority_end);
    if !scheme_ok || after.contains('@') {
        return None;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if host_port.starts_with('[') {
        let (host, port) = host_port.split_at(host_port.find(']')? + 1);
        host.strip_prefix('[')?
            .strip_suffix(']')?
            .parse::<std::net::Ipv6Addr>()
            .ok()?;
        let port = match port {
            "" => None,
            port => Some(port.strip_prefix(':')?),
        };
        (host, port)
    } else {
        let (host, port) = match host_port.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        };
        let host_ok = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
        host_ok.then_some((host, port))?
    };
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{}", port.parse::<u16>().ok()?),
        None => format!("{scheme}://{host}"),
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn a_redacted_endpoint_keeps_scheme_host_and_port_only() {
        for (endpoint, shown) in [
            (
                "http://orders.gears.svc:8080",
                "http://orders.gears.svc:8080",
            ),
            ("https://orders", "https://orders"),
            ("HTTP://127.0.0.1:1/", "HTTP://127.0.0.1:1"),
            ("http://user:s3cret@127.0.0.1:9095", "http://127.0.0.1:9095"),
            ("http://s3cret@authn", "http://authn"),
            ("http://user:s3@cret@authn:1", "http://authn:1"),
            ("https://[::1]:8443/s3cret", "https://[::1]:8443"),
            ("https://u:s3cret@[fd00::1]", "https://[fd00::1]"),
            (
                "http://authn:1/base/s3cret?token=s3cret#s3cret",
                "http://authn:1",
            ),
            ("http://authn?token=s3cret", "http://authn"),
            ("grpc://hub:50051", "grpc://hub:50051"),
            ("unix:/run/s3cret.sock", "unix:<socket>"),
            ("unix:///run/s3cret.sock?s3cret", "unix:<socket>"),
        ] {
            assert_eq!(redact_endpoint(endpoint), shown, "{endpoint}");
        }
    }

    #[test]
    fn an_endpoint_that_does_not_parse_is_not_shown() {
        for endpoint in [
            "",
            "s3cret",
            "user:s3cret@authn:8080",
            "//user:s3cret@authn",
            "s3cret://",
            "http://",
            "http://:8080",
            "http://user:s3cret",
            "http://authn:99999",
            "http://authn:",
            "http://s3 cret/",
            "http://[s3cret]:1",
            "http://[::1",
            "http://[::1]s3cret",
            "http://::1:8080",
            r"http:\\s3cret\x",
            r"npipe://\\.\pipe\s3cret",
            "s3 cret://authn",
            // An unencoded delimiter in the password ends the authority early.
            "http://user:12/s3cret@authn:8080",
            "http://s3cret?x@authn",
            "http://s3cret#x@authn",
        ] {
            assert_eq!(redact_endpoint(endpoint), UNPARSABLE_ENDPOINT, "{endpoint}");
        }
    }

    /// The client-side exemption matrix of ADR-0013: loopback IP literals and
    /// UDS are local; host names, `localhost` included, other addresses, and
    /// every other scheme are not.
    #[test]
    fn local_endpoint_matrix() {
        let local = [
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            "http://127.10.20.30:80/base",
            "http://[::1]:8080/x",
            "https://[::1]",
            "HTTP://127.0.0.1:8080",
            "Https://[::1]:8443",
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
            // Not an absolute path of a socket.
            "unix:",
            "unix:gears.sock",
            "unix://hub.example:50051",
            "unix:///",
            "unix:/run/gears.sock?x",
            // A loopback literal counts in an `http` or `https` URI only: for
            // `unix:` it is a relative socket path, not a host.
            "unix://127.0.0.1:50051",
            "unix://[::1]:50051",
            "UNIX://127.0.0.1:50051",
            "pipe://127.0.0.1:50051",
            "npipe://127.0.0.1:50051",
            "npipe://[::1]:50051",
            "ftp://127.0.0.1:21",
            "grpc://127.0.0.1:50051",
            "://127.0.0.1:8080",
            " http://127.0.0.1:8080",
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
