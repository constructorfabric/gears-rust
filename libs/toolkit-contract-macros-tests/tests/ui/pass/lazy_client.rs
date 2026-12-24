//! `#[contract]` generates a lazy client with nothing but the contract crate in
//! scope, for every method shape and for the author's own error type. `main`
//! calls it with a resolver of its own.
//!
//! A contract the client cannot forward, or whose errors do not convert, must
//! still compile.

use std::borrow::Cow;
use std::fmt::{Debug, Write};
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

pub struct Text<'a>(&'a str);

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
    /// Borrows from an argument, not from the provider.
    fn head<'a>(&self, text: &'a str) -> Result<&'a str, DemoError>;
    async fn tail<'s, 'a>(&'s self, text: &'a str) -> Result<&'a str, DemoError>;
    /// Arguments named like the variables of the client.
    fn echo(&self, __provider: u64, __err: u64) -> Result<u64, DemoError>;
    async fn echo_later(&self, __provider: u64, __err: u64) -> Result<u64, DemoError>;
    #[streaming]
    fn echoes(&self, __provider: u64, __err: u64) -> Result<u64, DemoError>;
    /// Shares the provider's lifetime, which the client can shorten.
    fn total<'a>(&'a self, words: &[&'a str], last: Option<&'a str>) -> Result<usize, DemoError>;
    async fn copy<'a>(&'a self, text: Cow<'a, str>, to: &'a mut String) -> Result<(), DemoError>;
    fn print<'a>(&'a self, to: &'a mut dyn Write) -> Result<(), DemoError>;
    async fn print_later<'a>(&'a self, to: &'a mut (dyn Write + Send)) -> Result<(), DemoError>;
    /// Not tied to the provider, so the lifetime may be fixed.
    fn print_some<'a>(&self, to: Option<&'a mut dyn Write>) -> Result<(), DemoError>;
    fn split<'a>(&self, text: &'a str, to: &mut Vec<&'a str>) -> Result<(), DemoError>;
    async fn keep<'s, 'a>(&'s self, text: Text<'a>, to: &Mutex<Text<'a>>) -> Result<(), DemoError>;
    fn inner<'s, 'a>(&'s self, text: &'s &'a str) -> Result<&'a str, DemoError>;
    fn label(&self) -> Result<&'static str, DemoError>;
    /// The argument's lifetime is elided inside the function type.
    fn measure(&self) -> Result<fn(&str) -> usize, DemoError>;
    /// `cfg_attr` that adds anything but a `cfg` keeps the method.
    #[cfg_attr(all(), doc = "Always here.", allow(clippy::unused_async))]
    #[cfg_attr(any(), doc(cfg(feature = "demo")))]
    async fn documented(&self, #[cfg_attr(all(), allow(unused))] n: u64) -> Result<u64, DemoError>;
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
    fn head<'a>(&self, text: &'a str) -> Result<&'a str, DemoError> {
        Ok(&text[..1])
    }
    async fn tail<'s, 'a>(&'s self, text: &'a str) -> Result<&'a str, DemoError> {
        Ok(&text[1..])
    }
    fn total<'a>(&'a self, words: &[&'a str], last: Option<&'a str>) -> Result<usize, DemoError> {
        Ok(words.iter().copied().chain(last).map(str::len).sum())
    }
    async fn copy<'a>(&'a self, text: Cow<'a, str>, to: &'a mut String) -> Result<(), DemoError> {
        to.push_str(&text);
        Ok(())
    }
    fn echo(&self, __provider: u64, __err: u64) -> Result<u64, DemoError> {
        Ok(__provider - __err)
    }
    async fn echo_later(&self, __provider: u64, __err: u64) -> Result<u64, DemoError> {
        Ok(__provider - __err)
    }
    fn echoes(&self, __provider: u64, __err: u64) -> Numbers {
        Box::pin(Once(Some(Ok(__provider - __err))))
    }
    fn print<'a>(&'a self, to: &'a mut dyn Write) -> Result<(), DemoError> {
        to.write_str("now ").map_err(|_| DemoError("write"))
    }
    async fn print_later<'a>(&'a self, to: &'a mut (dyn Write + Send)) -> Result<(), DemoError> {
        to.write_str("later ").map_err(|_| DemoError("write"))
    }
    fn print_some<'a>(&self, to: Option<&'a mut dyn Write>) -> Result<(), DemoError> {
        to.map_or(Ok(()), |to| to.write_str("some"))
            .map_err(|_| DemoError("write"))
    }
    fn split<'a>(&self, text: &'a str, to: &mut Vec<&'a str>) -> Result<(), DemoError> {
        to.extend(text.split(' '));
        Ok(())
    }
    async fn keep<'s, 'a>(&'s self, text: Text<'a>, to: &Mutex<Text<'a>>) -> Result<(), DemoError> {
        *to.lock().unwrap() = text;
        Ok(())
    }
    fn inner<'s, 'a>(&'s self, text: &'s &'a str) -> Result<&'a str, DemoError> {
        Ok(*text)
    }
    fn label(&self) -> Result<&'static str, DemoError> {
        Ok("label")
    }
    fn measure(&self) -> Result<fn(&str) -> usize, DemoError> {
        Ok(str::len)
    }
    async fn documented(&self, n: u64) -> Result<u64, DemoError> {
        Ok(n)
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
    assert_eq!(client.echo(7, 3), Ok(4));
    assert_eq!(ready(client.echo_later(7, 3)), Ok(4));
    assert_eq!(first(client.echoes(7, 3)), Some(Ok(4)));
    let text = String::from("abc");
    assert_eq!(client.head(&text), Ok("a"));
    assert_eq!(ready(client.tail(&text)), Ok("bc"));
    assert_eq!(client.total(&["a", &text], Some("bc")), Ok(6));
    let mut copy = String::new();
    assert_eq!(ready(client.copy(Cow::Borrowed(&text), &mut copy)), Ok(()));
    assert_eq!(copy, "abc");
    let mut printed = String::new();
    assert_eq!(client.print(&mut printed), Ok(()));
    assert_eq!(ready(client.print_later(&mut printed)), Ok(()));
    assert_eq!(client.print_some(Some(&mut printed)), Ok(()));
    assert_eq!(printed, "now later some");
    let mut words = Vec::new();
    assert_eq!(client.split(&text, &mut words), Ok(()));
    assert_eq!(words, ["abc"]);
    let kept = Mutex::new(Text(""));
    assert_eq!(ready(client.keep(Text(&text), &kept)), Ok(()));
    assert_eq!(kept.into_inner().unwrap().0, "abc");
    assert_eq!(client.inner(&text.as_str()), Ok("abc"));
    assert_eq!(client.label(), Ok("label"));
    assert_eq!(client.measure().map(|measure| measure("abc")), Ok(3));
    assert_eq!(ready(client.documented(5)), Ok(5));
}
