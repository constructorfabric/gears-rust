//! Failed-address exclusions for name-based endpoint lookups.
//!
//! The types here are shared by every boundary an exclusion crosses (caller,
//! gRPC client, gRPC server, in-process store), so all of them agree on when
//! two endpoint URIs name the same address.

use std::net::IpAddr;

use crate::DirectoryInvalidArgument;

/// Maximum number of failed endpoint URIs in one filtered lookup.
pub const MAX_EXCLUDED_ENDPOINTS: usize = 16;
/// Maximum length of one excluded URI. Matches the limit on registered URIs.
pub const MAX_EXCLUDED_URI_LEN: usize = 2048;

/// The host and port an `http` or `https` endpoint URI is dialed at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointAddress {
    host: String,
    port: u16,
}

impl EndpointAddress {
    fn parse(uri: &str) -> Option<Self> {
        let uri = uri.parse::<http::Uri>().ok()?;
        let default_port = match uri.scheme_str()? {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        let authority = uri.authority()?;
        let host = authority.host();
        let port = match authority.port_u16() {
            Some(port) => port,
            // An empty, non-numeric or out-of-range port also reports no port.
            // Only an authority that is just a host, after any userinfo, uses
            // the default.
            None if authority.as_str().rsplit('@').next() == Some(host) => default_port,
            None => return None,
        };
        let bare = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        let host = match bare.parse::<IpAddr>() {
            Ok(ip) => ip.to_canonical().to_string(),
            Err(_) => bare.strip_suffix('.').unwrap_or(bare).to_ascii_lowercase(),
        };
        (!host.is_empty()).then_some(Self { host, port })
    }
}

/// A nonempty, bounded set of failed endpoint URIs to leave out of a lookup.
///
/// Endpoints are compared by the address a client dials (host and effective
/// port), not by URI text. Two spellings of one address, or two paths behind
/// one listener, are the same failed address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointExclusions {
    uris: Vec<String>,
    addresses: Vec<EndpointAddress>,
}

impl EndpointExclusions {
    /// Validate the failed endpoint URIs of one route.
    ///
    /// # Errors
    /// Returns [`DirectoryInvalidArgument`] when the set is empty, has more
    /// than [`MAX_EXCLUDED_ENDPOINTS`] entries, or contains a URI that is not
    /// an absolute `http`/`https` URI of at most [`MAX_EXCLUDED_URI_LEN`]
    /// bytes. The message never contains the rejected value.
    pub fn new<I>(uris: I) -> Result<Self, DirectoryInvalidArgument>
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        let mut exclusions = Self {
            uris: Vec::new(),
            addresses: Vec::new(),
        };
        for uri in uris {
            if exclusions.uris.len() == MAX_EXCLUDED_ENDPOINTS {
                return Err(DirectoryInvalidArgument::new(format!(
                    "too many excluded endpoints (max {MAX_EXCLUDED_ENDPOINTS})"
                )));
            }
            let uri = uri.into();
            let address = (uri.len() <= MAX_EXCLUDED_URI_LEN)
                .then(|| EndpointAddress::parse(&uri))
                .flatten()
                .ok_or_else(|| {
                    DirectoryInvalidArgument::new(format!(
                        "an excluded endpoint is not an absolute http(s) URI of at most \
                         {MAX_EXCLUDED_URI_LEN} bytes"
                    ))
                })?;
            exclusions.uris.push(uri);
            exclusions.addresses.push(address);
        }
        if exclusions.uris.is_empty() {
            return Err(DirectoryInvalidArgument::new(
                "a filtered lookup needs at least one excluded endpoint",
            ));
        }
        Ok(exclusions)
    }

    /// The excluded URIs as supplied by the caller.
    #[must_use]
    pub fn uris(&self) -> &[String] {
        &self.uris
    }

    /// Whether `uri` must be left out of the lookup.
    ///
    /// A URI with no comparable address is left out too: it cannot be shown to
    /// differ from the failed ones.
    #[must_use]
    pub fn excludes(&self, uri: &str) -> bool {
        EndpointAddress::parse(uri).is_none_or(|address| self.addresses.contains(&address))
    }
}

