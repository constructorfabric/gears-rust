// Created: 2026-10-03 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
use httpmock::prelude::*;
use secrecy::SecretString;

use super::*;
use crate::config::{RetryConfig, VaultTlsConfig};

fn transport_for(server: &MockServer) -> HttpTransport {
    let cfg = VaultCredStorePluginConfig {
        address: format!("http://127.0.0.1:{}", server.port()),
        token: Some(SecretString::from("test-token")),
        ..VaultCredStorePluginConfig::default()
    };
    HttpTransport::from_config(&cfg).expect("builds")
}

/// A transport that makes a single attempt, so a transient status comes back
/// as it is.
fn transport_without_retries(server: &MockServer) -> HttpTransport {
    let cfg = VaultCredStorePluginConfig {
        address: format!("http://127.0.0.1:{}", server.port()),
        token: Some(SecretString::from("test-token")),
        retry: RetryConfig {
            max_attempts: 1,
            base_delay_ms: 1,
        },
        ..VaultCredStorePluginConfig::default()
    };
    HttpTransport::from_config(&cfg).expect("builds")
}

fn request(method: HttpMethod, server: &MockServer, json_body: Option<&str>) -> VaultRequest {
    VaultRequest {
        method,
        url: server.url("/v1/secret/data/credstore/t/r"),
        json_body: json_body.map(str::to_owned),
        idempotent: method != HttpMethod::Post,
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
            idempotent: true,
        })
        .await
        .unwrap_err();
    assert_eq!(err, TransportError::Connect);
}

// -- 403: token re-read -----------------------------------------------------------

fn file_transport(server: &MockServer, path: &std::path::Path) -> HttpTransport {
    let cfg = VaultCredStorePluginConfig {
        address: format!("http://127.0.0.1:{}", server.port()),
        token_file: Some(path.to_string_lossy().into_owned()),
        ..VaultCredStorePluginConfig::default()
    };
    HttpTransport::from_config(&cfg).expect("builds")
}

/// A `403` for `old`, a `200` for `new`: Vault after the old token was revoked.
fn mock_rotation<'a>(
    server: &'a MockServer,
    old: &str,
    new: &str,
) -> (httpmock::Mock<'a>, httpmock::Mock<'a>) {
    let rejected = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", old);
        then.status(403)
            .json_body(serde_json::json!({"errors": ["permission denied"]}));
    });
    let accepted = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", new);
        then.status(200).body("ok");
    });
    (rejected, accepted)
}

#[tokio::test]
async fn forbidden_re_reads_the_token_file_and_retries_once_with_the_new_token() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("token");
    std::fs::write(&path, "s.old\n").expect("write");
    let (rejected, accepted) = mock_rotation(&server, "s.old", "s.new");
    let transport = file_transport(&server, &path);

    // First request: the old token works (nothing rotated yet).
    let first = server.mock(|when, then| {
        when.method(POST).header("X-Vault-Token", "s.old");
        then.status(200).body("first");
    });
    let got = transport
        .send(request(HttpMethod::Post, &server, Some("{}")))
        .await
        .expect("ok");
    assert_eq!((got.status, got.body.as_str()), (200, "first"));
    first.assert();

    // A sidecar rewrites the file and the old token is revoked.
    std::fs::write(&path, "s.new\n").expect("write");
    let got = transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!((got.status, got.body.as_str()), (200, "ok"));
    rejected.assert_calls(1);
    accepted.assert_calls(1);

    // The new token is cached: the next request does not hit the 403 again.
    transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    rejected.assert_calls(1);
    accepted.assert_calls(2);
}

#[tokio::test]
async fn forbidden_retry_resends_the_body() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("token");
    std::fs::write(&path, "s.old").expect("write");
    let transport = file_transport(&server, &path);
    // Prime the cache with the old token, then rotate.
    let mut prime = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", "s.old");
        then.status(200);
    });
    transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    prime.assert();
    prime.delete();
    std::fs::write(&path, "s.new").expect("write");

    let rejected = server.mock(|when, then| {
        when.method(POST).header("X-Vault-Token", "s.old");
        then.status(403);
    });
    let accepted = server.mock(|when, then| {
        when.method(POST)
            .header("X-Vault-Token", "s.new")
            .json_body(serde_json::json!({"data": {"value": "aGk="}}));
        then.status(200).body("written");
    });
    let got = transport
        .send(request(
            HttpMethod::Post,
            &server,
            Some(r#"{"data":{"value":"aGk="}}"#),
        ))
        .await
        .expect("ok");
    assert_eq!((got.status, got.body.as_str()), (200, "written"));
    rejected.assert();
    accepted.assert();
}

