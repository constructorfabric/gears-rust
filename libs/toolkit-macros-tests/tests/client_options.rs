//! Client options (`gears.<gear>.clients.consumes.<dep>.options`) in the wire
//! fns `#[toolkit::consumes]` and `gts_publication(...)` generate: a resolving
//! client that implements `ConsumedClient` gets them, one that has only `new`
//! compiles and is built as before.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unnecessary_wraps,
    reason = "test fixtures: `gts_publication(...)` fixes the adapter's signatures"
)]

#[path = "common/fake_publisher.rs"]
mod fake_publisher;

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use toolkit::ClientHub;
use toolkit::contract_support::wiring::ClientTuning;
use toolkit::discovery::{ClientOptionsBlock, EndpointResolver, ResolveError, WireFn, WireOutcome};
use tracing_subscriber::util::SubscriberInitExt as _;

toolkit_gts::declare_gts_inventory!();

/// A contract and an adapter whose resolving client has options.
mod tuned {
    use std::sync::Arc;

    use toolkit::contract_support::wiring::ClientTuning;
    use toolkit::discovery::{
        Binding, ClientOptions, ClientOptionsError, ConsumedClient, EndpointResolver,
    };

    use crate::fake_publisher::{FakeRegistryApi, Policy};
    pub use crate::fake_publisher::{PROVIDER, Publication, Registry, expired};

    pub trait SizedApi: Send + Sync {
        fn size(&self) -> u32;
    }

    #[derive(serde::Deserialize, Default)]
    #[serde(deny_unknown_fields, default)]
    pub struct Options {
        size: Option<u32>,
    }

    /// Its size tells how it was built: 0 by `new`.
    pub struct ResolvingClient(u32);
    pub type SizedApiRestResolvingClient = ResolvingClient;

    impl ResolvingClient {
        pub fn new(_: Arc<dyn EndpointResolver>, _: impl Into<String>, _: ClientTuning) -> Self {
            Self(0)
        }
    }

    impl ConsumedClient for ResolvingClient {
        type Options = u32;

        fn parse_options(options: &ClientOptions<'_>) -> Result<u32, ClientOptionsError> {
            let size = options.deserialize::<Options>()?.size.unwrap_or(1);
            crate::PARSED.with(|parsed| parsed.lock().push(options.binding() == Binding::Local));
            Ok(size)
        }

        fn build(
            _: Arc<dyn EndpointResolver>,
            _: &'static str,
            _: ClientTuning,
            size: u32,
        ) -> Self {
            Self(size)
        }
    }

    impl SizedApi for ResolvingClient {
        fn size(&self) -> u32 {
            self.0
        }
    }

    /// The adapter's registry: reports the size as its error.
    #[async_trait::async_trait]
    impl FakeRegistryApi for ResolvingClient {
        async fn register(
            &self,
            _: (String, String),
            _: Vec<(gts::GtsId, serde_json::Value)>,
            _: Policy,
        ) -> Result<(), String> {
            Err(format!("size {}", self.0))
        }
    }
}

/// Hand-written clients whose `new` does not return `Self`.
mod handwritten {
    #![allow(clippy::new_ret_no_self, reason = "the case under test")]

    use std::marker::PhantomData;
    use std::sync::Arc;

    use toolkit::contract_support::wiring::ClientTuning;
    use toolkit::discovery::EndpointResolver;

    pub trait WrappedApi: Send + Sync {
        fn layers(&self) -> [&'static str; 2];
    }

    pub trait OpaqueApi: Send + Sync {
        fn provider(&self) -> &'static str;
    }

    /// Does not implement the contract; what its `new` returns does.
    pub struct Client(&'static str);

    pub struct Cached(Client);

    impl Client {
        pub fn new(_: Arc<dyn EndpointResolver>, from: &'static str, _: ClientTuning) -> Cached {
            Cached(Self(from))
        }
    }

    impl WrappedApi for Cached {
        fn layers(&self) -> [&'static str; 2] {
            ["cached", self.0.0]
        }
    }

    /// Generic, so its arguments are written out in `resolving_client`.
    pub struct OpaqueClient<T>(&'static str, PhantomData<T>);

    impl<T: Send + Sync> OpaqueClient<T> {
        pub fn new(
            _: Arc<dyn EndpointResolver>,
            from: &'static str,
            _: ClientTuning,
        ) -> impl OpaqueApi {
            Self(from, PhantomData)
        }
    }

    impl<T: Send + Sync> OpaqueApi for OpaqueClient<T> {
        fn provider(&self) -> &'static str {
            self.0
        }
    }
}

thread_local! {
    /// Whether each `parse_options` on this thread was for a local binding.
    static PARSED: Mutex<Vec<bool>> = const { Mutex::new(Vec::new()) };
}

#[toolkit::consumes(contract = tuned::SizedApi, from = "sized")]
#[toolkit::gear(
    name = "options-user",
    gts_publication(crates = [crate], publisher = tuned),
)]
#[derive(Default)]
pub struct OptionsUser;

