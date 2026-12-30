//! Contracts a lazy client cannot implement or forward: a method that may be
//! absent, an error that names a lifetime of its method, and a result or a
//! parameter that can take a borrow from the provider. They must compile as
//! they did before lazy clients existed, and have none.

use std::borrow::Cow;
use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::Arc;

use toolkit_contract::contract;
use toolkit_contract::contract::{LazyContract, LazyResolver};

pub struct Missing;

#[derive(Debug, thiserror::Error)]
#[error("missing")]
pub struct DemoError;

impl From<Missing> for DemoError {
    fn from(_: Missing) -> Self {
        Self
    }
}

/// Converts from the resolver's error for every lifetime, so only its place in
/// the bounds of the client is at fault.
#[derive(Debug)]
pub struct Rejected<'a>(pub Option<&'a str>);

impl From<Missing> for Rejected<'_> {
    fn from(_: Missing) -> Self {
        Self(None)
    }
}

// ----- A method that may be absent -------------------------------------------

#[contract(gear = "demo", version = "v1")]
pub trait CfgApi: Send + Sync {
    async fn ping(&self) -> Result<(), DemoError>;
    #[cfg(any())]
    async fn absent(&self) -> Result<(), NoSuchError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait CfgAttrApi: Send + Sync {
    async fn ping(&self) -> Result<(), DemoError>;
    #[cfg_attr(all(), cfg(any()))]
    async fn absent(&self) -> Result<(), NoSuchError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait NestedCfgAttrApi: Send + Sync {
    async fn ping(&self) -> Result<(), DemoError>;
    #[cfg_attr(all(), doc = "Gone.", cfg_attr(all(), cfg(any())))]
    fn absent(&self) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait CfgParamApi: Send + Sync {
    fn ping(&self, #[cfg(any())] absent: u64, present: u64) -> Result<u64, DemoError>;
}

// ----- An error with a lifetime of its method --------------------------------

#[contract(gear = "demo", version = "v1")]
pub trait NamedErrorApi: Send + Sync {
    fn check<'a>(&self, input: &'a str) -> Result<(), Rejected<'a>>;
}

#[contract(gear = "demo", version = "v1")]
pub trait AsyncErrorApi: Send + Sync {
    async fn check<'a>(&self, input: &'a str) -> Result<(), Rejected<'a>>;
}

#[contract(gear = "demo", version = "v1")]
pub trait ElidedErrorApi: Send + Sync {
    fn check(&self) -> Result<(), Rejected<'_>>;
}

#[contract(gear = "demo", version = "v1")]
pub trait RefErrorApi: Send + Sync {
    fn check(&self) -> Result<(), &str>;
}

/// The item is part of a bound too: the client has to build the error stream.
#[contract(gear = "demo", version = "v1")]
pub trait StreamItemApi: Send + Sync {
    #[streaming]
    fn words<'a>(&self, text: &'a str) -> Result<&'a str, DemoError>;
}

// ----- A result that borrows from the provider -------------------------------

#[contract(gear = "demo", version = "v1")]
pub trait ElidedResultApi: Send + Sync {
    fn name(&self) -> Result<&str, DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait AnonymousResultApi: Send + Sync {
    fn name(&self) -> Result<Vec<Cow<'_, str>>, DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait NamedResultApi: Send + Sync {
    fn name<'a>(&'a self) -> Result<Cow<'a, str>, DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait AsyncResultApi: Send + Sync {
    async fn name(&self) -> Result<&str, DemoError>;
}

/// `Cow` hides the lifetime.
#[allow(mismatched_lifetime_syntaxes)]
#[contract(gear = "demo", version = "v1")]
pub trait HiddenResultApi: Send + Sync {
    fn name(&self) -> Result<Cow<str>, DemoError>;
}

/// `'b` is borrowed from the provider through `'a`.
#[contract(gear = "demo", version = "v1")]
pub trait OutlivedResultApi: Send + Sync {
    fn name<'a: 'b, 'b>(&'a self) -> Result<&'b str, DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait StaticReceiverApi: Send + Sync {
    fn name(&'static self) -> Result<String, DemoError>;
}

// ----- A parameter that fixes the lifetime of the provider -------------------

#[contract(gear = "demo", version = "v1")]
pub trait CollectApi: Send + Sync {
    fn collect<'a>(&'a self, out: &mut Vec<&'a str>) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait AsyncCollectApi: Send + Sync {
    async fn collect<'a>(&'a self, out: &mut Vec<&'a str>) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait CellApi: Send + Sync {
    fn store<'a>(&'a self, out: &Cell<&'a str>) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait CallbackApi: Send + Sync {
    fn each<'a>(&'a self, visit: &mut dyn FnMut(&'a str)) -> Result<(), DemoError>;
}

/// Invariant in its lifetime, which its name does not tell.
pub struct Rows<'a>(pub Cell<&'a str>);

#[contract(gear = "demo", version = "v1")]
pub trait RowsApi: Send + Sync {
    fn fill<'a>(&'a self, rows: Rows<'a>) -> Result<(), DemoError>;
}

/// `&'b &'a str` implies `'a: 'b`, so the result can borrow from the provider.
#[contract(gear = "demo", version = "v1")]
pub trait ImpliedResultApi: Send + Sync {
    fn get<'a, 'b>(&'a self, key: &'b &'a str) -> Result<&'b str, DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait AsyncImpliedResultApi: Send + Sync {
    async fn get<'a, 'b>(&'a self, key: &'b &'a str) -> Result<&'b str, DemoError>;
}

/// `&'a mut dyn Sink` means `&'a mut (dyn Sink + 'a)`, which is invariant in
/// `'a`. Only an argument that is the reference itself can be reborrowed.
pub trait Sink {}

#[contract(gear = "demo", version = "v1")]
pub trait OptionalSinkApi: Send + Sync {
    fn drain<'a>(&'a self, to: Option<&'a mut dyn Sink>) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait TupleSinkApi: Send + Sync {
    fn drain<'a>(&'a self, to: (&'a mut dyn Sink, u8)) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait SliceSinkApi: Send + Sync {
    fn drain<'a, 'b>(&'a self, to: &'b [&'a mut dyn Sink]) -> Result<(), DemoError>;
}

#[contract(gear = "demo", version = "v1")]
pub trait AsyncSinkApi: Send + Sync {
    async fn drain<'a>(&'a self, to: Option<&'a mut (dyn Sink + Send)>) -> Result<(), DemoError>;
}

// ----- A supertrait that is only named like a marker trait -------------------

pub mod other {
    pub trait Send {}
}

#[contract(gear = "demo", version = "v1")]
pub trait OtherSendApi: std::marker::Send + Sync + other::Send {
    async fn ping(&self) -> Result<(), DemoError>;
}

// ----- None of them has a lazy client ----------------------------------------

/// Resolves every contract, so a missing client is not the resolver's fault.
struct Nowhere;

impl<T: ?Sized + 'static> LazyResolver<T> for Nowhere {
    type Error = Missing;

    fn resolve(&self) -> Result<Arc<T>, Missing> {
        Err(Missing)
    }
}

/// `LAZY` is the inherent constant when the contract has a lazy client.
struct Probe<T: ?Sized>(PhantomData<T>);

impl<T: ?Sized + LazyContract<Nowhere>> Probe<T> {
    const LAZY: bool = true;
}

trait NoLazyClient {
    const LAZY: bool = false;
}

impl<T: ?Sized> NoLazyClient for Probe<T> {}

/// The probe tells the two apart.
#[contract(gear = "demo", version = "v1")]
pub trait PlainApi: Send + Sync {
    async fn ping(&self) -> Result<(), DemoError>;
}

fn main() {
    assert!(Probe::<dyn PlainApi>::LAZY);

    assert!(!Probe::<dyn CfgApi>::LAZY);
    assert!(!Probe::<dyn CfgAttrApi>::LAZY);
    assert!(!Probe::<dyn NestedCfgAttrApi>::LAZY);
    assert!(!Probe::<dyn CfgParamApi>::LAZY);
    assert!(!Probe::<dyn NamedErrorApi>::LAZY);
    assert!(!Probe::<dyn AsyncErrorApi>::LAZY);
    assert!(!Probe::<dyn ElidedErrorApi>::LAZY);
    assert!(!Probe::<dyn RefErrorApi>::LAZY);
    assert!(!Probe::<dyn StreamItemApi>::LAZY);
    assert!(!Probe::<dyn ElidedResultApi>::LAZY);
    assert!(!Probe::<dyn AnonymousResultApi>::LAZY);
    assert!(!Probe::<dyn NamedResultApi>::LAZY);
    assert!(!Probe::<dyn AsyncResultApi>::LAZY);
    assert!(!Probe::<dyn HiddenResultApi>::LAZY);
    assert!(!Probe::<dyn OutlivedResultApi>::LAZY);
    assert!(!Probe::<dyn StaticReceiverApi>::LAZY);
    assert!(!Probe::<dyn CollectApi>::LAZY);
    assert!(!Probe::<dyn AsyncCollectApi>::LAZY);
    assert!(!Probe::<dyn CellApi>::LAZY);
    assert!(!Probe::<dyn CallbackApi>::LAZY);
    assert!(!Probe::<dyn RowsApi>::LAZY);
    assert!(!Probe::<dyn ImpliedResultApi>::LAZY);
    assert!(!Probe::<dyn AsyncImpliedResultApi>::LAZY);
    assert!(!Probe::<dyn OptionalSinkApi>::LAZY);
    assert!(!Probe::<dyn TupleSinkApi>::LAZY);
    assert!(!Probe::<dyn SliceSinkApi>::LAZY);
    assert!(!Probe::<dyn AsyncSinkApi>::LAZY);
    assert!(!Probe::<dyn OtherSendApi>::LAZY);
}