#[tokio::test]
async fn forbidden_with_an_unchanged_token_file_is_returned_after_one_request() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("token");
    std::fs::write(&path, "s.same").expect("write");
    let forbidden = server.mock(|when, then| {
        when.method(GET);
        then.status(403);
    });
    let got = file_transport(&server, &path)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("a 403 is a response");
    assert_eq!(got.status, 403);
    forbidden.assert_calls(1);
}

#[tokio::test]
async fn forbidden_twice_is_returned_and_never_retried_a_second_time() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("token");
    std::fs::write(&path, "s.old").expect("write");
    let transport = file_transport(&server, &path);
    // Both tokens are rejected.
    let forbidden = server.mock(|when, then| {
        when.method(GET);
        then.status(403);
    });
    transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("first read of the file, 403, same token");
    forbidden.assert_calls(1);

    std::fs::write(&path, "s.new").expect("write");
    let got = transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("a 403 is a response");
    assert_eq!(got.status, 403, "the retry's 403 is final");
    forbidden.assert_calls(3);
}

#[tokio::test]
async fn forbidden_with_an_inline_token_is_not_retried() {
    let server = MockServer::start();
    let forbidden = server.mock(|when, then| {
        when.method(GET);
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
async fn forbidden_with_an_unreadable_token_file_is_returned() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("token");
    std::fs::write(&path, "s.old").expect("write");
    let transport = file_transport(&server, &path);
    let prime = server.mock(|when, then| {
        when.method(GET);
        then.status(403);
    });
    // Remove the file after the first read: the re-read fails.
    transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    std::fs::remove_file(&path).expect("remove");
    let got = transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("a 403 is a response");
    assert_eq!(got.status, 403);
    prime.assert_calls(2);
}

#[tokio::test]
async fn a_missing_token_file_is_a_credentials_error_and_sends_nothing() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200);
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let transport = file_transport(&server, &dir.path().join("missing"));
    let err = transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .unwrap_err();
    assert_eq!(err, TransportError::Credentials);
    any.assert_calls(0);
}

#[tokio::test]
async fn a_token_file_that_appears_later_is_used() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", "s.late");
        then.status(200);
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("token");
    let transport = file_transport(&server, &path);
    assert_eq!(
        transport
            .send(request(HttpMethod::Get, &server, None))
            .await
            .unwrap_err(),
        TransportError::Credentials
    );
    std::fs::write(&path, "s.late\n").expect("write");
    let got = transport
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.status, 200);
    mock.assert();
}

#[test]
fn from_config_requires_exactly_one_token_source() {
    assert!(HttpTransport::from_config(&VaultCredStorePluginConfig::default()).is_err());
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
            idempotent: true,
        })
        .await
        .expect_err("must not be sent");
    assert_eq!(err, TransportError::Other);
}

#[tokio::test]
async fn token_source_is_reported_for_logging() {
    let cfg = VaultCredStorePluginConfig {
        token: Some(SecretString::from("t")),
        ..VaultCredStorePluginConfig::default()
    };
    assert_eq!(
        HttpTransport::from_config(&cfg)
            .expect("builds")
            .token_source(),
        "token"
    );
}

// -- Retry-After -------------------------------------------------------------------

#[tokio::test]
async fn retry_after_in_seconds_is_parsed() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(503).header("Retry-After", " 7 ");
    });
    let got = transport_without_retries(&server)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.retry_after, Some(Duration::from_secs(7)));
}

