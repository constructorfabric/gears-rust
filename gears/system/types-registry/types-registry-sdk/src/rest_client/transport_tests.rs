//! The per-attempt bound of [`Transport::exchange`], against a registry that accepts
//! the connection and never answers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::net::TcpListener;
use toolkit_contract::runtime::config::{ClientConfig, RetryConfig};
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_http::{HttpClient, TransportSecurity};

use super::{Credential, Transport};

const ATTEMPT: Duration = Duration::from_millis(100);

/// A listener that accepts every connection and holds it open unanswered; the count
/// is how many connections it accepted.
async fn silent_registry() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((connection, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(connection);
        }
    });
    (base_url, accepted)
}

/// Each attempt of a hung exchange ends at the configured timeout and is retried; the
/// HTTP client's own timeout here is an hour, far past the test's 10s backstop, so only
/// the exchange's bound can end an attempt in time.
#[tokio::test]
async fn a_hung_attempt_times_out_and_is_retried() {
    let (base_url, accepted) = silent_registry().await;
    let config = ClientConfig::new(base_url)
        .with_timeout(ATTEMPT)
        .with_retry(RetryConfig {
            max_attempts: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
            multiplier: 1.0,
        });
    let http = HttpClient::builder()
        .retry(None)
        .transport(TransportSecurity::AllowInsecureHttp)
        .timeout(Duration::from_secs(3600))
        .build()
        .expect("an HTTP client");
    let transport = Transport::with_http_client(http, "/registry", config);
    let url = transport.url("/entities");

    let exchange = transport.exchange("list_entities", Credential::Bearer(None), |http| {
        Ok(http.get(&url))
    });
    let error = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .expect("bounded by its attempts")
        .err()
        .expect("a silent registry never answers");

    assert!(
        matches!(error, TransportError::Timeout(after) if after == ATTEMPT),
        "{error:?}"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        2,
        "one connection per attempt"
    );
}

/// A registry behind a gateway that answers every request with `response`, a raw
/// HTTP/1.1 response; the count is how many requests it answered.
async fn gateway(response: String) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let answered = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&answered);
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            let response = response.clone();
            tokio::spawn(async move {
                // A GET has no body: the request ends at the blank line.
                let mut request = Vec::new();
                let mut buf = [0_u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match connection.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                drop(connection.write_all(response.as_bytes()).await);
            });
        }
    });
    (base_url, answered)
}

/// Text a gateway puts in its body; it must not reach the registry's caller.
const GATEWAY_TEXT: &str = "nginx: limit_req zone=registry";

/// A gateway's `status` answer with `GATEWAY_TEXT` as a plain-text body; `headers` are
/// extra header lines, each ending in CRLF.
fn plain_text(status: &str, headers: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{GATEWAY_TEXT}",
        GATEWAY_TEXT.len()
    )
}

/// One `list_entities` through the tenant REST client, with `attempts` attempts and no
/// backoff; what the caller gets.
async fn list_through(base_url: String, attempts: u32) -> toolkit_canonical_errors::CanonicalError {
    use crate::contract::TypesRegistryApi as _;
    use crate::models::ListEntitiesRequest;
    use toolkit_security::SecurityContext;

    let config = ClientConfig::new(base_url)
        .with_timeout(ATTEMPT)
        .with_retry(RetryConfig {
            max_attempts: attempts,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
            multiplier: 1.0,
        });
    let http = HttpClient::builder()
        .retry(None)
        .transport(TransportSecurity::AllowInsecureHttp)
        .build()
        .expect("an HTTP client");
    let client = super::super::TypesRegistryApiRestClient::with_http_client(http, config);
    let ctx = SecurityContext::anonymous();
    let call = client.list_entities(&ctx, ListEntitiesRequest::default());
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("bounded by its attempts")
        .expect_err("the gateway never lets a request through")
}

fn assert_no_gateway_text(error: &toolkit_canonical_errors::CanonicalError) {
    let wire = serde_json::to_string(
        &toolkit_canonical_errors::Problem::from_error(error).expect("a problem"),
    )
    .expect("serializable");
    assert!(
        !wire.contains("nginx"),
        "gateway text reached the caller: {wire}"
    );
}

/// A throttling gateway's plain-text 429 reaches the caller as `ResourceExhausted`
/// with the gateway's `Retry-After`, after the transport has spent its attempts.
#[tokio::test]
async fn a_throttling_gateway_is_resource_exhausted_with_its_hint() {
    let (base_url, answered) =
        gateway(plain_text("429 Too Many Requests", "Retry-After: 7\r\n")).await;

    let error = list_through(base_url, 2).await;

    assert!(
        matches!(
            error,
            toolkit_canonical_errors::CanonicalError::ResourceExhausted { .. }
        ),
        "{error:?}"
    );
    assert_eq!(error.retry_after_seconds(), Some(7));
    assert_no_gateway_text(&error);
    assert_eq!(answered.load(Ordering::SeqCst), 2, "429 is retried");
}

#[tokio::test]
async fn a_gateway_503_keeps_the_full_hint_after_transport_retries() {
    let (base_url, answered) =
        gateway(plain_text("503 Service Unavailable", "Retry-After: 7\r\n")).await;

    let error = list_through(base_url, 2).await;

    assert!(matches!(
        error,
        toolkit_canonical_errors::CanonicalError::ServiceUnavailable { .. }
    ));
    assert_eq!(error.retry_after_seconds(), Some(7));
    assert_no_gateway_text(&error);
    assert_eq!(answered.load(Ordering::SeqCst), 2);
}

/// An empty 429 with no hint is still throttling, with no retry hint.
#[tokio::test]
async fn an_empty_throttling_answer_has_no_hint() {
    let (base_url, _) = gateway(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_owned(),
    )
    .await;

    let error = list_through(base_url, 1).await;

    assert!(
        matches!(
            error,
            toolkit_canonical_errors::CanonicalError::ResourceExhausted { .. }
        ),
        "{error:?}"
    );
    assert_eq!(error.retry_after_seconds(), None);
}

/// A gateway timeout reaches the caller as `DeadlineExceeded`.
#[tokio::test]
async fn a_gateway_timeout_is_deadline_exceeded() {
    let (base_url, _) = gateway(plain_text("504 Gateway Timeout", "")).await;

    let error = list_through(base_url, 1).await;

    assert!(
        matches!(
            error,
            toolkit_canonical_errors::CanonicalError::DeadlineExceeded { .. }
        ),
        "{error:?}"
    );
    assert_no_gateway_text(&error);
}

/// A registry that never answers reaches the caller as `DeadlineExceeded`, not as an
/// internal fault.
#[tokio::test]
async fn a_hung_registry_is_deadline_exceeded() {
    let (base_url, _) = silent_registry().await;

    let error = list_through(base_url, 1).await;

    assert!(
        matches!(
            error,
            toolkit_canonical_errors::CanonicalError::DeadlineExceeded { .. }
        ),
        "{error:?}"
    );
}
