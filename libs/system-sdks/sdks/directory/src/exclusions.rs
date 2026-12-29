//! Failed-address exclusions for name-based endpoint lookups.
//!
//! The types here are shared by every boundary an exclusion crosses (caller,
//! gRPC client, gRPC server, in-process store), so all of them agree on when
//! two endpoint URIs name the same address.

use std::net::IpAddr;

use crate::DirectoryInvalidArgument;

/// Maximum number of failed endpoint URIs in one filtered lookup.
pub const MAX_EXCLUDED_ENDPOINTS: usize = 16;
/// Maximum length in bytes of one endpoint URI, registered or excluded.
pub const MAX_ENDPOINT_URI_LEN: usize = 2048;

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
#[derive(Debug, Clone)]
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
    /// an absolute `http`/`https` URI of at most [`MAX_ENDPOINT_URI_LEN`]
    /// bytes. The message gives the index of a rejected URI, never its value.
    pub fn new<I>(uris: I) -> Result<Self, DirectoryInvalidArgument>
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        let mut exclusions = Self {
            uris: Vec::new(),
            addresses: Vec::new(),
        };
        for (index, uri) in uris.into_iter().enumerate() {
            if index == MAX_EXCLUDED_ENDPOINTS {
                return Err(DirectoryInvalidArgument::new(format!(
                    "too many excluded endpoints (max {MAX_EXCLUDED_ENDPOINTS})"
                )));
            }
            let uri = uri.into();
            if uri.len() > MAX_ENDPOINT_URI_LEN {
                return Err(DirectoryInvalidArgument::new(format!(
                    "excluded endpoint {index} is {} bytes long (max {MAX_ENDPOINT_URI_LEN})",
                    uri.len()
                )));
            }
            let address = EndpointAddress::parse(&uri).ok_or_else(|| {
                DirectoryInvalidArgument::new(format!(
                    "excluded endpoint {index} is not an absolute http(s) URI"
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
        self.exclusion_reason(uri).is_some()
    }

    /// Why [`excludes`](Self::excludes) leaves `uri` out, or `None` if it does
    /// not. For error messages, so it does not repeat `uri`.
    pub(crate) fn exclusion_reason(&self, uri: &str) -> Option<&'static str> {
        match EndpointAddress::parse(uri) {
            None => Some("not an absolute http(s) URI"),
            Some(address) if self.addresses.contains(&address) => Some("excluded"),
            Some(_) => None,
        }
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
            // Nothing is left of the host without its trailing dot.
            "http://.:8081",
        ] {
            assert_eq!(EndpointAddress::parse(malformed), None, "{malformed}");
            assert!(EndpointExclusions::new([malformed]).is_err(), "{malformed}");
        }
    }

    #[test]
    fn invalid_exclusion_sets_are_rejected_without_reflecting_input() {
        let rejection = |uris: Vec<String>| EndpointExclusions::new(uris).unwrap_err().message;

        assert_eq!(
            rejection(Vec::new()),
            "a filtered lookup needs at least one excluded endpoint"
        );
        for invalid in [
            "",
            "secret-host:8080",
            "ftp://secret-host",
            "http://secret-host\r\n",
        ] {
            assert_eq!(
                rejection(vec!["http://ok".to_owned(), invalid.to_owned()]),
                "excluded endpoint 1 is not an absolute http(s) URI"
            );
        }

        let uris = |count: usize| (0..count).map(|n| format!("http://worker-{n}"));
        let largest = EndpointExclusions::new(uris(MAX_EXCLUDED_ENDPOINTS)).unwrap();
        assert_eq!(largest.uris().len(), MAX_EXCLUDED_ENDPOINTS);
        assert_eq!(
            rejection(uris(MAX_EXCLUDED_ENDPOINTS + 1).collect()),
            "too many excluded endpoints (max 16)"
        );
    }

    #[test]
    fn an_excluded_uri_may_be_as_long_as_a_registered_one() {
        let prefix = "http://secret-host/";
        let longest = format!(
            "{prefix}{}",
            "a".repeat(MAX_ENDPOINT_URI_LEN - prefix.len())
        );
        assert_eq!(longest.len(), MAX_ENDPOINT_URI_LEN);
        assert!(EndpointExclusions::new([longest.as_str()]).is_ok());

        let error = EndpointExclusions::new([format!("{longest}a")]).unwrap_err();
        assert_eq!(
            error.message,
            "excluded endpoint 0 is 2049 bytes long (max 2048)"
        );
    }

    proptest::proptest! {
        /// Checks the comparison against the host and port the URI was built
        /// from, not against another parse of it.
        #[test]
        fn an_address_is_excluded_in_every_spelling_and_no_other_is(
            host in "[a-z][a-z0-9-]{0,8}(\\.[a-z][a-z0-9]{0,4}){0,2}",
            port in proptest::prop_oneof![
                proptest::strategy::Just(80_u16),
                proptest::strategy::Just(443_u16),
                1_u16..,
            ],
            other_port in 1_u16..,
            path in "(/[a-z0-9]{0,4}){0,2}(\\?[a-z]{1,3}=[0-9]{1,3})?",
        ) {
            let failed = EndpointExclusions::new([format!("http://{host}:{port}")]).unwrap();
            let upper = host.to_uppercase();
            for same in [
                format!("http://{host}:{port}{path}"),
                format!("https://{host}:{port}"),
                format!("http://{upper}:{port}"),
                format!("http://{host}.:{port}{path}"),
                format!("http://user@{host}:{port}"),
            ] {
                proptest::prop_assert!(failed.excludes(&same), "{}", same);
            }
            // Without a port the scheme decides which address it is.
            proptest::prop_assert_eq!(failed.excludes(&format!("http://{host}{path}")), port == 80);
            proptest::prop_assert_eq!(failed.excludes(&format!("https://{host}{path}")), port == 443);

            proptest::prop_assert_eq!(
                failed.excludes(&format!("http://{host}:{other_port}{path}")),
                other_port == port
            );
            for different in [
                format!("http://{host}x:{port}"),
                format!("http://x.{host}:{port}"),
            ] {
                proptest::prop_assert!(!failed.excludes(&different), "{}", different);
            }
        }

        /// Arbitrary text, and text close enough to a URI to get past its
        /// scheme, never panics. What cannot be excluded is never returned.
        #[test]
        fn an_uri_that_cannot_be_excluded_is_never_an_alternative(
            uri in proptest::prop_oneof![
                ".*",
                "https?://([a-z]{1,3}@)?[a-zA-Z0-9.\\[\\]:%-]{0,12}(:[0-9a-z]{0,6})?(/[ -~]{0,4})?",
            ],
        ) {
            let failed = EndpointExclusions::new(["http://failed:8080"]).unwrap();
            if EndpointExclusions::new([uri.as_str()]).is_err() {
                proptest::prop_assert!(failed.excludes(&uri));
            }
        }
    }
}
