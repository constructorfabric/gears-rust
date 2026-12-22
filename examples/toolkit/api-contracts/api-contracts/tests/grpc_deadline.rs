//! The per-attempt deadline of the generated gRPC client against a real tonic
//! server: a server that never sends the response headers is cut off by the
//! channel deadline, which the circuit breaker counts and the client reports
//! as a timeout; a server that sends the headers and then stalls the message
//! is cut off by the end-to-end bound of the unary call. A stream open is
//! bounded up to the headers, the wait for channel readiness included, and the
//! stream's items are not. A directory that does not answer ends the call too.

#![cfg(feature = "grpc-client")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use api_contracts_sdk::contract::PaymentApi;
use api_contracts_sdk::grpc::stubs;
use api_contracts_sdk::grpc::stubs::payment_api_server::{
    PaymentApi as PaymentApiServerTrait, PaymentApiServer,
};
use api_contracts_sdk::grpc::{PaymentApiGrpcClient, PaymentApiGrpcResolvingClient};
use api_contracts_sdk::models::{ChargeRequest, ListPaymentsFilter, PaymentSummary};
use futures_core::Stream;
use futures_util::StreamExt;
use tonic::body::Body;
use tonic::codegen::{Bytes, Service, http};
use tonic::server::NamedService;
use tonic::{Request, Response, Status};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, RetryConfig};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_resilience::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, Outcome, State};
use toolkit_security::SecurityContext;

const TIMEOUT: Duration = Duration::from_millis(300);

/// Well under the server's stall and over the deadline plus its grace.
const CUT_OFF_BY: Duration = Duration::from_secs(2);

type ItemStream = Pin<Box<dyn Stream<Item = Result<stubs::PaymentSummary, Status>> + Send>>;

/// Every call answers after `delay`: a delay past the client's deadline is a
/// server that never sends the response headers in time. A stream yields its
/// one item [`ITEM_DELAY`] after its headers.
#[derive(Clone)]
struct Slow {
    delay: Duration,
}

/// Past the deadline and its grace.
const ITEM_DELAY: Duration = Duration::from_millis(900);

impl Slow {
    async fn one_late_item(&self) -> Result<Response<ItemStream>, Status> {
        tokio::time::sleep(self.delay).await;
        let item = async {
            tokio::time::sleep(ITEM_DELAY).await;
            Ok(stubs::PaymentSummary {
                payment_id: uuid::Uuid::nil().to_string(),
                status: stubs::PaymentStatus::Completed.into(),
                ..stubs::PaymentSummary::default()
            })
        };
        Ok(Response::new(Box::pin(futures_util::stream::once(item))))
    }
}

#[tonic::async_trait]
impl PaymentApiServerTrait for Slow {
    async fn charge(
        &self,
        _request: Request<stubs::ChargeRequest>,
    ) -> Result<Response<stubs::ChargeResponse>, Status> {
        tokio::time::sleep(self.delay).await;
        Ok(Response::new(stubs::ChargeResponse::default()))
    }

    async fn get_invoice(
        &self,
        _request: Request<stubs::GetInvoiceRequest>,
    ) -> Result<Response<stubs::Invoice>, Status> {
        Err(Status::unimplemented("not under test"))
    }

    type ListPaymentsStream = ItemStream;

    async fn list_payments(
        &self,
        _request: Request<stubs::ListPaymentsFilter>,
    ) -> Result<Response<Self::ListPaymentsStream>, Status> {
        self.one_late_item().await
    }

    type StreamPaymentsStream = ItemStream;

    async fn stream_payments(
        &self,
        _request: Request<stubs::ListPaymentsFilter>,
    ) -> Result<Response<Self::StreamPaymentsStream>, Status> {
        self.one_late_item().await
    }
}

/// A response body that never yields: the headers went out, the message
/// never follows.
struct Stalled;

impl http_body::Body for Stalled {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Status>>> {
        Poll::Pending
    }
}

