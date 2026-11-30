// Created: 2026-10-04 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! Retries of the service over the real `toolkit-http` transport and a mock
//! server: which operations are repeated, on what, how often, and what the
//! final error is. The pause between attempts is a millisecond, and no test
//! waits for anything but the server's answers.
//!
//! A failure that is followed by a success is scripted by the attempt
//! counter that `toolkit-http` puts on every repeated request
//! (`X-Retry-Attempt`, absent on the first attempt).
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use credstore_sdk::{DestroySelector, SecretValue, StoreKey, TenantId, ValueVersion};
use httpmock::Mock;
use httpmock::prelude::*;
use secrecy::SecretString;
use toolkit_http::RETRY_ATTEMPT_HEADER;
use uuid::Uuid;

use super::*;
use crate::config::{RetryConfig, VaultCredStorePluginConfig};
use crate::domain::test_ext::PluginErrorExt as _;
use crate::infra::http::HttpTransport;

const IDEMPOTENCY_KEY: &str = "Idempotency-Key";
const READ_OK: &str = r#"{"data":{"data":{"value":"aGk="},"metadata":{"destroyed":false}}}"#;
const PUT_OK: &str = r#"{"data":{"version":4}}"#;
const META: &str = r#"{"data":{"versions":{"1":{"destroyed":false},"2":{"destroyed":false},"3":{"destroyed":false}}}}"#;

fn config(address: String, max_attempts: u32) -> VaultCredStorePluginConfig {
    VaultCredStorePluginConfig {
        address,
        token: Some(SecretString::from("t")),
        mount: "secret".to_owned(),
        path_prefix: "credstore".to_owned(),
        retry: RetryConfig {
            max_attempts,
            base_delay_ms: 1,
        },
        ..VaultCredStorePluginConfig::default()
    }
}

fn service_at(address: String, max_attempts: u32) -> Service {
    let cfg = config(address, max_attempts);
    let transport = HttpTransport::from_config(&cfg).expect("builds");
    Service::new(Arc::new(transport), &cfg)
}

fn service(server: &MockServer, max_attempts: u32) -> Service {
    service_at(format!("http://127.0.0.1:{}", server.port()), max_attempts)
}

fn key() -> StoreKey {
    StoreKey::new(TenantId(Uuid::new_v4()), Uuid::new_v4())
}

fn vv(s: &str) -> ValueVersion {
    ValueVersion::new(s)
}

/// Mock for any request to the `kind` endpoint (`data`, `metadata` or
/// `destroy`) that answers with `status`.
fn mock_status<'a>(server: &'a MockServer, kind: &str, status: u16) -> Mock<'a> {
    server.mock(|when, then| {
        when.path_includes(format!("/v1/secret/{kind}/"));
        then.status(status);
    })
}

/// Mocks that fail the first `failures` attempts of a request to `method`
/// and `kind` with `status`, and answer the next one with `ok_status` and
/// `ok_body`.
fn script_failures_then_ok(
    server: &MockServer,
    method: &'static str,
    kind: &str,
    failures: usize,
    status: u16,
    ok_status: u16,
    ok_body: &str,
) {
    let path = format!("/v1/secret/{kind}/");
    for attempt in 0..failures {
        let path = path.clone();
        server.mock(move |when, then| {
            let when = when
                .method(method)
                .path_includes(path)
                .header("X-Vault-Token", "t");
            if attempt == 0 {
                when.header_missing(RETRY_ATTEMPT_HEADER);
            } else {
                when.header(RETRY_ATTEMPT_HEADER, attempt.to_string());
            }
            then.status(status);
        });
    }
    let body = ok_body.to_owned();
    server.mock(move |when, then| {
        when.method(method)
            .path_includes(path)
            .header("X-Vault-Token", "t")
            .header(RETRY_ATTEMPT_HEADER, failures.to_string());
        then.status(ok_status).body(body);
    });
}

