//! WebSocket sessions through the in-process SDK (`proxy_request`), #6126.
//!
//! Each test drives the public SDK surface against a local upstream: the
//! pipeline the handshake goes through, the upstream's refusals, taking the
//! session from the 101, and the session's lifecycle.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use http::StatusCode;
use oagw_sdk::api::{BodyTruncated, ErrorSource};
use oagw_sdk::ws::{WebSocketHandshake, WebSocketTunnel, WebSocketUpgradeError};
use oagw_sdk::{
    AuthConfig, Body, CreateRouteRequest, CreateUpstreamRequest, Endpoint, HTTP_PROTOCOL_ID,
    HeadersConfig, HttpMatch, HttpMethod, MatchRules, PassthroughMode, PathSuffixMode,
    RequestHeaderRules, Scheme, Server, SharingMode, StreamingError, WebSocketCloseFrame,
    WebSocketMessage, WebSocketStream,
};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::{self, Message, protocol::Role};
use toolkit_canonical_errors::CanonicalError;

use crate::infra::proxy::websocket::websocket_tests::SessionRecorder;
use crate::test_support::{
    APIKEY_AUTH_PLUGIN_ID, AppHarness, DenyingAuthZResolverClient, MockBody, MockGuard,
    MockResponse, OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
};

// ---------------------------------------------------------------------------
// A raw upstream
// ---------------------------------------------------------------------------

/// A loopback upstream that reads each request head and hands it, with the
/// connection, to `respond`. Records the heads and counts connections.
struct RawUpstream {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
}

impl RawUpstream {
    async fn start<F, Fut>(respond: F) -> Self
    where
        F: Fn(String, TcpStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let respond = Arc::new(respond);
        let (h, c) = (Arc::clone(&heads), Arc::clone(&connections));
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                c.fetch_add(1, Ordering::SeqCst);
                let (h, respond) = (Arc::clone(&h), Arc::clone(&respond));
                tokio::spawn(async move {
                    let Some(head) = read_head(&mut tcp).await else {
                        return;
                    };
                    h.lock().push(head.clone());
                    respond(head, tcp).await;
                });
            }
        });
        Self {
            port,
            heads,
            connections,
        }
    }

    fn server(&self) -> Server {
        Server {
            endpoints: vec![Endpoint {
                scheme: Scheme::Http,
                host: "127.0.0.1".into(),
                port: self.port,
            }],
        }
    }

    fn head(&self) -> String {
        self.heads
            .lock()
            .last()
            .cloned()
            .expect("a request reached the upstream")
    }
}

async fn read_head(tcp: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if tcp.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// The value of header `name` in a request head (first one).
fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_owned())
    })
}

/// Answer the handshake with 101 and `extra` header lines, followed in the
/// same write by `first` (bytes sent together with the 101 head).
async fn switch(tcp: &mut TcpStream, head: &str, extra: &str, first: &[u8]) {
    let key = header(head, "sec-websocket-key").expect("a key");
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let mut out = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
    )
    .into_bytes();
    out.extend_from_slice(first);
    tcp.write_all(&out).await.unwrap();
}

type ServerWs = tokio_tungstenite::WebSocketStream<TcpStream>;

async fn server_ws(tcp: TcpStream) -> ServerWs {
    ServerWs::from_raw_socket(tcp, Role::Server, None).await
}

/// An unmasked server frame.
fn server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0x80 | opcode];
    match u8::try_from(payload.len()) {
        Ok(len) if len < 126 => f.push(len),
        _ => {
            let len = u16::try_from(payload.len()).expect("a 16-bit length");
            f.push(126);
            f.extend_from_slice(&len.to_be_bytes());
        }
    }
    f.extend_from_slice(payload);
    f
}

