// Created: 2026-10-03 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
use httpmock::prelude::*;
use secrecy::SecretString;

use super::*;
use crate::config::VaultTlsConfig;

fn transport_for(server: &MockServer) -> HttpTransport {
    let cfg = VaultCredStorePluginConfig {
        address: format!("http://127.0.0.1:{}", server.port()),
        token: Some(SecretString::from("test-token")),
        ..VaultCredStorePluginConfig::default()
    };
    HttpTransport::from_config(&cfg).expect("builds")
}

fn request(method: HttpMethod, server: &MockServer, json_body: Option<&str>) -> VaultRequest {
    VaultRequest {
        method,
        url: server.url("/v1/secret/data/credstore/t/r"),
        json_body: json_body.map(str::to_owned),
    }
}

#[tokio::test]
async fn sends_token_header_and_returns_status_and_body() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET)
            .path("/v1/secret/data/credstore/t/r")
            .header("X-Vault-Token", "test-token");
        then.status(404).body("gone");
    });

    let got = transport_for(&server)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("a 404 is a response, not an error");
    assert_eq!(got.status, 404);
    assert_eq!(got.body, "gone");
    mock.assert();
}

#[tokio::test]
async fn a_token_with_surrounding_whitespace_is_sent_trimmed() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", "s.tok");
        then.status(200);
    });
    let cfg = VaultCredStorePluginConfig {
        address: format!("http://127.0.0.1:{}", server.port()),
        token: Some(SecretString::from("  s.tok\n")),
        ..VaultCredStorePluginConfig::default()
    };
    let got = HttpTransport::from_config(&cfg)
        .expect("builds")
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.status, 200);
    mock.assert_calls(1);
}

#[tokio::test]
async fn sends_namespace_header_only_when_configured() {
    let server = MockServer::start();
    let with_ns = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Namespace", "team-a");
        then.status(200);
    });

    let cfg = VaultCredStorePluginConfig {
        token: Some(SecretString::from("test-token")),
        namespace: Some("team-a".to_owned()),
        ..VaultCredStorePluginConfig::default()
    };
    let transport = HttpTransport::from_config(&cfg).expect("builds");
    let got = transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.status, 200);
    with_ns.assert();
}

#[tokio::test]
async fn posts_the_json_body_with_content_type() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/v1/secret/data/credstore/t/r")
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({"data": {"value": "aGk="}}));
        then.status(200).body("{}");
    });

    let got = transport_for(&server)
        .send(request(
            HttpMethod::Post,
            &server,
            Some(r#"{"data":{"value":"aGk="}}"#),
        ))
        .await
        .expect("ok");
    assert_eq!(got.status, 200);
    mock.assert();
}

#[tokio::test]
async fn delete_verb_is_used_for_delete_requests() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(DELETE).path("/v1/secret/data/credstore/t/r");
        then.status(204);
    });

    let got = transport_for(&server)
        .send(request(HttpMethod::Delete, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.status, 204);
    mock.assert();
}

#[tokio::test]
async fn connection_refused_is_a_connect_error() {
    // Nothing listening on this port - connect must fail.
    let cfg = VaultCredStorePluginConfig {
        token: Some(SecretString::from("test-token")),
        // Windows retries a refused TCP connect for ~2 s, so a shorter request timeout fires
        // first and reports `Timeout` instead of `Connect`.
        timeout_secs: 10,
        ..VaultCredStorePluginConfig::default()
    };
    let transport = HttpTransport::from_config(&cfg).expect("builds");
    let err = transport
        .send(VaultRequest {
            method: HttpMethod::Get,
            url: "http://127.0.0.1:1/v1/secret/data/credstore/t/r".to_owned(),
            json_body: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err, TransportError::Connect);
}

#[tokio::test]
async fn a_403_is_returned_after_one_request() {
    let server = MockServer::start();
    let forbidden = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", "test-token");
        then.status(403);
    });
    let got = transport_for(&server)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("a 403 is a response");
    assert_eq!(got.status, 403);
    forbidden.assert_calls(1);
}

#[tokio::test]
async fn a_503_reaches_the_server_exactly_once() {
    for method in [HttpMethod::Get, HttpMethod::Post, HttpMethod::Delete] {
        let server = MockServer::start();
        let unavailable = server.mock(|when, then| {
            when.header("X-Vault-Token", "test-token");
            then.status(503).body("sealed");
        });
        let got = transport_for(&server)
            .send(request(method, &server, Some("{}")))
            .await
            .expect("a 503 is a response");
        assert_eq!(got.status, 503, "{method:?}");
        unavailable.assert_calls(1);
    }
}

#[test]
fn from_config_requires_a_token() {
    let err = HttpTransport::from_config(&VaultCredStorePluginConfig::default())
        .err()
        .expect("must fail");
    assert!(err.to_string().contains("`token`"), "{err}");
}

#[test]
fn from_config_rejects_an_empty_or_malformed_token_without_echoing_it() {
    for raw in ["", "   ", "s.bad\ntoken", "s.bad\u{7f}token"] {
        let cfg = VaultCredStorePluginConfig {
            token: Some(SecretString::from(raw)),
            ..VaultCredStorePluginConfig::default()
        };
        let err = HttpTransport::from_config(&cfg).err().expect("must fail");
        assert!(err.to_string().contains("`token`"), "{raw:?}: {err}");
        assert!(!err.to_string().contains("bad"), "{err}");
    }
}