/// A server that reads one request per connection and drops the connection
/// without an answer, recording what it read.
struct DroppingServer {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl DroppingServer {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = std::thread::spawn({
            let seen = Arc::clone(&seen);
            let stop = Arc::clone(&stop);
            move || {
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut conn = conn.expect("accept");
                    let mut buf = [0_u8; 8192];
                    let n = conn.read(&mut buf).unwrap_or(0);
                    seen.lock()
                        .expect("lock")
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                }
            }
        });
        Self {
            port,
            seen,
            stop,
            handle,
        }
    }

    fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Stops the server and returns the raw head of every request it got.
    fn finish(self) -> Vec<String> {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop up; the connection itself is not counted.
        drop(TcpStream::connect(("127.0.0.1", self.port)));
        self.handle.join().expect("server thread");
        self.seen.lock().expect("lock").clone()
    }
}

/// A server whose first connection gets the head of a `503` with a chunked
/// body and then silence: the body never ends and the socket stays open until
/// [`StallingServer::finish`]. Every later connection gets a `200` with the
/// body of a successful read (`READ_OK`).
struct StallingServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl StallingServer {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                // The stalled sockets are kept here, open, until the thread ends.
                let mut stalled = Vec::new();
                for (n, conn) in listener.incoming().enumerate() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut conn = conn.expect("accept");
                    let mut buf = [0_u8; 8192];
                    let _ = conn.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        conn.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nTransfer-Encoding: chunked\r\n\r\n",
                        )
                        .expect("write head");
                        conn.flush().expect("flush");
                        stalled.push(conn);
                    } else {
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{READ_OK}",
                            READ_OK.len()
                        );
                        conn.write_all(response.as_bytes()).expect("write response");
                    }
                }
            }
        });
        Self { port, stop, handle }
    }

    fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Stops the server and closes the stalled sockets.
    fn finish(self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop up; the connection itself is not served.
        drop(TcpStream::connect(("127.0.0.1", self.port)));
        self.handle.join().expect("server thread");
    }
}

/// The value of the `Idempotency-Key` header in a raw request, if any.
fn idempotency_key_of(raw: &str) -> Option<String> {
    raw.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case(IDEMPOTENCY_KEY)
            .then(|| value.trim().to_owned())
    })
}

// -- get --------------------------------------------------------------------------

#[tokio::test]
async fn get_retries_transient_failures_until_success() {
    let server = MockServer::start();
    script_failures_then_ok(&server, "GET", "data", 2, 503, 200, READ_OK);
    let got = service(&server, 3)
        .get_value(&key(), &vv("1"))
        .await
        .expect("third attempt succeeds")
        .expect("value");
    assert_eq!(got.as_bytes(), b"hi");
}

#[tokio::test]
async fn get_retries_every_transient_status_up_to_max_attempts() {
    for status in [500, 502, 503, 408, 429] {
        let server = MockServer::start();
        let mock = mock_status(&server, "data", status);
        let err = service(&server, 3)
            .get_value(&key(), &vv("1"))
            .await
            .unwrap_err();
        assert!(err.is_unavailable(), "status {status}");
        mock.assert_calls(3);
    }
}

#[tokio::test]
async fn get_recovers_after_a_transient_status() {
    for status in [500, 502, 503, 408, 429] {
        let server = MockServer::start();
        script_failures_then_ok(&server, "GET", "data", 1, status, 200, READ_OK);
        let got = service(&server, 3).get_value(&key(), &vv("1")).await;
        assert!(got.expect("recovers").is_some(), "status {status}");
    }
}

#[tokio::test]
async fn get_retries_a_dropped_connection_up_to_max_attempts() {
    let server = DroppingServer::start();
    let err = service_at(server.address(), 3)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(server.finish().len(), 3, "exactly max_attempts");
}

#[tokio::test]
async fn max_attempts_one_makes_a_single_attempt() {
    let server = MockServer::start();
    let mock = mock_status(&server, "data", 503);
    let err = service(&server, 1)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    mock.assert_calls(1);

    let dropping = DroppingServer::start();
    let err = service_at(dropping.address(), 1)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(dropping.finish().len(), 1);
}