/// An upstream that switches protocols and echoes every data message until
/// Close. Pings are answered by the codec, not echoed.
async fn echo_upstream() -> RawUpstream {
    RawUpstream::start(|head, mut tcp| async move {
        switch(&mut tcp, &head, "", &[]).await;
        let mut ws = server_ws(tcp).await;
        while let Some(Ok(msg)) = ws.next().await {
            match msg {
                Message::Text(_) | Message::Binary(_) => {
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    })
    .await
}

// ---------------------------------------------------------------------------
// Gateway setup
// ---------------------------------------------------------------------------

/// Create an upstream on `server` with `alias` and a `GET /rt` route that
/// appends the path suffix and admits the `model` query parameter.
async fn route(
    h: &AppHarness,
    alias: &str,
    server: Server,
    configure: impl FnOnce(
        oagw_sdk::CreateUpstreamRequestBuilder,
    ) -> oagw_sdk::CreateUpstreamRequestBuilder,
) {
    let ctx = h.security_context().clone();
    let upstream = h
        .facade()
        .create_upstream(
            ctx.clone(),
            configure(CreateUpstreamRequest::builder(server, HTTP_PROTOCOL_ID).alias(alias))
                .build(),
        )
        .await
        .unwrap();
    h.facade()
        .create_route(
            ctx,
            CreateRouteRequest::builder(
                upstream.id,
                MatchRules {
                    http: Some(HttpMatch {
                        methods: vec![HttpMethod::Get],
                        path: "/rt".into(),
                        query_allowlist: vec!["model".into()],
                        path_suffix_mode: PathSuffixMode::Append,
                    }),
                    grpc: None,
                },
            )
            .build(),
        )
        .await
        .unwrap();
}

fn handshake(uri: &str, protocols: &[&str]) -> (http::Request<Body>, WebSocketHandshake) {
    WebSocketHandshake::request(uri.parse().unwrap(), protocols).unwrap()
}

async fn proxy(h: &AppHarness, req: http::Request<Body>) -> http::Response<Body> {
    h.facade()
        .proxy_request(h.security_context().clone(), req)
        .await
        .expect("the gateway answers")
}

/// Open a framed session on `alias` through the SDK.
async fn open(h: &AppHarness, alias: &str) -> WebSocketStream {
    let (req, hs) = handshake(&format!("/{alias}/rt"), &[]);
    hs.into_stream(proxy(h, req).await).expect("a session")
}

fn api_key(header: &str, secret_ref: &str) -> AuthConfig {
    AuthConfig {
        plugin_type: APIKEY_AUTH_PLUGIN_ID.into(),
        sharing: SharingMode::Private,
        config: Some(
            [
                ("header".to_owned(), header.to_owned()),
                ("secret_ref".to_owned(), secret_ref.to_owned()),
            ]
            .into_iter()
            .collect(),
        ),
    }
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

// ---------------------------------------------------------------------------
// Refusals the caller can tell apart
// ---------------------------------------------------------------------------

/// An upstream that answers every handshake with `status`, `headers` and
/// `body` (with `Content-Length`).
async fn refusing_upstream(
    status: &'static str,
    headers: &'static str,
    body: Vec<u8>,
) -> RawUpstream {
    RawUpstream::start(move |_head, mut tcp| {
        let body = body.clone();
        async move {
            let mut out = format!(
                "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(&body);
            let _ = tcp.write_all(&out).await;
        }
    })
    .await
}

/// 401, 403, 404, 429 with `Retry-After`, 503 with JSON and a 200 without
/// upgrade reach the SDK caller as the upstream's own answers: status,
/// headers and body, `ErrorSource::Upstream`. Upstream-forged gateway headers
/// are dropped. Only a valid 101 yields a session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdk_refusals_keep_the_upstream_status_headers_and_body() {
    let h = AppHarness::builder().build().await;
    let cases: [(&'static str, &'static str, &[u8]); 6] = [
        ("401 Unauthorized", "", b"bad key"),
        ("403 Forbidden", "", b"no access"),
        ("404 Not Found", "", b"no such deployment"),
        ("429 Too Many Requests", "retry-after: 7\r\n", b"slow down"),
        (
            "503 Service Unavailable",
            "content-type: application/json\r\n",
            br#"{"error":"overloaded"}"#,
        ),
        ("200 OK", "", b"plain http"),
    ];
    for (i, (status, headers, body)) in cases.into_iter().enumerate() {
        let forged = "x-oagw-error-source: gateway\r\nx-oagw-body-truncated: true\r\n";
        let all_headers: &'static str = Box::leak(format!("{headers}{forged}").into_boxed_str());
        let up = refusing_upstream(status, all_headers, body.to_vec()).await;
        let alias = format!("ws-refuse-{i}");
        route(&h, &alias, up.server(), |b| b).await;

        let (req, hs) = handshake(&format!("/{alias}/rt"), &[]);
        let resp = proxy(&h, req).await;
        let code: u16 = status[..3].parse().unwrap();
        assert_eq!(resp.status().as_u16(), code);
        assert_eq!(
            resp.extensions().get::<ErrorSource>(),
            Some(&ErrorSource::Upstream)
        );
        assert!(resp.extensions().get::<BodyTruncated>().is_none());
        assert!(
            resp.headers().get("x-oagw-error-source").is_none(),
            "forged header dropped"
        );
        assert!(
            resp.headers().get("x-oagw-body-truncated").is_none(),
            "forged header dropped"
        );
        if code == 429 {
            assert_eq!(resp.headers()[http::header::RETRY_AFTER], "7");
        }
        assert_eq!(
            resp.headers()[http::header::CONTENT_LENGTH],
            body.len().to_string().as_str()
        );
        // Not a session: the response comes back whole.
        let Err(WebSocketUpgradeError::NotSwitchingProtocols { response }) = hs.into_stream(resp)
        else {
            panic!("a refusal is not a session");
        };
        assert_eq!(
            response.into_body().into_bytes().await.unwrap().as_ref(),
            body
        );
    }
}

/// The body limit on the SDK path: exactly the limit is relayed whole, one
/// byte more is cut and marked, and so is a body of unknown length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdk_refusal_body_is_bounded_and_marked_when_cut() {
    let h = AppHarness::builder()
        .with_websocket_rejection_body_limit(16)
        .build()
        .await;

    let exact = refusing_upstream("503 Service Unavailable", "", vec![b'a'; 16]).await;
    route(&h, "ws-body-exact", exact.server(), |b| b).await;
    let (req, _) = handshake("/ws-body-exact/rt", &[]);
    let resp = proxy(&h, req).await;
    assert!(resp.extensions().get::<BodyTruncated>().is_none());
    assert_eq!(resp.into_body().into_bytes().await.unwrap().len(), 16);

    let over = refusing_upstream("503 Service Unavailable", "", vec![b'b'; 17]).await;
    route(&h, "ws-body-over", over.server(), |b| b).await;
    let (req, _) = handshake("/ws-body-over/rt", &[]);
    let resp = proxy(&h, req).await;
    assert_eq!(
        resp.extensions().get::<BodyTruncated>(),
        Some(&BodyTruncated::new(16))
    );
    assert_eq!(resp.headers()[http::header::CONTENT_LENGTH], "16");
    assert_eq!(
        resp.into_body().into_bytes().await.unwrap().as_ref(),
        &[b'b'; 16]
    );

    // Chunked, no length: cut all the same.
    let chunked = RawUpstream::start(|_head, mut tcp| async move {
        let chunk = "x".repeat(40);
        let out = format!(
            "HTTP/1.1 502 Bad Gateway\r\ntransfer-encoding: chunked\r\n\r\n28\r\n{chunk}\r\n0\r\n\r\n"
        );
        let _ = tcp.write_all(out.as_bytes()).await;
    })
    .await;
    route(&h, "ws-body-chunked", chunked.server(), |b| b).await;
    let (req, _) = handshake("/ws-body-chunked/rt", &[]);
    let resp = proxy(&h, req).await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert!(
        resp.headers()
            .get(http::header::TRANSFER_ENCODING)
            .is_none()
    );
    assert_eq!(resp.headers()[http::header::CONTENT_LENGTH], "16");
    assert!(resp.extensions().get::<BodyTruncated>().is_some());
    assert_eq!(resp.into_body().into_bytes().await.unwrap().len(), 16);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdk_refusal_keeps_the_received_prefix_when_the_upstream_disconnects() {
    let h = AppHarness::builder()
        .with_websocket_rejection_body_limit(16)
        .build()
        .await;
    let upstream = RawUpstream::start(|_head, mut tcp| async move {
        tcp.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 12\r\n\r\npartial")
            .await
            .unwrap();
        tcp.shutdown().await.unwrap();
    })
    .await;
    route(&h, "ws-refusal-disconnect", upstream.server(), |b| b).await;
    let (req, _) = handshake("/ws-refusal-disconnect/rt", &[]);
    let resp = proxy(&h, req).await;

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()[http::header::CONTENT_LENGTH], "7");
    assert_eq!(
        resp.extensions().get::<BodyTruncated>(),
        Some(&BodyTruncated::new(16))
    );
    assert_eq!(
        resp.into_body().into_bytes().await.unwrap().as_ref(),
        b"partial"
    );
}

/// The default limit is 64 KiB.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdk_refusal_body_default_limit_is_64_kib() {
    let h = AppHarness::builder().build().await;
    let up = refusing_upstream("500 Internal Server Error", "", vec![b'z'; 64 * 1024 + 1]).await;
    route(&h, "ws-body-default", up.server(), |b| b).await;
    let (req, _) = handshake("/ws-body-default/rt", &[]);
    let resp = proxy(&h, req).await;
    assert_eq!(
        resp.extensions().get::<BodyTruncated>(),
        Some(&BodyTruncated::new(64 * 1024))
    );
    assert_eq!(
        resp.into_body().into_bytes().await.unwrap().len(),
        64 * 1024
    );
}

/// The REST path runs the same code: upstream status, `x-oagw-error-source:
/// upstream`, `Retry-After`, and `X-OAGW-Body-Truncated: true` on a cut body
/// only, under the same configured limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_refusals_carry_the_upstream_answer_and_the_truncation_mark() {
    let h = AppHarness::builder()
        .with_websocket_rejection_body_limit(16)
        .build()
        .await;
    let over = refusing_upstream(
        "429 Too Many Requests",
        "retry-after: 3\r\n",
        vec![b'q'; 17],
    )
    .await;
    route(&h, "ws-rest-over", over.server(), |b| b).await;
    let exact = refusing_upstream("401 Unauthorized", "", vec![b'k'; 16]).await;
    route(&h, "ws-rest-exact", exact.server(), |b| b).await;

    let upgrade = |alias: &str| {
        h.api_v1()
            .proxy(http::Method::GET, alias, "rt")
            .with_header(
                http::header::UPGRADE,
                http::HeaderValue::from_static("websocket"),
            )
            .with_header(
                http::header::CONNECTION,
                http::HeaderValue::from_static("Upgrade"),
            )
            .with_header(
                http::header::SEC_WEBSOCKET_KEY,
                http::HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
            )
            .with_header(
                http::header::SEC_WEBSOCKET_VERSION,
                http::HeaderValue::from_static("13"),
            )
    };

    let resp = upgrade("ws-rest-over").send().await;
    resp.assert_status(429)
        .assert_header("x-oagw-error-source", "upstream")
        .assert_header("x-oagw-body-truncated", "true")
        .assert_header("retry-after", "3")
        .assert_header("content-length", "16");
    assert_eq!(resp.bytes(), &[b'q'; 16]);

    let resp = upgrade("ws-rest-exact").send().await;
    resp.assert_status(401)
        .assert_header("x-oagw-error-source", "upstream");
    assert!(resp.headers().get("x-oagw-body-truncated").is_none());
    assert_eq!(resp.bytes(), &[b'k'; 16]);
}

/// Refusals by the gateway itself stay canonical errors: a caller without
/// `proxy:invoke` never reaches the upstream, and an upgrade the upstream
/// does not answer in time is a timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_refusals_stay_canonical_errors() {
    let up = echo_upstream().await;
    let denied = AppHarness::builder()
        .with_authz_client(Arc::new(DenyingAuthZResolverClient))
        .build()
        .await;
    // The management API is not governed by `proxy:invoke`, so the denying
    // harness can create the route itself.
    route(&denied, "ws-denied", up.server(), |b| b).await;
    let (req, _) = handshake("/ws-denied/rt", &[]);
    let err = denied
        .facade()
        .proxy_request(denied.security_context().clone(), req)
        .await
        .expect_err("proxy:invoke refused");
    assert!(
        matches!(err, CanonicalError::PermissionDenied { .. }),
        "{err:?}"
    );
    assert_eq!(
        up.connections.load(Ordering::SeqCst),
        0,
        "no upstream connection"
    );

    let silent = RawUpstream::start(|_head, tcp| async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(tcp);
    })
    .await;
    let h = AppHarness::builder()
        .with_request_timeout(Duration::from_millis(300))
        .build()
        .await;
    route(&h, "ws-silent", silent.server(), |b| b).await;
    let (req, _) = handshake("/ws-silent/rt", &[]);
    let err = h
        .facade()
        .proxy_request(h.security_context().clone(), req)
        .await
        .expect_err("the upgrade times out");
    assert!(
        matches!(err, CanonicalError::DeadlineExceeded { .. }),
        "{err:?}"
    );
}