#[tokio::test]
async fn plain_http_to_a_non_loopback_host_is_refused_without_validate() {
    // `validate` is not called: the transport itself refuses to send over
    // `http://` to a host that is not loopback. The check is made before any
    // connection or name lookup, so nothing reaches a server.
    let cfg = VaultCredStorePluginConfig {
        address: "http://vault.example:8200".to_owned(),
        token: Some(SecretString::from("t")),
        ..VaultCredStorePluginConfig::default()
    };
    let transport = HttpTransport::from_config(&cfg).expect("builds");
    let err = transport
        .send(VaultRequest {
            method: HttpMethod::Get,
            url: "http://vault.example:8200/v1/secret/data/credstore/t/r".to_owned(),
            json_body: None,
        })
        .await
        .expect_err("must not be sent");
    assert_eq!(err, TransportError::Other);
}

#[tokio::test]
async fn does_not_follow_redirects_with_token_or_body() {
    for (method, body) in [
        (HttpMethod::Get, None),
        (HttpMethod::Post, Some(r#"{"data":{"value":"c2VjcmV0"}}"#)),
    ] {
        let target = MockServer::start();
        let target_mock = target.mock(|when, then| {
            when.any_request();
            then.status(200).body("reached");
        });
        let origin = MockServer::start();
        origin.mock(|when, then| {
            when.any_request();
            then.status(307)
                .header("Location", target.url("/v1/secret/data/credstore/t/r"));
        });

        let got = transport_for(&origin)
            .send(request(method, &origin, body))
            .await
            .expect("a 307 is a response, not an error");
        assert_eq!(got.status, 307);
        assert_ne!(got.body, "reached");
        target_mock.assert_calls(0);
    }
}

// -- body limit, TLS files, token redaction ------------------------------------------

fn transport_with_limit(server: &MockServer, limit: usize) -> HttpTransport {
    let cfg = VaultCredStorePluginConfig {
        address: format!("http://127.0.0.1:{}", server.port()),
        token: Some(SecretString::from("test-token")),
        ..VaultCredStorePluginConfig::default()
    };
    HttpTransport::with_body_limit(&cfg, limit).expect("builds")
}

#[tokio::test]
async fn a_body_over_the_limit_is_a_failed_exchange() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(200).body("x".repeat(65));
    });
    let err = transport_with_limit(&server, 64)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .unwrap_err();
    assert_eq!(err, TransportError::Other);
}

#[tokio::test]
async fn a_body_at_the_limit_is_returned() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(200).body("x".repeat(64));
    });
    let got = transport_with_limit(&server, 64)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.body.len(), 64);
}

#[test]
fn the_default_body_limit_is_ten_mebibytes() {
    assert_eq!(MAX_RESPONSE_BYTES, 10 * 1024 * 1024);
}

fn https_config(tls: VaultTlsConfig) -> VaultCredStorePluginConfig {
    VaultCredStorePluginConfig {
        address: "https://vault.prod:8200".to_owned(),
        token: Some(SecretString::from("test-token")),
        tls: Some(tls),
        ..VaultCredStorePluginConfig::default()
    }
}

#[test]
fn a_missing_ca_file_fails_the_build() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("absent-ca.pem");
    let cfg = https_config(VaultTlsConfig {
        ca_file: Some(missing.to_string_lossy().into_owned()),
        ..VaultTlsConfig::default()
    });
    let err = HttpTransport::from_config(&cfg).err().expect("must fail");
    assert!(err.to_string().contains("tls.ca_file"), "{err}");
}

#[test]
fn a_ca_file_without_a_certificate_fails_the_build() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("ca.pem");
    std::fs::write(&path, "not a certificate").expect("write");
    let cfg = https_config(VaultTlsConfig {
        ca_file: Some(path.to_string_lossy().into_owned()),
        ..VaultTlsConfig::default()
    });
    let err = HttpTransport::from_config(&cfg).err().expect("must fail");
    assert!(err.to_string().contains("tls.ca_file"), "{err}");
}

#[test]
fn a_missing_client_certificate_file_fails_the_build() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = https_config(VaultTlsConfig {
        client_cert_file: Some(dir.path().join("c.pem").to_string_lossy().into_owned()),
        client_key_file: Some(dir.path().join("k.pem").to_string_lossy().into_owned()),
        ..VaultTlsConfig::default()
    });
    assert!(HttpTransport::from_config(&cfg).is_err());
}

#[test]
fn the_token_layer_never_prints_the_token() {
    let mut value = HeaderValue::from_static("s.very-secret");
    value.set_sensitive(true);
    let layer = TokenHeaderLayer { token: value };
    let shown = format!("{layer:?}");
    assert!(!shown.contains("s.very-secret"), "{shown}");
    let service = layer.layer(tower::service_fn(|req: Request<()>| async move {
        Ok::<_, std::convert::Infallible>(req)
    }));
    let shown = format!("{service:?}");
    assert!(!shown.contains("s.very-secret"), "{shown}");
}

#[tokio::test]
async fn the_layer_sets_the_token_as_a_sensitive_header() {
    let mut value = HeaderValue::from_static("s.very-secret");
    value.set_sensitive(true);
    let mut service =
        TokenHeaderLayer { token: value }.layer(tower::service_fn(|req: Request<()>| async move {
            Ok::<_, std::convert::Infallible>(req)
        }));
    let seen = service.call(Request::new(())).await.expect("infallible");
    let header = seen.headers().get("x-vault-token").expect("set");
    assert!(header.is_sensitive());
    assert_eq!(header.as_bytes(), b"s.very-secret");
    assert!(!format!("{:?}", seen.headers()).contains("s.very-secret"));
}
