//! `#[contract]` generates a lazy client with nothing but the contract crate in
//! scope, for every method shape and for the author's own error type. `main`
//! calls it with a resolver of its own.
//!
//! A contract the client cannot forward, or whose errors do not convert, must
//! still compile.

use std::fmt::Debug;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use futures_core::Stream;
use toolkit_contract::contract;
use toolkit_contract::contract::{LazyContract, LazyErrorStream, LazyResolver};

pub struct Missing;

#[derive(Debug, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct DemoError(&'static str);

impl From<Missing> for DemoError {
    fn from(_: Missing) -> Self {
        Self("missing")
    }
}

type Numbers = Pin<Box<dyn Stream<Item = Result<u64, DemoError>> + Send + 'static>>;

#[contract(gear = "demo", version = "v1")]
pub trait DemoApi: Send + Sync {
    async fn double(&self, n: u64) -> Result<u64, DemoError>;
    async fn length<'a>(&'a self, text: &'a str) -> Result<usize, DemoError>;
    fn now(&self) -> Result<u64, DemoError>;
    /// Named like a method of `Arc`.
    fn clone(&self) -> Result<u64, DemoError>;
    #[streaming]
    fn ticks(&self, n: u64) -> Result<u64, DemoError>;
    #[streaming(open = fallible)]
    async fn opened(&self, n: u64) -> Result<u64, DemoError>;
}

/// One item.
struct Once(Option<Result<u64, DemoError>>);

impl Stream for Once {
    type Item = Result<u64, DemoError>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.take())
    }
}

struct Provider;

#[async_trait::async_trait]
impl DemoApi for Provider {
    async fn double(&self, n: u64) -> Result<u64, DemoError> {
        Ok(n * 2)
    }
    async fn length<'a>(&'a self, text: &'a str) -> Result<usize, DemoError> {
        Ok(text.len())
    }
    fn now(&self) -> Result<u64, DemoError> {
        Ok(1)
    }
    fn clone(&self) -> Result<u64, DemoError> {
        Ok(2)
    }
    fn ticks(&self, n: u64) -> Numbers {
        Box::pin(Once(Some(Ok(n))))
    }
    async fn opened(&self, n: u64) -> Result<Numbers, DemoError> {
        Ok(Box::pin(Once(Some(Ok(n)))))
    }
}

#[derive(Clone, Default)]
struct Slot(Arc<Mutex<Option<Arc<dyn DemoApi>>>>);

impl LazyResolver<dyn DemoApi> for Slot {
    type Error = Missing;

    fn resolve(&self) -> Result<Arc<dyn DemoApi>, Missing> {
        self.0.lock().unwrap().as_ref().map(Arc::clone).ok_or(Missing)
    }
}

impl LazyErrorStream<Numbers, DemoError> for Slot {
    fn error_stream(err: DemoError) -> Numbers {
        Box::pin(Once(Some(Err(err))))
    }
}

/// Another supertrait: the client could not implement it.
#[contract(gear = "demo", version = "v1")]
pub trait PrintableApi: Send + Sync + Debug {
    async fn ping(&self) -> Result<(), DemoError>;
}

/// The error of a `cfg`ed-out method may not exist.
#[contract(gear = "demo", version = "v1")]
pub trait GatedApi: Send + Sync {
    async fn ping(&self) -> Result<(), DemoError>;
    #[cfg(any())]
    async fn gated(&self) -> Result<(), NoSuchError>;
}

/// `io::Error` converts from no resolver error.
#[contract(gear = "demo", version = "v1")]
pub trait FileApi: Send + Sync {
    async fn read(&self) -> Result<(), std::io::Error>;
}

/// Nothing here suspends.
fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("suspended"),
    }
}

fn first(mut stream: Numbers) -> Option<Result<u64, DemoError>> {
    match stream.as_mut().poll_next(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(item) => item,
        Poll::Pending => panic!("suspended"),
    }
}

fn main() {
    let slot = Slot::default();
    let client: Arc<dyn DemoApi> = <dyn DemoApi>::lazy(Slot::clone(&slot));

    let missing = || DemoError("missing");
    assert_eq!(ready(client.double(2)), Err(missing()));
    assert_eq!(client.now(), Err(missing()));
    assert_eq!(first(client.ticks(3)), Some(Err(missing())));
    assert_eq!(ready(client.opened(3)).err(), Some(missing()));

    *slot.0.lock().unwrap() = Some(Arc::new(Provider));
    assert_eq!(ready(client.double(2)), Ok(4));
    assert_eq!(ready(client.length("abc")), Ok(3));
    assert_eq!(client.now(), Ok(1));
    assert_eq!(DemoApi::clone(&*client), Ok(2));
    assert_eq!(first(client.ticks(3)), Some(Ok(3)));
    assert_eq!(ready(client.opened(3)).ok().and_then(first), Some(Ok(3)));
}