#[tokio::test]
async fn retry_after_is_capped_and_http_date_is_understood() {
    let server = MockServer::start();
    let transport = transport_without_retries(&server);
    for (header, expected) in [
        ("86400", Some(Duration::from_mins(5))),
        // A date far in the future is capped like seconds.
        (
            "Fri, 31 Dec 2100 23:59:59 GMT",
            Some(Duration::from_mins(5)),
        ),
        // A date in the past is no hint.
        ("Wed, 21 Oct 2015 07:28:00 GMT", None),
        ("-5", None),
        ("soon", None),
    ] {
        let mut mock = server.mock(|when, then| {
            when.method(GET);
            then.status(429).header("Retry-After", header);
        });
        let got = transport
            .send(request(HttpMethod::Get, &server, None))
            .await
            .expect("ok");
        assert_eq!(got.retry_after, expected, "{header}");
        mock.delete();
    }
}

#[tokio::test]
async fn no_retry_after_header_is_none() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(200);
    });
    let got = transport_for(&server)
        .send(request(HttpMethod::Get, &server, None))
        .await
        .expect("ok");
    assert_eq!(got.retry_after, None);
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
fn the_token_extension_never_prints_the_token() {
    let mut value = HeaderValue::from_static("s.very-secret");
    value.set_sensitive(true);
    let shown = format!("{:?}", TokenExtension(value));
    assert!(!shown.contains("s.very-secret"), "{shown}");
}

#[tokio::test]
async fn the_layer_moves_the_token_into_a_sensitive_header() {
    let mut value = HeaderValue::from_static("s.very-secret");
    value.set_sensitive(true);
    let mut request = Request::new(());
    request.extensions_mut().insert(TokenExtension(value));
    let mut service = TokenHeaderLayer.layer(tower::service_fn(|req: Request<()>| async move {
        Ok::<_, std::convert::Infallible>(req)
    }));
    let seen = service.call(request).await.expect("infallible");
    let header = seen.headers().get("x-vault-token").expect("set");
    assert!(header.is_sensitive());
    assert_eq!(header.as_bytes(), b"s.very-secret");
    assert!(seen.extensions().get::<TokenExtension>().is_none());
    assert!(!format!("{:?}", seen.headers()).contains("s.very-secret"));
}

// -- retry settings ---------------------------------------------------------------

fn retry_for(max_attempts: u32, base_delay_ms: u64) -> toolkit_http::RetryConfig {
    retry_config(&RetryConfig {
        max_attempts,
        base_delay_ms,
    })
}

#[test]
fn retries_are_one_less_than_attempts() {
    assert_eq!(retry_for(1, 100).max_retries, 0);
    assert_eq!(retry_for(3, 100).max_retries, 2);
    assert_eq!(retry_for(10, 100).max_retries, 9);
    // Not accepted by config validation; still never underflows.
    assert_eq!(retry_for(0, 100).max_retries, 0);
}

#[test]
fn backoff_doubles_from_the_base_up_to_the_cap_with_jitter() {
    let backoff = retry_for(5, 100).backoff;
    assert_eq!(backoff.initial, Duration::from_millis(100));
    assert_eq!(backoff.max, Duration::from_secs(2));
    assert!((backoff.multiplier - 2.0).abs() < f64::EPSILON);
    assert!(backoff.jitter);
    // A base above the cap (not accepted by config validation) is clamped.
    assert_eq!(retry_for(3, 60_000).backoff.initial, Duration::from_secs(2));
}

#[test]
fn too_many_requests_retries_only_idempotent_calls_and_retry_after_is_honoured() {
    let cfg = retry_for(3, 100);
    assert!(cfg.always_retry.is_empty());
    for trigger in [
        RetryTrigger::TransportError,
        RetryTrigger::Timeout,
        RetryTrigger::REQUEST_TIMEOUT,
        RetryTrigger::INTERNAL_SERVER_ERROR,
        RetryTrigger::BAD_GATEWAY,
        RetryTrigger::SERVICE_UNAVAILABLE,
        RetryTrigger::GATEWAY_TIMEOUT,
        RetryTrigger::TOO_MANY_REQUESTS,
    ] {
        assert!(cfg.idempotent_retry.contains(&trigger), "{trigger:?}");
    }
    // `Retry-After` sets the pause (capped by `toolkit-http` at the backoff
    // ceiling); a retried response body is not drained.
    assert!(!cfg.ignore_retry_after);
    assert!(cfg.skip_drain_on_retry);
}
