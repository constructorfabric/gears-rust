// Created: 2026-10-04 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! Failures of the service over the real `toolkit-http` transport and a mock
//! server: every call makes exactly one attempt, whatever the answer, and the
//! error is classified from that single answer. No test waits for anything but
//! the server's answers.
use std::io::Read as _;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use credstore_sdk::{DestroySelector, SecretValue, StoreKey, TenantId, ValueVersion};
use httpmock::Mock;
use httpmock::prelude::*;
use secrecy::SecretString;
use uuid::Uuid;

use super::*;
use crate::config::VaultCredStorePluginConfig;
use crate::domain::test_ext::PluginErrorExt as _;
use crate::infra::http::HttpTransport;

const TOKEN: &str = "t";

fn service_at(address: String) -> Service {
    let cfg = VaultCredStorePluginConfig {
        address,
        token: Some(SecretString::from(TOKEN)),
        mount: "secret".to_owned(),
        path_prefix: "credstore".to_owned(),
        ..VaultCredStorePluginConfig::default()
    };
    let transport = HttpTransport::from_config(&cfg).expect("builds");
    Service::new(Arc::new(transport), &cfg)
}

fn service(server: &MockServer) -> Service {
    service_at(format!("http://127.0.0.1:{}", server.port()))
}

fn key() -> StoreKey {
    StoreKey::new(TenantId(Uuid::new_v4()), Uuid::new_v4())
}

fn vv(s: &str) -> ValueVersion {
    ValueVersion::new(s)
}

/// Mock for any request with `method` to the `kind` endpoint (`data`,
/// `metadata` or `destroy`) that carries the plugin's token and answers with
/// `status`.
fn mock_status<'a>(server: &'a MockServer, method: Method, kind: &str, status: u16) -> Mock<'a> {
    server.mock(|when, then| {
        when.method(method)
            .path_includes(format!("/v1/secret/{kind}/"))
            .header("X-Vault-Token", TOKEN);
        then.status(status);
    })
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

#[tokio::test]
async fn get_makes_one_attempt_on_every_unavailable_status() {
    for status in [503_u16, 500, 502, 504, 408, 429] {
        let server = MockServer::start();
        let mock = mock_status(&server, GET, "data", status);
        let err = service(&server)
            .get_value(&key(), &vv("1"))
            .await
            .unwrap_err();
        assert!(err.is_unavailable(), "status {status}");
        assert_eq!(err.retry_after(), None, "status {status}");
        mock.assert_calls(1);
    }
}

#[tokio::test]
async fn get_on_429_with_retry_after_makes_one_attempt_and_passes_no_hint() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", TOKEN);
        then.status(429).header("Retry-After", "30");
    });
    let err = service(&server)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), None);
    mock.assert_calls(1);
}

#[tokio::test]
async fn get_on_a_redirect_is_unavailable_and_the_location_is_not_requested() {
    let target = MockServer::start();
    let target_mock = target.mock(|when, then| {
        when.any_request();
        then.status(200).body("reached");
    });
    let origin = MockServer::start();
    let location = target.url("/v1/secret/data/credstore/t/r");
    let origin_mock = origin.mock(|when, then| {
        when.method(GET).header("X-Vault-Token", TOKEN);
        then.status(307).header("Location", location);
    });
    let err = service(&origin)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), None);
    assert!(err.to_string().contains("redirect"), "{err}");
    origin_mock.assert_calls(1);
    target_mock.assert_calls(0);
}

#[tokio::test]
async fn get_on_403_makes_one_attempt_and_is_credentials_rejected() {
    let server = MockServer::start();
    let mock = mock_status(&server, GET, "data", 403);
    let err = service(&server)
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_credentials_rejected());
    mock.assert_calls(1);
}

#[tokio::test]
async fn put_on_503_makes_one_attempt() {
    let server = MockServer::start();
    let limit = mock_status(&server, POST, "metadata", 204);
    let write = mock_status(&server, POST, "data", 503);
    let err = service(&server)
        .put_value(&key(), SecretValue::from("v"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), None);
    limit.assert_calls(1);
    write.assert_calls(1);
}

#[tokio::test]
async fn put_on_503_of_the_limit_call_makes_one_attempt_and_writes_nothing() {
    let server = MockServer::start();
    let limit = mock_status(&server, POST, "metadata", 503);
    let write = mock_status(&server, POST, "data", 200);
    let err = service(&server)
        .put_value(&key(), SecretValue::from("v"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    limit.assert_calls(1);
    write.assert_calls(0);
}

#[tokio::test]
async fn delete_key_on_503_makes_one_attempt() {
    let server = MockServer::start();
    let mock = mock_status(&server, DELETE, "metadata", 503);
    let err = service(&server).delete_key_value(&key()).await.unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), None);
    mock.assert_calls(1);
}

#[tokio::test]
async fn destroy_on_503_makes_one_attempt() {
    let server = MockServer::start();
    let mock = mock_status(&server, POST, "destroy", 503);
    let err = service(&server)
        .destroy_value(&key(), &DestroySelector::Exactly(vv("2")))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), None);
    mock.assert_calls(1);
}

#[tokio::test]
async fn destroy_below_on_503_of_the_metadata_read_makes_one_attempt() {
    let server = MockServer::start();
    let read = mock_status(&server, GET, "metadata", 503);
    let destroy = mock_status(&server, POST, "destroy", 204);
    let err = service(&server)
        .destroy_value(&key(), &DestroySelector::Below(vv("3")))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    read.assert_calls(1);
    destroy.assert_calls(0);
}

#[tokio::test]
async fn a_dropped_connection_is_unavailable_after_one_attempt() {
    let server = DroppingServer::start();
    let err = service_at(server.address())
        .get_value(&key(), &vv("1"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.retry_after(), None);
    assert_eq!(server.finish().len(), 1, "exactly one attempt");
}

#[tokio::test]
async fn a_dropped_connection_on_put_is_unavailable_after_one_attempt() {
    let server = DroppingServer::start();
    let err = service_at(server.address())
        .put_value(&key(), SecretValue::from("v"))
        .await
        .unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(server.finish().len(), 1, "exactly one attempt");
}