// ---------------------------------------------------------------------------
// The same pipeline as an HTTP request
// ---------------------------------------------------------------------------

/// The API-key plugin puts the configured header on the handshake: `api-key`
/// (Azure OpenAI) and `x-goog-api-key` (Gemini Live).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_headers_reach_the_upstream_handshake() {
    let h = AppHarness::builder()
        .with_credentials(vec![
            ("cred://azure".into(), "az-secret".into()),
            ("cred://gemini".into(), "gm-secret".into()),
        ])
        .build()
        .await;
    for (alias, name, reference, value) in [
        ("ws-azure", "api-key", "cred://azure", "az-secret"),
        ("ws-gemini", "x-goog-api-key", "cred://gemini", "gm-secret"),
    ] {
        let up = echo_upstream().await;
        route(&h, alias, up.server(), |b| b.auth(api_key(name, reference))).await;
        let ws = open(&h, alias).await;
        assert_eq!(header(&up.head(), name).as_deref(), Some(value));
        drop(ws);
    }
}

/// OAuth2 client credentials (an Entra-style bearer) on the handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth2_bearer_reaches_the_upstream_handshake() {
    let mut guard = MockGuard::new();
    guard.mock(
        "POST",
        "/oauth/token",
        MockResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: MockBody::Json(serde_json::json!({
                "access_token": "entra-token",
                "expires_in": 3600,
                "token_type": "Bearer"
            })),
        },
    );
    let h = AppHarness::builder()
        .with_credentials(vec![
            ("cred://client-id".into(), "id".into()),
            ("cred://client-secret".into(), "secret".into()),
        ])
        .build()
        .await;
    let up = echo_upstream().await;
    let token_endpoint = format!(
        "http://127.0.0.1:{}{}",
        h.mock_port(),
        guard.path("/oauth/token")
    );
    route(&h, "ws-oauth2", up.server(), |b| {
        b.auth(AuthConfig {
            plugin_type: OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID.into(),
            sharing: SharingMode::Private,
            config: Some(
                [
                    ("token_endpoint".to_owned(), token_endpoint),
                    ("client_id_ref".to_owned(), "cred://client-id".to_owned()),
                    (
                        "client_secret_ref".to_owned(),
                        "cred://client-secret".to_owned(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
        })
    })
    .await;
    let _ws = open(&h, "ws-oauth2").await;
    assert_eq!(
        header(&up.head(), "authorization").as_deref(),
        Some("Bearer entra-token")
    );
}

// ---------------------------------------------------------------------------
// Handshake control
// ---------------------------------------------------------------------------

/// The path suffix and query reach the upstream unchanged; all offered
/// subprotocols are forwarded and the selected one comes back in the 101;
/// an allowlisted caller header is forwarded and another one is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_query_subprotocols_and_allowlisted_headers_reach_the_upstream() {
    let up = RawUpstream::start(|head, mut tcp| async move {
        switch(
            &mut tcp,
            &head,
            "Sec-WebSocket-Protocol: realtime.v2\r\n",
            &[],
        )
        .await;
        let mut ws = server_ws(tcp).await;
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-control", up.server(), |b| {
        b.headers(HeadersConfig {
            request: Some(RequestHeaderRules {
                passthrough: PassthroughMode::Allowlist,
                passthrough_allowlist: vec!["openai-beta".into()],
                ..Default::default()
            }),
            response: None,
        })
    })
    .await;

    let (mut req, hs) = handshake(
        "/ws-control/rt/v1/realtime?model=gpt-realtime",
        &["realtime.v1", "realtime.v2"],
    );
    req.headers_mut()
        .insert("openai-beta", "realtime=v1".parse().unwrap());
    req.headers_mut()
        .insert("x-not-listed", "secret".parse().unwrap());
    let resp = proxy(&h, req).await;
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(resp.headers()["sec-websocket-protocol"], "realtime.v2");
    let ws = hs.into_stream(resp).expect("Accept and protocol check out");

    let head = up.head();
    assert!(
        head.starts_with("GET /rt/v1/realtime?model=gpt-realtime HTTP/1.1\r\n"),
        "{head}"
    );
    assert_eq!(
        header(&head, "sec-websocket-protocol").as_deref(),
        Some("realtime.v1, realtime.v2")
    );
    assert_eq!(header(&head, "openai-beta").as_deref(), Some("realtime=v1"));
    assert!(header(&head, "x-not-listed").is_none(), "{head}");
    drop(ws);
}

/// An extension the codec cannot handle is refused with a typed error, by
/// both message-stream entry points.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_negotiated_extension_is_refused_with_a_typed_error() {
    let up = RawUpstream::start(|head, mut tcp| async move {
        switch(
            &mut tcp,
            &head,
            "Sec-WebSocket-Extensions: permessage-deflate\r\n",
            &[],
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-ext", up.server(), |b| b).await;

    let (mut req, hs) = handshake("/ws-ext/rt", &[]);
    req.headers_mut().insert(
        "sec-websocket-extensions",
        "permessage-deflate".parse().unwrap(),
    );
    assert!(matches!(
        hs.into_stream(proxy(&h, req).await),
        Err(WebSocketUpgradeError::UnsupportedExtension { .. })
    ));
    let (req, _) = handshake("/ws-ext/rt", &[]);
    assert!(matches!(
        WebSocketStream::from_response(proxy(&h, req).await),
        Err(WebSocketUpgradeError::UnsupportedExtension { .. })
    ));
}

// ---------------------------------------------------------------------------
// Taking the session
// ---------------------------------------------------------------------------

/// The first upstream frame, written in the same packet as the 101 head,
/// comes first through both APIs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_frame_sent_with_the_101_comes_first_through_both_apis() {
    let up = RawUpstream::start(|head, mut tcp| async move {
        switch(&mut tcp, &head, "", &server_frame(0x1, b"session.created")).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-first", up.server(), |b| b).await;

    let mut ws = open(&h, "ws-first").await;
    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Text("session.created".into())
    );

    let (req, hs) = handshake("/ws-first/rt", &[]);
    let mut tunnel = hs.into_tunnel(proxy(&h, req).await).unwrap();
    let expected = server_frame(0x1, b"session.created");
    let mut got = vec![0u8; expected.len()];
    tunnel.read_exact(&mut got).await.unwrap();
    assert_eq!(got, expected);
}

/// Text, Binary and Ping/Pong through the proxied session, with one task
/// reading while another sends; then the upstream's Close 1011 with its
/// reason reaches the caller unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_flow_both_ways_and_the_upstreams_close_is_passed_through() {
    let up = RawUpstream::start(|head, mut tcp| async move {
        switch(&mut tcp, &head, "", &[]).await;
        let mut ws = server_ws(tcp).await;
        let mut seen = 0;
        while let Some(Ok(msg)) = ws.next().await {
            match msg {
                Message::Text(_) | Message::Binary(_) => {
                    seen += 1;
                    ws.send(msg).await.unwrap();
                    if seen == 20 {
                        ws.send(Message::Close(Some(tungstenite::protocol::CloseFrame {
                            code: tungstenite::protocol::frame::coding::CloseCode::Error,
                            reason: "model overloaded".into(),
                        })))
                        .await
                        .unwrap();
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    })
    .await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-flow", up.server(), |b| b).await;

    let mut ws = open(&h, "ws-flow").await;
    ws.send(&WebSocketMessage::Ping(b"hb".to_vec()))
        .await
        .unwrap();
    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Pong(b"hb".to_vec())
    );

    let (mut tx, mut rx) = ws.split();
    let sender = tokio::spawn(async move {
        for i in 0..10u8 {
            tx.send(&WebSocketMessage::Binary(vec![i; 3200]))
                .await
                .unwrap();
            tx.send(&WebSocketMessage::Text(format!("t{i}")))
                .await
                .unwrap();
        }
        tx
    });
    let mut data = 0;
    let close = loop {
        match rx
            .recv_message()
            .await
            .expect("the session goes on")
            .unwrap()
        {
            WebSocketMessage::Text(_) | WebSocketMessage::Binary(_) => data += 1,
            WebSocketMessage::Close(frame) => break frame,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(data, 20);
    assert_eq!(
        close,
        Some(WebSocketCloseFrame {
            code: 1011,
            reason: "model overloaded".into()
        })
    );
    drop(sender.await.unwrap());
}

/// Dropping the stream mid-session ends the upstream connection promptly and
/// the session gauge returns to zero; so does dropping a 101 whose tunnel
/// was never taken. Both were counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_the_stream_or_the_untaken_response_ends_the_session() {
    let ended = Arc::new(AtomicUsize::new(0));
    let e = Arc::clone(&ended);
    let up = RawUpstream::start(move |head, mut tcp| {
        let e = Arc::clone(&e);
        async move {
            switch(&mut tcp, &head, "", &[]).await;
            let mut buf = [0u8; 1024];
            // Until the gateway ends the connection.
            while matches!(tcp.read(&mut buf).await, Ok(n) if n > 0) {}
            e.fetch_add(1, Ordering::SeqCst);
        }
    })
    .await;
    let metrics = Arc::new(SessionRecorder::default());
    let h = AppHarness::builder()
        .with_metrics(metrics.clone())
        .with_websocket_close_timeout(Duration::from_millis(300))
        .build()
        .await;
    route(&h, "ws-drop", up.server(), |b| b).await;
    let count = |what: &str| {
        metrics
            .0
            .lock()
            .iter()
            .filter(|e| e.starts_with(what))
            .count()
    };

    let ws = open(&h, "ws-drop").await;
    let (tx, rx) = ws.split();
    assert_eq!(count("open"), 1);
    drop(tx);
    drop(rx);
    eventually("the upstream to see the end", || {
        ended.load(Ordering::SeqCst) == 1
    })
    .await;
    eventually("the session to close", || count("close") == 1).await;

    let (req, _) = handshake("/ws-drop/rt", &[]);
    let resp = proxy(&h, req).await;
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(count("open"), 2, "counted before anyone takes the tunnel");
    drop(resp);
    eventually("the upstream to see the end", || {
        ended.load(Ordering::SeqCst) == 2
    })
    .await;
    eventually("the session to close", || count("close") == 2).await;
}

/// Idle timeout and gateway stop: the caller sees Close 1001, then the
/// typed reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_timeout_and_gateway_stop_are_told_apart() {
    let up = echo_upstream().await;
    let h = AppHarness::builder()
        .with_websocket_idle_timeout(Duration::from_millis(500))
        .with_websocket_close_timeout(Duration::from_millis(300))
        .build()
        .await;
    route(&h, "ws-idle", up.server(), |b| b).await;

    let going_away = WebSocketMessage::Close(Some(WebSocketCloseFrame {
        code: 1001,
        reason: "Going Away".into(),
    }));

    let mut ws = open(&h, "ws-idle").await;
    assert_eq!(ws.recv_message().await.unwrap().unwrap(), going_away);
    assert!(matches!(
        ws.recv_message().await.unwrap(),
        Err(StreamingError::IdleTimeout)
    ));
    assert!(ws.recv_message().await.is_none());

    let h = AppHarness::builder().build().await;
    route(&h, "ws-stop", up.server(), |b| b).await;
    let mut ws = open(&h, "ws-stop").await;
    ws.send(&WebSocketMessage::Text("alive".into()))
        .await
        .unwrap();
    assert_eq!(
        ws.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Text("alive".into())
    );
    h.end_streams();
    assert_eq!(ws.recv_message().await.unwrap().unwrap(), going_away);
    assert!(matches!(
        ws.recv_message().await.unwrap(),
        Err(StreamingError::ClosedByGateway)
    ));
}

/// A Ping/Pong exchange is activity: it keeps a quiet session past the idle
/// timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pings_keep_a_quiet_session_alive() {
    let up = echo_upstream().await;
    let h = AppHarness::builder()
        .with_websocket_idle_timeout(Duration::from_millis(600))
        .build()
        .await;
    route(&h, "ws-ping", up.server(), |b| b).await;
    let mut ws = open(&h, "ws-ping").await;
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        ws.send(&WebSocketMessage::Ping(b"hb".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            ws.recv_message().await.unwrap().unwrap(),
            WebSocketMessage::Pong(b"hb".to_vec())
        );
    }
}

/// A caller that does not read: the upstream's writes stall instead of the
/// gateway buffering without bound, and nothing is lost once it reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_reader_pushes_back_on_the_upstream_without_loss() {
    // 32 MiB offered: well past the gateway's buffers plus both loopback
    // socket buffers.
    const FRAMES: usize = 4096;
    const SIZE: usize = 8192;
    let written = Arc::new(AtomicUsize::new(0));
    let w = Arc::clone(&written);
    let up = RawUpstream::start(move |head, mut tcp| {
        let w = Arc::clone(&w);
        async move {
            switch(&mut tcp, &head, "", &[]).await;
            for i in 0..FRAMES {
                let payload = [u8::try_from(i % 251).unwrap(); SIZE];
                if tcp.write_all(&server_frame(0x2, &payload)).await.is_err() {
                    return;
                }
                w.fetch_add(1, Ordering::SeqCst);
            }
        }
    })
    .await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-slow", up.server(), |b| b).await;
    let mut ws = open(&h, "ws-slow").await;

    tokio::time::sleep(Duration::from_millis(500)).await;
    let stalled_at = written.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        written.load(Ordering::SeqCst),
        stalled_at,
        "the upstream is stalled"
    );
    assert!(
        stalled_at < FRAMES,
        "the upstream could not write everything"
    );

    for i in 0..FRAMES {
        match ws.recv_message().await.unwrap().unwrap() {
            WebSocketMessage::Binary(d) => {
                assert_eq!(d, vec![u8::try_from(i % 251).unwrap(); SIZE], "frame {i}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// An incoming message over the codec limit: a typed error with both sizes,
/// and the upstream receives Close 1009.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_message_fails_typed_and_the_upstream_gets_close_1009() {
    let close_code = Arc::new(Mutex::new(None));
    let c = Arc::clone(&close_code);
    let up = RawUpstream::start(move |head, mut tcp| {
        let c = Arc::clone(&c);
        async move {
            switch(&mut tcp, &head, "", &[]).await;
            let mut ws = server_ws(tcp).await;
            ws.send(Message::binary(vec![0u8; 2048])).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Close(frame) = msg {
                    *c.lock() = frame.map(|f| u16::from(f.code));
                    break;
                }
            }
        }
    })
    .await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-limit", up.server(), |b| b).await;
    let (req, hs) = handshake("/ws-limit/rt", &[]);
    let config = oagw_sdk::WebSocketConfig::new()
        .with_max_frame_size(1024)
        .with_max_message_size(1024);
    let mut ws = hs
        .into_stream_with_config(proxy(&h, req).await, config)
        .unwrap();
    let err = ws.recv_message().await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            StreamingError::WebSocketTooLarge {
                size: 2048,
                limit: 1024,
                ..
            }
        ),
        "{err:?}"
    );
    eventually("Close 1009 at the upstream", || {
        *close_code.lock() == Some(1009)
    })
    .await;
}

/// Bodyless refusals get no synthetic length: a 204 carries no
/// `Content-Length`, and a 304's would describe another representation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bodyless_refusals_get_no_content_length() {
    let h = AppHarness::builder().build().await;
    let no_content = refusing_upstream("204 No Content", "", Vec::new()).await;
    route(&h, "ws-204", no_content.server(), |b| b).await;
    let not_modified = RawUpstream::start(|_head, mut tcp| async move {
        let _ = tcp
            .write_all(b"HTTP/1.1 304 Not Modified\r\netag: \"v1\"\r\ncontent-length: 1234\r\n\r\n")
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await;
    route(&h, "ws-304", not_modified.server(), |b| b).await;

    for (alias, status) in [
        ("ws-204", StatusCode::NO_CONTENT),
        ("ws-304", StatusCode::NOT_MODIFIED),
    ] {
        let (req, _) = handshake(&format!("/{alias}/rt"), &[]);
        let resp = proxy(&h, req).await;
        assert_eq!(resp.status(), status);
        assert!(
            resp.headers().get(http::header::CONTENT_LENGTH).is_none(),
            "{status}: {:?}",
            resp.headers()
        );
        assert!(resp.extensions().get::<BodyTruncated>().is_none());
        assert!(resp.into_body().into_bytes().await.unwrap().is_empty());
    }
}

/// After a gateway stop the split sender fails with the same typed reason
/// the receiver reports, not a stringified bridge error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_split_sender_reports_the_gateway_stop_typed() {
    let up = echo_upstream().await;
    let h = AppHarness::builder()
        .with_websocket_close_timeout(Duration::from_millis(300))
        .build()
        .await;
    route(&h, "ws-stop-send", up.server(), |b| b).await;
    let (mut tx, mut rx) = open(&h, "ws-stop-send").await.split();
    h.end_streams();
    assert!(matches!(
        rx.recv_message().await.unwrap().unwrap(),
        WebSocketMessage::Close(Some(WebSocketCloseFrame { code: 1001, .. }))
    ));
    assert!(matches!(
        rx.recv_message().await.unwrap(),
        Err(StreamingError::ClosedByGateway)
    ));
    let err = tx
        .send(&WebSocketMessage::Text("late".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, StreamingError::ClosedByGateway), "{err:?}");
}

/// An upstream that stops reading and sends nothing: the caller's sends
/// stall, and dropping the stream still ends the session within the close
/// timeout, long before the idle timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_a_stalled_stream_ends_the_session_within_the_close_timeout() {
    let up = RawUpstream::start(|head, mut tcp| async move {
        switch(&mut tcp, &head, "", &[]).await;
        // Never read, never write; keep the connection open.
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(tcp);
    })
    .await;
    let metrics = Arc::new(SessionRecorder::default());
    let h = AppHarness::builder()
        .with_metrics(metrics.clone())
        .with_websocket_idle_timeout(Duration::from_secs(60))
        .with_websocket_close_timeout(Duration::from_millis(300))
        .build()
        .await;
    route(&h, "ws-stalled", up.server(), |b| b).await;
    let mut ws = open(&h, "ws-stalled").await;
    let message = WebSocketMessage::Binary(vec![9u8; 256 * 1024]);
    let mut stalled = false;
    for _ in 0..1024 {
        match tokio::time::timeout(Duration::from_millis(200), ws.send(&message)).await {
            Ok(sent) => sent.expect("the session is open"),
            Err(_) => {
                stalled = true;
                break;
            }
        }
    }
    assert!(stalled, "the sends stall once every buffer is full");

    let dropped = tokio::time::Instant::now();
    drop(ws);
    eventually("the session to end", || {
        metrics.0.lock().iter().any(|e| e.starts_with("duration "))
    })
    .await;
    assert!(
        dropped.elapsed() < Duration::from_secs(2),
        "bounded by the close timeout, not the idle timeout"
    );
}

/// Both APIs compete for one tunnel: the first take wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_owner_for_the_session_across_both_apis() {
    let up = echo_upstream().await;
    let h = AppHarness::builder().build().await;
    route(&h, "ws-owner", up.server(), |b| b).await;
    let (req, _) = handshake("/ws-owner/rt", &[]);
    let resp = proxy(&h, req).await;
    let mut copy = http::Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .body(Body::Empty)
        .unwrap();
    *copy.extensions_mut() = resp.extensions().clone();
    let _tunnel = WebSocketTunnel::from_response(resp).unwrap();
    assert!(matches!(
        WebSocketStream::from_response(copy),
        Err(WebSocketUpgradeError::AlreadyTaken)
    ));
}