#[tokio::test]
async fn get_does_not_retry_definite_answers() {
    for (status, body) in [
        (404, r#"{"errors":[]}"#),
        (400, r#"{"errors":["bad"]}"#),
        (403, r#"{"errors":["permission denied"]}"#),
        (401, ""),
    ] {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(GET);
            then.status(status).body(body);
        });
        drop(service(&server, 3).get_value(&key(), &vv("1")).await);
        mock.assert_calls(1);
    }
}

#[tokio::test]
async fn get_does_not_retry_not_implemented_or_insufficient_storage() {
    for status in [501, 507] {
        let server = MockServer::start();
        let mock = mock_status(&server, "data", status);
        let err = service(&server, 3)
            .get_value(&key(), &vv("1"))
            .await
            .unwrap_err();
        assert!(err.is_unavailable(), "status {status}");
        mock.assert_calls(1);
    }
}

#[tokio::test]
async fn a_retried_response_whose_body_never_ends_does_not_hang_the_call() {
    // The first answer is the head of a `503` and then nothing. The retry
    // layer must not wait for that body (`skip_drain_on_retry`): the second
    // attempt, on a new connection, gets the value. There is no timer here: if
    // the body were drained, the call would hang and the test run would time
    // out.
    let server = StallingServer::start();
    let got = service_at(server.address(), 2)
        .get_value(&key(), &vv("1"))
        .await;
    server.finish();
    let value = got.expect("second attempt succeeds").expect("value");
    assert_eq!(value.as_bytes(), b"hi");
}

#[tokio::test]
async fn forbidden_is_not_retried_and_is_credentials_rejected() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET);
        then.status(403).body(r#"{"errors":["permission denied"]}"#);
    });
    let err = service(&server, 3)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_credentials_rejected());
    mock.assert_calls(1);
}

// -- Retry-After ------------------------------------------------------------------

#[tokio::test]
async fn retry_after_of_the_last_response_reaches_the_error() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET);
        then.status(429).header("Retry-After", "120");
    });
    // One attempt: nothing is repeated, so there is no pause to wait for.
    let err = service(&server, 1)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), Some(Duration::from_secs(120)));
    mock.assert_calls(1);
}

#[tokio::test]
async fn retry_after_is_capped_at_five_minutes() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET);
        then.status(503).header("Retry-After", "86400");
    });
    let err = service(&server, 1)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert_eq!(err.retry_after(), Some(Duration::from_mins(5)));
}

// -- put --------------------------------------------------------------------------

#[tokio::test]
async fn put_is_never_retried_on_the_limit_call() {
    for status in [500, 503, 408, 429] {
        let server = MockServer::start();
        let limit = mock_status(&server, "metadata", status);
        let data = mock_status(&server, "data", 200);
        let err = service(&server, 5)
            .put_value(&key(), SecretValue::from("v"))
            .await
            .unwrap_err();
        assert!(err.is_unavailable(), "status {status}");
        limit.assert_calls(1);
        data.assert_calls(0);
    }
}

#[tokio::test]
async fn put_is_never_retried_on_the_data_write() {
    for status in [500, 503, 408, 429] {
        let server = MockServer::start();
        let limit = mock_status(&server, "metadata", 204);
        let data = mock_status(&server, "data", status);
        let err = service(&server, 5)
            .put_value(&key(), SecretValue::from("v"))
            .await
            .unwrap_err();
        assert!(err.is_unavailable(), "status {status}");
        limit.assert_calls(1);
        data.assert_calls(1);
    }
}

