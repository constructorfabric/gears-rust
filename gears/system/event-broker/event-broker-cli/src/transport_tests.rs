use std::time::Duration;

use clap::Parser;
use toolkit_security::tls::TlsBundleSpec;
use url::Url;

use super::{BrokerEndpoint, CallLog, RawBrokerUrl};
use crate::cli::Cli;
use crate::context::{ContextFile, Flags};

#[test]
fn debug_never_shows_the_url_credentials() {
    let with_credentials = "http://alice:s3cret-planted@127.0.0.1:8080/";
    let Ok(url) = Url::parse(with_credentials) else {
        panic!("the URL with credentials does not parse");
    };
    // The url crate's own `Debug` prints the password, so a derived `Debug`
    // over it would leak.
    assert!(format!("{url:?}").contains("s3cret-planted"));

    let Ok(endpoint) = BrokerEndpoint::parse(with_credentials) else {
        panic!("the URL with credentials is refused");
    };
    let shown = format!("{endpoint:?}");

    assert!(!shown.contains("s3cret-planted"), "shown {shown}");
    assert!(!shown.contains("alice"), "shown {shown}");
    assert_eq!(
        shown,
        r#"BrokerEndpoint("http://<redacted>@127.0.0.1:8080/")"#
    );

    let Ok(plain) = BrokerEndpoint::parse("https://broker.example:8443/base") else {
        panic!("the URL without credentials is refused");
    };
    assert_eq!(
        format!("{plain:?}"),
        r#"BrokerEndpoint("https://broker.example:8443/base")"#
    );
}

#[test]
fn broker_display_redacts_the_userinfo() {
    let with_credentials = "http://alice:s3cret@h:1/p";
    let Ok(with) = BrokerEndpoint::parse(with_credentials) else {
        panic!("the URL with credentials is refused");
    };
    assert_eq!(format!("{with}"), "http://<redacted>@h:1/p");

    let Ok(plain) = BrokerEndpoint::parse("https://broker.example:8443/base") else {
        panic!("the URL without credentials is refused");
    };
    assert_eq!(format!("{plain}"), "https://broker.example:8443/base");
}

#[test]
fn debug_never_shows_a_raw_broker_url() {
    let with_credentials = "http://alice:s3cret-planted@127.0.0.1:8080/";
    // Control: the raw text holds both parts a `Debug` must never show.
    assert!(with_credentials.contains("alice"));
    assert!(with_credentials.contains("s3cret-planted"));

    let Ok(cli) = Cli::try_parse_from(["eventctl", "--broker", with_credentials, "topic", "list"])
    else {
        panic!("the command line does not parse");
    };
    let Ok(raw) = with_credentials.parse::<RawBrokerUrl>();
    let flags = Flags {
        broker: Some(raw),
        ..Flags::default()
    };
    let config = format!("contexts:\n  a:\n    broker: {with_credentials}\n");
    let Ok(file) = ContextFile::parse(&config) else {
        panic!("the config file does not parse");
    };

    for (case, shown) in [
        ("cli", format!("{cli:?}")),
        ("flags", format!("{flags:?}")),
        ("context file", format!("{file:?}")),
    ] {
        assert!(!shown.contains("alice"), "case {case}: shown {shown}");
        assert!(
            !shown.contains("s3cret-planted"),
            "case {case}: shown {shown}"
        );
        assert!(
            shown.contains("RawBrokerUrl(<redacted>)"),
            "case {case}: shown {shown}"
        );
    }
}

#[test]
fn a_credential_is_never_sent_in_clear_text_to_a_remote_host() {
    let cases = [
        ("http://127.0.0.1:8080", false),
        ("http://127.255.255.254:1", false),
        ("http://[::1]:8080", false),
        ("http://localhost:8080", false),
        ("http://Localhost:8080", false),
        ("http://10.0.0.1:8080", true),
        ("http://broker.example:8080", true),
        ("http://[2001:db8::1]:8080", true),
    ];

    for (url, refused) in cases {
        let Ok(endpoint) = BrokerEndpoint::parse(url) else {
            panic!("the broker URL {url} is refused");
        };
        assert_eq!(endpoint.refuses_credential(false), refused, "case {url}");
        if refused {
            assert!(
                !endpoint.refuses_credential(true),
                "case {url}: allow-insecure-http does not allow the credential"
            );
        }
    }
}

