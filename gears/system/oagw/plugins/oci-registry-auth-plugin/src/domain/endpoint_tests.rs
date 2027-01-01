use super::*;

fn hosts(entries: &[&str]) -> anyhow::Result<TokenHosts> {
    TokenHosts::parse(&entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>())
}

fn config(entries: &[(&str, &str)]) -> HashMap<String, String> {
    let mut config: HashMap<String, String> = [
        ("token_endpoint", "https://auth.example.com/token"),
        ("username_ref", "cred://user"),
        ("password_ref", "cred://pass"),
    ]
    .into_iter()
    .chain(entries.iter().copied())
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    config.retain(|_, v| v != "-");
    config
}

#[test]
fn allowlist_entries_are_hosts_with_an_optional_port() {
    hosts(&[
        "auth.example.com",
        "AUTH.example.com:8443",
        "[::1]:5000",
        "10.0.0.1",
    ])
    .unwrap();
    for bad in [
        "",
        "https://auth.example.com",
        "auth.example.com/",
        "auth.example.com/token",
        "*.example.com",
        "user@auth.example.com",
        "auth.example.com?x",
        "auth.example.com#x",
        "auth example.com",
        "auth.example.com:99999",
    ] {
        assert!(hosts(&[bad]).is_err(), "{bad:?}");
    }
}

/// HTTPS only, and only to a listed host and port. Look-alikes that a string
/// comparison would let through are refused.
#[test]
fn only_https_to_a_listed_host_is_accepted() {
    let allowed = hosts(&["auth.example.com", "harbor.internal:8443"]).unwrap();
    for ok in [
        "https://auth.example.com/token",
        "https://AUTH.EXAMPLE.COM:443/token",
        "https://auth.example.com./token",
        "https://harbor.internal:8443/service/token",
    ] {
        let config = config(&[("token_endpoint", ok)]);
        ExchangeConfig::parse(&config, &allowed).expect(ok);
    }
    for bad in [
        "-",
        "",
        "auth.example.com/token",
        "http://auth.example.com/token",
        "ftp://auth.example.com/token",
        "https://auth.example.com:8443/token",
        "https://harbor.internal/token",
        "https://evil.example.com/token",
        "https://auth.example.com.evil.com/token",
        "https://evil.com/auth.example.com",
        "https://auth.example.com@evil.com/token",
        "https://evil.com\\@auth.example.com/token",
        "https://user:pw@auth.example.com/token",
        "https://auth.example.com/token?service=x",
        "https://auth.example.com/token#x",
        "https://127.0.0.1/token",
    ] {
        let config = config(&[("token_endpoint", bad)]);
        let violation = ExchangeConfig::parse(&config, &allowed).expect_err(bad);
        assert_eq!(violation.field(), "auth.config.token_endpoint", "{bad}");
    }
}

#[test]
fn an_empty_allowlist_allows_nothing() {
    let config = config(&[]);
    assert!(ExchangeConfig::parse(&config, &hosts(&[]).unwrap()).is_err());
}

#[test]
fn the_other_keys_are_checked() {
    let allowed = hosts(&["auth.example.com"]).unwrap();
    let ok = config(&[("service", "registry.example.com")]);
    let parsed = ExchangeConfig::parse(&ok, &allowed).unwrap();
    assert_eq!(parsed.service, Some("registry.example.com"));
    for (key, value) in [
        ("service", ""),
        ("service", "a\nb"),
        ("username_ref", "-"),
        ("password_ref", "-"),
    ] {
        let config = config(&[(key, value)]);
        let violation = ExchangeConfig::parse(&config, &allowed).unwrap_err();
        assert_eq!(violation.field(), format!("auth.config.{key}"));
    }
}