#[async_trait::async_trait]
impl toolkit::Gear for OptionsUser {
    async fn init(&self, _: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Its resolving client has only `new`.
#[toolkit::consumes(contract = fake_publisher::FakeRegistryApi, from = "fake-registry")]
#[toolkit::gear(name = "plain-user")]
#[derive(Default)]
pub struct PlainUser;

#[async_trait::async_trait]
impl toolkit::Gear for PlainUser {
    async fn init(&self, _: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

#[toolkit::consumes(
    from = "handwritten",
    contract = [
        handwritten::WrappedApi(resolving_client = handwritten::Client),
        handwritten::OpaqueApi(resolving_client = handwritten::OpaqueClient::<u8>),
    ],
)]
#[toolkit::gear(name = "handwritten-user")]
#[derive(Default)]
pub struct HandwrittenUser;

#[async_trait::async_trait]
impl toolkit::Gear for HandwrittenUser {
    async fn init(&self, _: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A gear that publishes through the adapter with options and consumes the same
/// contract with the given client. In a module of its own: the generated wire
/// fns are named after the contract and the provider.
macro_rules! publishing_consumer {
    ($module:ident, $name:tt, $($client:tt)+) => {
        mod $module {
            #[toolkit::consumes(
                contract = crate::fake_publisher::FakeRegistryApi,
                from = "fake-registry",
                resolving_client = $($client)+,
            )]
            #[toolkit::gear(
                name = $name,
                gts_publication(crates = [crate], publisher = crate::tuned),
            )]
            #[derive(Default)]
            pub struct Publisher;

            #[async_trait::async_trait]
            impl toolkit::Gear for Publisher {
                async fn init(&self, _: &toolkit::GearCtx) -> anyhow::Result<()> {
                    Ok(())
                }
            }
        }
    };
}
publishing_consumer!(
    plain_consumer,
    "plain-consumer",
    crate::fake_publisher::ResolvingClient
);
publishing_consumer!(
    tuned_consumer,
    "tuned-consumer",
    crate::tuned::ResolvingClient
);

struct NoEndpoint;

#[async_trait::async_trait]
impl EndpointResolver for NoEndpoint {
    async fn resolve_endpoint(&self, _: &str) -> Result<Option<String>, ResolveError> {
        Ok(None)
    }
}

fn consumer_wire(owner: &str) -> WireFn {
    toolkit::inventory::iter::<toolkit::discovery::ConsumerRegistration>
        .into_iter()
        .find(|registration| registration.owner_gear == owner)
        .expect("a linked consumer")
        .wire
}

fn publisher_wire() -> WireFn {
    OptionsUser::__TOOLKIT_GTS_PUBLICATION.wire
}

fn wire(wire: WireFn, hub: &ClientHub, options: Option<Value>) -> anyhow::Result<WireOutcome> {
    let hub = hub.with_client_options(options.map(ClientOptionsBlock::new));
    wire(&hub, Arc::new(NoEndpoint), ClientTuning::default())
}

async fn registry_error(hub: &ClientHub) -> String {
    let options = toolkit::gts_publication::GtsPublicationOptions::default();
    hub.get::<fake_publisher::Registry>()
        .unwrap()
        .register(
            (String::new(), String::new()),
            Vec::new(),
            fake_publisher::Policy::of(options, None),
        )
        .await
        .unwrap_err()
}

#[tokio::test]
async fn both_wire_fns_build_the_client_from_its_options() {
    for (options, size) in [
        (Some(json!({ "size": 7 })), 7),
        (Some(json!({})), 1),
        (None, 1),
    ] {
        let hub = ClientHub::new();
        let view = hub.for_gear("options-user");
        let outcome = wire(consumer_wire("options-user"), &view, options.clone()).unwrap();
        assert_eq!(outcome, WireOutcome::Remote);
        assert_eq!(view.get::<dyn tuned::SizedApi>().unwrap().size(), size);

        let outcome = wire(publisher_wire(), &view, options).unwrap();
        assert_eq!(outcome, WireOutcome::Remote);
        assert_eq!(registry_error(&view).await, format!("size {size}"));
    }
}