#[test]
fn the_debug_line_names_the_method_host_outcome_and_elapsed() {
    let cases = [
        (
            "ok",
            "eventctl debug: list_topics 127.0.0.1:8080: ok in 12ms",
        ),
        (
            "not_found 404",
            "eventctl debug: list_topics 127.0.0.1:8080: not_found 404 in 12ms",
        ),
        (
            "unavailable",
            "eventctl debug: list_topics 127.0.0.1:8080: unavailable in 12ms",
        ),
    ];

    for (outcome, expected) in cases {
        let line = CallLog::line(
            "list_topics",
            "127.0.0.1:8080",
            outcome,
            Duration::from_millis(12),
        );
        // The prefix is `StderrLine::debug`'s, so the composed line is what a
        // run writes.
        assert_eq!(
            format!("eventctl debug: {line}"),
            expected,
            "case {outcome}"
        );
    }
}

#[test]
fn the_shared_rendering_drops_the_query_and_fragment() {
    let with_query = "http://alice:s3cret@h:1/p?api-key=k#frag";
    let Ok(with) = BrokerEndpoint::parse(with_query) else {
        panic!("the URL with a query is refused");
    };
    assert_eq!(format!("{with}"), "http://<redacted>@h:1/p");
    // `Debug` goes through the same rendering.
    assert_eq!(
        format!("{with:?}"),
        r#"BrokerEndpoint("http://<redacted>@h:1/p")"#
    );

    let Ok(plain) = BrokerEndpoint::parse("https://broker.example:8443/base") else {
        panic!("the URL without a query is refused");
    };
    assert_eq!(format!("{plain}"), "https://broker.example:8443/base");
}

/// A directory holding `ca.crt`, a self-signed CA certificate.
fn ca_dir() -> tempfile::TempDir {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};

    let (Ok(dir), Ok(mut params), Ok(key)) = (
        tempfile::TempDir::new(),
        CertificateParams::new(Vec::<String>::new()),
        KeyPair::generate(),
    ) else {
        panic!("cannot prepare the CA fixture");
    };
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let Ok(ca) = CertifiedIssuer::self_signed(params, key) else {
        panic!("cannot self-sign the CA");
    };
    let written = std::fs::write(dir.path().join("ca.crt"), ca.pem());
    assert!(written.is_ok(), "cannot write the CA: {written:?}");
    dir
}

fn with_ca(url: &str, dir: &tempfile::TempDir) -> BrokerEndpoint {
    let Ok(endpoint) = BrokerEndpoint::parse(url) else {
        panic!("{url} does not parse");
    };
    let spec = TlsBundleSpec::new(None, None, Some(dir.path().join("ca.crt")));
    endpoint.with_tls(Some(spec))
}

/// A client under the endpoint's bundle builds for `https`, and is refused
/// for `http` before any request, the loopback included; without a bundle the
/// endpoint keeps the SDK's standalone defaults.
#[tokio::test]
async fn connect_applies_the_endpoints_tls_bundle() {
    let dir = ca_dir();
    assert!(
        with_ca("https://broker.example:8443", &dir)
            .connect()
            .is_ok()
    );
    for url in ["http://127.0.0.1:8080", "http://10.0.0.1:8080"] {
        let Err(error) = with_ca(url, &dir).connect() else {
            panic!("{url} connected under an https-only bundle");
        };
        let text = error.to_string();
        assert!(text.contains("over https"), "{url}: {text}");
    }

    let absent = TlsBundleSpec::new(None, None, Some(dir.path().join("absent.crt")));
    let missing = with_ca("https://broker.example:8443", &dir).with_tls(Some(absent));
    let Err(error) = missing.connect() else {
        panic!("an unreadable ca connected");
    };
    assert!(error.to_string().starts_with("transport: tls: "), "{error}");

    let Ok(standalone) = BrokerEndpoint::parse("http://127.0.0.1:8080") else {
        panic!("the loopback URL does not parse");
    };
    assert_eq!(standalone.tls(), None);
    assert!(standalone.connect().is_ok());
}
