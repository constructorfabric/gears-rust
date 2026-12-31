//! `ConnectFilter`: the client connects only to addresses the filter allows.
#![cfg(not(feature = "fips"))]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use httpmock::prelude::*;
use toolkit_http::{
    ConnectFilter, ExplicitProxy, HttpClient, HttpClientBuilder, HttpClientConfig, HttpError,
    RedirectConfig,
};

/// Refuses the ports listed in `denied` (every port when `None`) and records
/// each question it was asked.
#[derive(Default)]
struct PortFilter {
    denied: Option<Vec<u16>>,
    asked: Mutex<Vec<(String, SocketAddr)>>,
}

impl PortFilter {
    fn deny_all() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn deny_ports(ports: &[u16]) -> Arc<Self> {
        Arc::new(Self {
            denied: Some(ports.to_vec()),
            asked: Mutex::default(),
        })
    }

    fn asked(&self) -> Vec<(String, SocketAddr)> {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl ConnectFilter for PortFilter {
    fn check(&self, host: &str, addr: &SocketAddr) -> Result<(), String> {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((host.to_owned(), *addr));
        match &self.denied {
            Some(ports) if !ports.contains(&addr.port()) => Ok(()),
            _ => Err("test policy".to_owned()),
        }
    }
}

/// A client with the default retry policy (transport errors are retried), so
/// a refusal that was retried would show as repeated questions.
fn client(
    filter: Arc<PortFilter>,
    redirect: RedirectConfig,
) -> Result<HttpClient, toolkit_http::HttpError> {
    let mut config = HttpClientConfig::for_testing();
    config.retry = HttpClientConfig::token_endpoint().retry;
    config.redirect = redirect;
    HttpClientBuilder::with_config(config)
        .connect_filter(filter)
        .build()
}

fn assert_denied(err: &HttpError, expected_host: &str) {
    match err {
        HttpError::ConnectDenied { host, reason, .. } => {
            assert_eq!(host, expected_host);
            assert_eq!(reason, "test policy");
        }
        other => panic!("expected ConnectDenied, got: {other:?}"),
    }
}

#[tokio::test]
async fn an_ip_literal_the_filter_refuses_is_not_dialed_or_retried() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.any_request();
        then.status(200);
    });
    let filter = PortFilter::deny_all();
    let client = client(filter.clone(), RedirectConfig::default()).unwrap();

    let err = client
        .get(&format!("http://127.0.0.1:{}/x", server.port()))
        .send()
        .await
        .unwrap_err();

    assert_denied(&err, "127.0.0.1");
    assert_eq!(mock.calls(), 0);
    // Asked once: a refusal is not retried.
    assert_eq!(
        filter.asked(),
        vec![(
            "127.0.0.1".to_owned(),
            SocketAddr::from(([127, 0, 0, 1], server.port()))
        )]
    );
}

#[tokio::test]
async fn a_name_is_judged_by_the_addresses_it_resolves_to() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.any_request();
        then.status(200);
    });
    let filter = PortFilter::deny_all();
    let client = client(filter.clone(), RedirectConfig::default()).unwrap();

    let err = client
        .get(&format!("http://localhost:{}/x", server.port()))
        .send()
        .await
        .unwrap_err();

    assert_denied(&err, "localhost");
    assert_eq!(mock.calls(), 0);
    let asked = filter.asked();
    assert!(!asked.is_empty());
    assert!(
        asked
            .iter()
            .all(|(host, addr)| host == "localhost" && addr.ip().is_loopback()),
        "{asked:?}"
    );
}

#[tokio::test]
async fn an_ipv6_literal_reaches_the_filter_without_brackets() {
    let filter = PortFilter::deny_all();
    let client = client(filter.clone(), RedirectConfig::default()).unwrap();

    let err = client.get("http://[::1]:9/x").send().await.unwrap_err();

    assert_denied(&err, "::1");
    assert_eq!(
        filter.asked(),
        vec![("::1".to_owned(), "[::1]:9".parse().unwrap())]
    );
}

#[tokio::test]
async fn an_allowed_address_is_dialed() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET).path("/x");
        then.status(200).body("ok");
    });
    let filter = PortFilter::deny_ports(&[]);
    let client = client(filter.clone(), RedirectConfig::default()).unwrap();

    let body = client
        .get(&format!("http://localhost:{}/x", server.port()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert_eq!(body, "ok");
    assert_eq!(mock.calls(), 1);
    assert!(!filter.asked().is_empty());
}

#[tokio::test]
async fn a_redirect_target_goes_through_the_filter() {
    let internal = MockServer::start();
    let internal_mock = internal.mock(|when, then| {
        when.any_request();
        then.status(200);
    });
    let public = MockServer::start();
    let location = format!("http://127.0.0.1:{}/secret", internal.port());
    public.mock(|when, then| {
        when.method(GET).path("/x");
        then.status(302).header("location", &location);
    });
    let filter = PortFilter::deny_ports(&[internal.port()]);
    // Cross-origin redirects allowed, so only the filter stands in the way.
    let client = client(filter, RedirectConfig::permissive()).unwrap();

    let err = client
        .get(&format!("http://127.0.0.1:{}/x", public.port()))
        .send()
        .await
        .unwrap_err();

    assert_denied(&err, "127.0.0.1");
    assert_eq!(internal_mock.calls(), 0);
}

#[test]
fn a_filter_with_an_outbound_proxy_fails_to_build() {
    let result = HttpClientBuilder::with_config(HttpClientConfig::for_testing())
        .connect_filter(PortFilter::deny_all())
        .outbound_proxy(ExplicitProxy::all("http://127.0.0.1:3128"))
        .build();

    assert!(
        matches!(result, Err(HttpError::InvalidConfig(_))),
        "a proxy dials the destination itself, so the filter cannot hold"
    );
}