/// The error names the gear, the dependency and the path, not the value, for
/// a remote binding as for a local one, where no client is built.
#[test]
fn both_wire_fns_refuse_invalid_options_for_either_binding() {
    let remote = ClientHub::new();
    let local = ClientHub::new();
    local.register::<dyn tuned::SizedApi>(Arc::new(LocalSized));
    local.register::<fake_publisher::Registry>(Arc::new(fake_publisher::LocalRegistry::default()));
    for hub in [&remote, &local] {
        let view = hub.for_gear("options-user");
        for (wire_fn, dep) in [
            (consumer_wire("options-user"), "sized"),
            (publisher_wire(), fake_publisher::PROVIDER),
        ] {
            let options = json!({ "size": "hunter2" });
            let error = format!("{:#}", wire(wire_fn, &view, Some(options)).unwrap_err());
            for part in [
                "gear `options-user`".to_owned(),
                format!("from `{dep}`"),
                format!("`gears.options-user.clients.consumes.{dep}.options`"),
                "`size`: invalid type: string, expected u32".to_owned(),
            ] {
                assert!(error.contains(&part), "`{part}` missing from: {error}");
            }
            assert!(!error.contains("hunter2"), "{error}");
        }
        assert!(!view.has_remote_proxy::<dyn tuned::SizedApi>());
        assert!(!view.has_remote_proxy::<fake_publisher::Registry>());
    }

    // Valid ones are parsed as local and the shared clients stay.
    PARSED.with(|parsed| parsed.lock().clear());
    let view = local.for_gear("options-user");
    for wire_fn in [consumer_wire("options-user"), publisher_wire()] {
        let outcome = wire(wire_fn, &view, Some(json!({ "size": 7 }))).unwrap();
        assert_eq!(outcome, WireOutcome::Local);
    }
    assert_eq!(view.get::<dyn tuned::SizedApi>().unwrap().size(), 0);
    assert_eq!(PARSED.with(|parsed| parsed.lock().clone()), [true, true]);
}

struct LocalSized;

impl tuned::SizedApi for LocalSized {
    fn size(&self) -> u32 {
        0
    }
}

/// Source compatibility: no `ConsumedClient` impl is needed, and the block is
/// left unread, which the runtime reports.
#[tokio::test]
async fn a_client_with_only_a_constructor_leaves_the_options_unread() {
    let hub = ClientHub::new();
    let view = hub.for_gear("plain-user");
    let block = ClientOptionsBlock::new(json!({ "anything": [1] }));
    let wiring = view.with_client_options(Some(block.clone()));

    let outcome =
        consumer_wire("plain-user")(&wiring, Arc::new(NoEndpoint), ClientTuning::default())
            .unwrap();

    assert_eq!(outcome, WireOutcome::Remote);
    assert_eq!(registry_error(&view).await, "unreachable");
    assert!(!block.was_read());
}

/// Collects formatted log lines.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The publication reuses the consumed client and validates its options
/// against the adapter's. It warns when that client was built without them.
#[tokio::test]
async fn a_publication_reuses_the_consumed_client_and_reports_unapplied_options() {
    for (gear, publication, error, warnings) in [
        (
            "plain-consumer",
            plain_consumer::Publisher::__TOOLKIT_GTS_PUBLICATION.wire,
            "unreachable",
            1,
        ),
        (
            "tuned-consumer",
            tuned_consumer::Publisher::__TOOLKIT_GTS_PUBLICATION.wire,
            "size 7",
            0,
        ),
    ] {
        let view = ClientHub::new().for_gear(gear);
        let logs = Captured::default();
        let writer = logs.clone();
        let guard = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
            .with_ansi(false)
            .finish()
            .set_default();
        for wire_fn in [consumer_wire(gear), publication] {
            let outcome = wire(wire_fn, &view, Some(json!({ "size": 7 }))).unwrap();
            assert_eq!(outcome, WireOutcome::Remote);
        }
        drop(guard);

        assert_eq!(registry_error(&view).await, error, "the consumed client");
        let logs = String::from_utf8(logs.0.lock().clone()).unwrap();
        assert_eq!(
            logs.matches("valid but not applied to the publication")
                .count(),
            warnings,
            "{logs}"
        );
        let path = format!("gears.{gear}.clients.consumes.fake-registry.options");
        assert_eq!(logs.matches(&path).count(), warnings, "{logs}");

        // Reusing the client does not skip the validation.
        assert!(wire(publication, &view, Some(json!({ "size": "seven" }))).is_err());
    }
}

/// Source compatibility: `new` may return any type that implements the
/// contract, not only the type `resolving_client` names.
#[test]
fn a_constructor_may_return_another_type_than_its_own() {
    let hub = ClientHub::new();
    let view = hub.for_gear("handwritten-user");
    let registrations = toolkit::inventory::iter::<toolkit::discovery::ConsumerRegistration>
        .into_iter()
        .filter(|registration| registration.owner_gear == "handwritten-user");
    for registration in registrations {
        let outcome = wire(registration.wire, &view, None).unwrap();
        assert_eq!(outcome, WireOutcome::Remote);
    }

    let wrapped = view.get::<dyn handwritten::WrappedApi>().unwrap();
    assert_eq!(wrapped.layers(), ["cached", "handwritten"]);
    let opaque = view.get::<dyn handwritten::OpaqueApi>().unwrap();
    assert_eq!(opaque.provider(), "handwritten");
}