#[tokio::test]
async fn put_is_never_retried_after_a_dropped_connection() {
    let server = DroppingServer::start();
    let err = service_at(server.address(), 5)
        .put_value(&key(), SecretValue::from("v"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    let seen = server.finish();
    assert_eq!(seen.len(), 1, "the limit call is sent once, no write");
    assert!(idempotency_key_of(&seen[0]).is_none());
}

#[tokio::test]
async fn put_requests_carry_no_idempotency_key() {
    let server = MockServer::start();
    let with_key = server.mock(|when, then| {
        when.method(POST).header_exists(IDEMPOTENCY_KEY);
        then.status(500);
    });
    let limit = server.mock(|when, then| {
        when.method(POST)
            .path_includes("/v1/secret/metadata/")
            .header_missing(IDEMPOTENCY_KEY);
        then.status(204);
    });
    let data = server.mock(|when, then| {
        when.method(POST)
            .path_includes("/v1/secret/data/")
            .header_missing(IDEMPOTENCY_KEY);
        then.status(200).body(PUT_OK);
    });
    let version = service(&server, 3)
        .put_value(&key(), SecretValue::from("v"))
        .await
        .expect("ok");
    assert_eq!(version, vv("4"));
    with_key.assert_calls(0);
    limit.assert_calls(1);
    data.assert_calls(1);
}

#[tokio::test]
async fn put_sets_the_limit_before_writing_the_data() {
    let server = MockServer::start();
    let limit = server.mock(|when, then| {
        when.method(POST)
            .path_includes("/v1/secret/metadata/")
            .body(r#"{"max_versions":100}"#);
        then.status(204);
    });
    let data = server.mock(|when, then| {
        when.method(POST).path_includes("/v1/secret/data/");
        then.status(200).body(PUT_OK);
    });
    let version = service(&server, 3)
        .put_value(&key(), SecretValue::from("v"))
        .await
        .expect("ok");
    assert_eq!(version, vv("4"));
    limit.assert_calls(1);
    data.assert_calls(1);
}

#[tokio::test]
async fn put_forbidden_on_the_limit_call_is_credentials_rejected_without_a_write() {
    let server = MockServer::start();
    let limit = server.mock(|when, then| {
        when.path_includes("/v1/secret/metadata/");
        then.status(403).body(r#"{"errors":["permission denied"]}"#);
    });
    let data = mock_status(&server, "data", 200);
    let err = service(&server, 5)
        .put_value(&key(), SecretValue::from("v"))
        .await
        .unwrap_err();
    assert!(err.is_credentials_rejected());
    limit.assert_calls(1);
    data.assert_calls(0);
}

// -- delete_key -------------------------------------------------------------------

#[tokio::test]
async fn delete_key_retries_transient_failures() {
    let server = MockServer::start();
    script_failures_then_ok(&server, "DELETE", "metadata", 2, 503, 204, "");
    service(&server, 3)
        .delete_key_value(&key())
        .await
        .expect("ok");
}

#[tokio::test]
async fn delete_key_gives_up_after_max_attempts() {
    for status in [502, 429, 408] {
        let server = MockServer::start();
        let mock = mock_status(&server, "metadata", status);
        let err = service(&server, 3)
            .delete_key_value(&key())
            .await
            .unwrap_err();
        assert!(err.is_unavailable());
        mock.assert_calls(3);
    }
}

#[tokio::test]
async fn delete_key_retries_a_dropped_connection() {
    let server = DroppingServer::start();
    let err = service_at(server.address(), 3)
        .delete_key_value(&key())
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(server.finish().len(), 3);
}

// -- destroy ----------------------------------------------------------------------

#[tokio::test]
async fn destroy_below_retries_the_metadata_read_and_the_destroy_call() {
    let server = MockServer::start();
    script_failures_then_ok(&server, "GET", "metadata", 1, 503, 200, META);
    script_failures_then_ok(&server, "POST", "destroy", 1, 429, 204, "");
    service(&server, 3)
        .destroy_value(&key(), &DestroySelector::Below(vv("3")))
        .await
        .expect("ok");
}

#[tokio::test]
async fn destroy_attempts_are_counted_per_call_not_per_operation() {
    // Two failed metadata reads then success, then two failed destroys then
    // success: each call has its own budget of three attempts.
    let server = MockServer::start();
    script_failures_then_ok(&server, "GET", "metadata", 2, 500, 200, META);
    script_failures_then_ok(&server, "POST", "destroy", 2, 500, 204, "");
    service(&server, 3)
        .destroy_value(&key(), &DestroySelector::Below(vv("3")))
        .await
        .expect("ok");
}

#[tokio::test]
async fn destroy_exactly_retries_only_the_destroy_call() {
    let server = MockServer::start();
    let meta = mock_status(&server, "metadata", 200);
    script_failures_then_ok(&server, "POST", "destroy", 1, 503, 204, "");
    service(&server, 3)
        .destroy_value(&key(), &DestroySelector::Exactly(vv("2")))
        .await
        .expect("ok");
    meta.assert_calls(0);
}

#[tokio::test]
async fn destroy_gives_up_after_max_attempts() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST).path_includes("/v1/secret/destroy/");
        then.status(503);
    });
    let err = service(&server, 3)
        .destroy_value(&key(), &DestroySelector::Exactly(vv("2")))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    mock.assert_calls(3);
}