/// The Directory did not confirm that it applied the requested exclusions.
///
/// Returned by the filtered lookups of [`DirectoryClient`](crate::DirectoryClient)
/// when an implementation or a remote server does not support them. Ordinary
/// lookups still work. A caller must not replay a request on the strength of
/// this error or of an ordinary lookup that replaces the filtered one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryExclusionsUnsupported;

impl std::fmt::Display for DirectoryExclusionsUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("directory: endpoint exclusions were not acknowledged")
    }
}

impl std::error::Error for DirectoryExclusionsUnsupported {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_compared_by_dialed_address() {
        for (failed, same) in [
            ("http://worker:8080", "http://worker:8080/"),
            ("http://worker:8080", "http://WORKER.:8080/api"),
            ("http://worker:8080", "https://worker:8080"),
            ("http://worker", "http://worker:80"),
            ("https://worker", "https://worker:443"),
            ("http://user@worker", "http://worker:80"),
            ("http://[::1]", "http://[::1]:80"),
            ("https://[::1]/api", "https://[::1]:443"),
            ("http://[::1]:8080", "http://[0:0:0:0:0:0:0:1]:8080"),
            ("http://10.0.0.1:8080", "http://[::ffff:10.0.0.1]:8080"),
        ] {
            let exclusions = EndpointExclusions::new([failed]).unwrap();
            assert!(exclusions.excludes(same), "{failed} and {same}");
        }

        let exclusions =
            EndpointExclusions::new(["http://worker:8080", "http://other:8080"]).unwrap();
        for different in [
            "http://worker:8081",
            "http://worker-2:8080",
            "http://worker",
            "http://10.0.0.1:8080",
        ] {
            assert!(!exclusions.excludes(different), "{different}");
        }
    }

    #[test]
    fn an_endpoint_without_a_comparable_address_is_excluded() {
        let exclusions = EndpointExclusions::new(["http://worker:8080"]).unwrap();
        for unknown in [
            "",
            "worker:8081",
            "unix:///tmp/worker.sock",
            "http://worker:",
            "http://worker:99999",
        ] {
            assert!(exclusions.excludes(unknown), "{unknown}");
        }
    }

    #[test]
    fn a_malformed_port_is_never_read_as_the_default_port() {
        // In the first three, the port text ends with the host text.
        for malformed in [
            "http://a:a",
            "http://9:99999",
            "http://user@a:a",
            "http://a:",
            "http://[::1]:",
            "http://[::1]:99999",
        ] {
            assert_eq!(EndpointAddress::parse(malformed), None, "{malformed}");
            assert!(EndpointExclusions::new([malformed]).is_err(), "{malformed}");
        }
    }

    #[test]
    fn invalid_exclusion_sets_are_rejected_without_reflecting_input() {
        assert!(EndpointExclusions::new(Vec::<String>::new()).is_err());
        for invalid in [
            String::new(),
            "secret-host:8080".to_owned(),
            "ftp://secret-host".to_owned(),
            "http://secret-host\r\n".to_owned(),
            format!("http://secret-host/{}", "a".repeat(MAX_EXCLUDED_URI_LEN)),
        ] {
            let error = EndpointExclusions::new(["http://ok".to_owned(), invalid]).unwrap_err();
            assert!(!error.message.contains("secret-host"), "{error}");
        }

        let uris = |count: usize| (0..count).map(|n| format!("http://worker-{n}"));
        let largest = EndpointExclusions::new(uris(MAX_EXCLUDED_ENDPOINTS)).unwrap();
        assert_eq!(largest.uris().len(), MAX_EXCLUDED_ENDPOINTS);
        assert!(EndpointExclusions::new(uris(MAX_EXCLUDED_ENDPOINTS + 1)).is_err());
    }
}