/// Serves `inner`, but replaces every response body with [`Stalled`].
#[derive(Clone)]
struct StallBody<S>(S);

impl<S: NamedService> NamedService for StallBody<S> {
    const NAME: &'static str = S::NAME;
}

impl<S> Service<http::Request<Body>> for StallBody<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>, Error = Infallible>,
    S::Future: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<Body>) -> Self::Future {
        let call = self.0.call(req);
        Box::pin(async move {
            let response = call.await?;
            Ok(response.map(|_| Body::new(Stalled)))
        })
    }
}

async fn listen() -> (tokio_stream::wrappers::TcpListenerStream, SocketAddr) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (
        tokio_stream::wrappers::TcpListenerStream::new(listener),
        addr,
    )
}

async fn serve<S>(svc: S) -> SocketAddr
where
    S: Service<http::Request<Body>, Response = http::Response<Body>, Error = Infallible>
        + NamedService
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
{
    let (incoming, addr) = listen().await;
    tokio::spawn(async move {
        drop(
            tonic::transport::Server::builder()
                .add_service(svc)
                .serve_with_incoming(incoming)
                .await,
        );
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    addr
}

/// How the test builds its client.
#[derive(Clone, Copy)]
enum Build {
    /// `connect_lazy`, as wiring does: tonic's endpoint timeout is set too.
    ConnectLazy,
    /// `new` over a bare tonic channel with no endpoint timeout, so only the
    /// client's own deadline layer can end a header stall.
    BareChannel,
}

fn config(addr: SocketAddr) -> (ClientConfig, Arc<CircuitBreaker>) {
    let breaker = Arc::new(
        CircuitBreaker::new(
            CircuitBreakerConfig::default()
                .with_consecutive_failures(1)
                .with_open_for(Duration::from_secs(30)),
        )
        .unwrap(),
    );
    let config = ClientConfig::new(format!("http://{addr}"))
        .with_timeout(TIMEOUT)
        .with_retry(RetryConfig::off())
        .with_circuit_breaker(Arc::clone(&breaker));
    (config, breaker)
}

fn client(addr: SocketAddr, build: Build) -> (PaymentApiGrpcClient, Arc<CircuitBreaker>) {
    let (config, breaker) = config(addr);
    let client = match build {
        Build::ConnectLazy => PaymentApiGrpcClient::connect_lazy(config).unwrap(),
        Build::BareChannel => {
            let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect_lazy();
            PaymentApiGrpcClient::new(channel, config)
        }
    };
    (client, breaker)
}

/// Charge, and return the error with the time the call took.
async fn charge(client: &dyn PaymentApi) -> (CanonicalError, Duration) {
    let started = tokio::time::Instant::now();
    let call = client.charge(
        SecurityContext::anonymous(),
        ChargeRequest::new(100, "USD", "test"),
    );
    // Without a deadline the call would hang; fail the test instead.
    let err = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the client's deadline must end the call")
        .expect_err("the server stalls past the deadline");
    (err, started.elapsed())
}

fn is_timeout(err: &CanonicalError) -> bool {
    // A client timeout is `DeadlineExceeded` with the configured value in the
    // detail.
    matches!(err, CanonicalError::DeadlineExceeded { .. })
        && err.detail().contains(&format!("{TIMEOUT:?}"))
}

#[tokio::test]
async fn a_server_that_withholds_the_headers_times_out_and_is_counted() {
    let addr = serve(PaymentApiServer::new(Slow {
        delay: Duration::from_secs(30),
    }))
    .await;
    // A bare channel: without the client's deadline layer nothing would end
    // the wait, and the call would hang.
    let (client, breaker) = client(addr, Build::BareChannel);

    let (err, took) = charge(&client).await;

    assert!(is_timeout(&err), "{err:?}");
    assert!(took < CUT_OFF_BY, "took {took:?}");
    assert_eq!(
        breaker.state(),
        State::Open,
        "the channel deadline fires under the breaker, which counts it"
    );
}

#[tokio::test]
async fn a_server_that_stalls_the_message_after_the_headers_times_out() {
    let addr = serve(StallBody(PaymentApiServer::new(Slow {
        delay: Duration::ZERO,
    })))
    .await;
    let (client, _breaker) = client(addr, Build::ConnectLazy);

    let (err, took) = charge(&client).await;

    assert!(is_timeout(&err), "{err:?}");
    assert!(took >= TIMEOUT, "took {took:?}");
    assert!(took < CUT_OFF_BY, "took {took:?}");
}

/// The two shapes of a stream open.
#[derive(Debug, Clone, Copy)]
enum Open {
    /// `#[streaming] fn`: the open's error is the stream's first item.
    Immediate,
    /// `#[streaming(open = fallible)] async fn`: the open's error is the
    /// call's own.
    Fallible,
}

/// Open a stream and read its first item; return it with the time both took.
async fn first_item(
    client: &dyn PaymentApi,
    open: Open,
) -> (Result<PaymentSummary, CanonicalError>, Duration) {
    let started = tokio::time::Instant::now();
    let ctx = SecurityContext::anonymous();
    let filter = ListPaymentsFilter::default();
    let first = async {
        let mut items = match open {
            Open::Immediate => client.list_payments(ctx, filter),
            Open::Fallible => client.stream_payments(ctx, filter).await?,
        };
        items.next().await.expect("an item or an error")
    };
    let first = tokio::time::timeout(Duration::from_secs(10), first)
        .await
        .expect("the client's deadline must end the open");
    (first, started.elapsed())
}

/// A bare channel whose connection never completes and whose queue is short:
/// once the queue is full, a call waits for channel readiness, before its
/// request enters the channel.
fn stalled_channel(addr: SocketAddr) -> tonic::transport::Channel {
    let connector = tower::service_fn(|_: http::Uri| {
        std::future::pending::<std::io::Result<hyper_util::rt::TokioIo<tokio::net::TcpStream>>>()
    });
    tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .buffer_size(1)
        .connect_with_connector_lazy(connector)
}

/// Fill the queue of a [`stalled_channel`] past the client, so the client's
/// breaker does not see it. The requests stay queued while the result lives.
async fn fill(mut queue: tonic::transport::Channel) -> impl Sized {
    let mut queued = Vec::new();
    while let Ok(ready) = tokio::time::timeout(
        Duration::from_millis(50),
        std::future::poll_fn(|cx| queue.poll_ready(cx)),
    )
    .await
    {
        ready.unwrap();
        queued.push(queue.call(http::Request::new(Body::empty())));
    }
    queued
}

#[tokio::test]
async fn a_stream_open_that_waits_for_channel_readiness_times_out() {
    for open in [Open::Immediate, Open::Fallible] {
        let addr = "127.0.0.1:1".parse().unwrap();
        let channel = stalled_channel(addr);
        let _queued = fill(channel.clone()).await;
        let (config, breaker) = config(addr);
        let client = PaymentApiGrpcClient::new(channel, config);

        let (first, took) = first_item(&client, open).await;

        let err = first.expect_err("the channel never gets ready");
        assert!(is_timeout(&err), "{open:?}: {err:?}");
        assert!(took >= TIMEOUT, "{open:?} took {took:?}");
        assert!(took < CUT_OFF_BY, "{open:?} took {took:?}");
        assert_eq!(
            breaker.state(),
            State::Closed,
            "the request never entered the channel"
        );
    }
}

/// The consumer keeps the stream after its error: the half-open breaker's one
/// probe must be free for other calls by then.
#[tokio::test]
async fn a_failed_stream_open_releases_the_breaker_probe_before_its_error() {
    let addr = "127.0.0.1:1".parse().unwrap();
    let open_for = Duration::from_millis(50);
    let breaker = Arc::new(
        CircuitBreaker::new(
            CircuitBreakerConfig::default()
                .with_consecutive_failures(1)
                .with_open_for(open_for),
        )
        .unwrap(),
    );
    breaker.try_acquire().unwrap().record(Outcome::Failure);
    tokio::time::sleep(open_for * 2).await;
    let channel = stalled_channel(addr);
    let _queued = fill(channel.clone()).await;
    let (config, _) = config(addr);
    let client =
        PaymentApiGrpcClient::new(channel, config.with_circuit_breaker(Arc::clone(&breaker)));

    let mut items =
        client.list_payments(SecurityContext::anonymous(), ListPaymentsFilter::default());
    let err = items.next().await.unwrap().unwrap_err();

    assert!(is_timeout(&err), "{err:?}");
    assert_eq!(breaker.state(), State::HalfOpen);
    assert!(breaker.try_acquire().is_ok(), "the probe is free again");
    drop(items);
}

#[tokio::test]
async fn a_stream_open_without_headers_times_out() {
    let addr = serve(PaymentApiServer::new(Slow {
        delay: Duration::from_secs(30),
    }))
    .await;
    for open in [Open::Immediate, Open::Fallible] {
        let (client, _breaker) = client(addr, Build::BareChannel);

        let (first, took) = first_item(&client, open).await;

        let err = first.expect_err("the server sends no headers");
        assert!(is_timeout(&err), "{open:?}: {err:?}");
        assert!(took < CUT_OFF_BY, "{open:?} took {took:?}");
    }
}

#[tokio::test]
async fn items_of_an_open_stream_are_not_bounded() {
    let addr = serve(PaymentApiServer::new(Slow {
        delay: Duration::ZERO,
    }))
    .await;
    for open in [Open::Immediate, Open::Fallible] {
        let (client, _breaker) = client(addr, Build::ConnectLazy);

        let (first, took) = first_item(&client, open).await;

        assert!(first.is_ok(), "{open:?}: {first:?}");
        assert!(took >= ITEM_DELAY, "{open:?} took {took:?}");
    }
}

#[tokio::test]
async fn an_open_stream_outlives_its_client() {
    let addr = serve(PaymentApiServer::new(Slow {
        delay: Duration::ZERO,
    }))
    .await;
    for open in [Open::Immediate, Open::Fallible] {
        let (client, _breaker) = client(addr, Build::ConnectLazy);
        let ctx = SecurityContext::anonymous();
        let filter = ListPaymentsFilter::default();
        let mut items = match open {
            Open::Immediate => client.list_payments(ctx, filter),
            Open::Fallible => client.stream_payments(ctx, filter).await.unwrap(),
        };
        // The first poll opens the stream; its item comes later.
        tokio::time::timeout(ITEM_DELAY / 3, items.next())
            .await
            .expect_err("no item yet");
        drop(client);

        let item = items.next().await.unwrap();

        assert!(item.is_ok(), "{open:?}: {item:?}");
    }
}

/// A directory that takes every lookup and never answers.
struct StalledDirectory;

#[async_trait::async_trait]
impl EndpointResolver for StalledDirectory {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        std::future::pending().await
    }

    async fn resolve_grpc_endpoint(&self, _service: &str) -> Result<Option<String>, ResolveError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_stalled_directory_lookup_ends_unary_calls_and_stream_opens() {
    let client = PaymentApiGrpcResolvingClient::new(
        Arc::new(StalledDirectory),
        "payment-provider",
        ClientTuning {
            timeout: Some(TIMEOUT),
            ..ClientTuning::default()
        },
    );

    let mut outcomes = vec![charge(&client).await];
    for open in [Open::Immediate, Open::Fallible] {
        let (first, took) = first_item(&client, open).await;
        outcomes.push((first.expect_err("nothing was resolved"), took));
    }

    for (err, took) in outcomes {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
        assert!(took >= TIMEOUT && took < CUT_OFF_BY, "took {took:?}");
    }
}