#[tokio::test]
async fn destroy_carries_an_idempotency_key_on_every_attempt() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path_includes("/v1/secret/destroy/")
            .header_exists(IDEMPOTENCY_KEY);
        then.status(503);
    });
    let err = service(&server, 3)
        .destroy_value(&key(), &DestroySelector::Exactly(vv("2")))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    // Every one of the three attempts matched the header condition.
    mock.assert_calls(3);
}

#[tokio::test]
async fn destroy_attempts_share_one_random_idempotency_key() {
    let server = DroppingServer::start();
    let svc = service_at(server.address(), 3);
    drop(
        svc.destroy_value(&key(), &DestroySelector::Exactly(vv("2")))
            .await,
    );
    drop(
        svc.destroy_value(&key(), &DestroySelector::Exactly(vv("2")))
            .await,
    );
    let keys: Vec<String> = server
        .finish()
        .iter()
        .map(|raw| idempotency_key_of(raw).expect("every attempt has the header"))
        .collect();
    assert_eq!(keys.len(), 6);
    assert!(keys[..3].iter().all(|k| *k == keys[0]), "{keys:?}");
    assert!(keys[3..].iter().all(|k| *k == keys[3]), "{keys:?}");
    assert_ne!(keys[0], keys[3], "a new call gets a new key");
    assert_eq!(keys[0].len(), 32);
    assert!(keys[0].bytes().all(|b| b.is_ascii_hexdigit()));
}

#[tokio::test]
async fn get_and_delete_carry_no_idempotency_key() {
    let server = DroppingServer::start();
    let svc = service_at(server.address(), 2);
    drop(svc.get_value(&key(), &vv("1")).await);
    drop(svc.delete_key_value(&key()).await);
    let seen = server.finish();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|raw| idempotency_key_of(raw).is_none()));
}

#[tokio::test]
async fn destroy_below_selects_versions_from_the_metadata_map() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path_includes("/v1/secret/metadata/");
        then.status(200).body(META);
    });
    let destroy = server.mock(|when, then| {
        when.method(POST)
            .path_includes("/v1/secret/destroy/")
            .body(r#"{"versions":[1,2]}"#);
        then.status(204);
    });
    service(&server, 3)
        .destroy_value(&key(), &DestroySelector::Below(vv("3")))
        .await
        .expect("ok");
    destroy.assert_calls(1);
}

#[tokio::test]
async fn destroy_below_with_an_empty_selection_stops_after_the_read() {
    let server = MockServer::start();
    let meta = server.mock(|when, then| {
        when.method(GET).path_includes("/v1/secret/metadata/");
        then.status(200).body(META);
    });
    let destroy = mock_status(&server, "destroy", 204);
    let svc = service(&server, 3);

    // `Below(1)`: nothing is older than version 1, so not even the read.
    svc.destroy_value(&key(), &DestroySelector::Below(vv("1")))
        .await
        .expect("ok");
    meta.assert_calls(0);

    // Version 1 is older than 2: one read, one destroy.
    svc.destroy_value(&key(), &DestroySelector::Below(vv("2")))
        .await
        .expect("ok");
    meta.assert_calls(1);
    destroy.assert_calls(1);
}
