//! Publishing through a registry is not consuming it: a gear may also
//! consume the same registry contract for its own business.
use std::sync::Arc;

pub mod adapter {
    use std::sync::Arc;

    pub trait RegistryApi: Send + Sync {}
    pub type Registry = dyn RegistryApi;
    pub const PROVIDER: &str = "registry";

    pub struct ResolvingClient;
    impl ResolvingClient {
        pub fn new(
            _: Arc<dyn toolkit::discovery::EndpointResolver>,
            _: &'static str,
            _: toolkit::contract_support::wiring::ClientTuning,
        ) -> Self {
            Self
        }
    }
    impl toolkit::discovery::ConsumedClient for ResolvingClient {
        type Options = toolkit::discovery::NoClientOptions;
        fn parse_options(
            options: &toolkit::discovery::ClientOptions<'_>,
        ) -> Result<Self::Options, toolkit::discovery::ClientOptionsError> {
            toolkit::discovery::NoClientOptions::accept(options)
        }
        fn build(
            resolver: Arc<dyn toolkit::discovery::EndpointResolver>,
            from_gear: &'static str,
            tuning: toolkit::contract_support::wiring::ClientTuning,
            _: Self::Options,
        ) -> Self {
            Self::new(resolver, from_gear, tuning)
        }
    }
    impl RegistryApi for ResolvingClient {}
    pub type RegistryApiRestResolvingClient = ResolvingClient;

    #[derive(Debug)]
    pub struct Never;
    impl std::fmt::Display for Never {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            Ok(())
        }
    }
    impl std::error::Error for Never {}

    pub fn expired(_: &Never) -> bool {
        false
    }

    pub struct Publication<'a>(&'a Registry);
    impl<'a> Publication<'a> {
        pub fn from_manifest(
            registry: &'a Registry,
            _: &str,
            _: &str,
            _: &[(gts::GtsId, serde_json::Value)],
        ) -> Result<Self, Never> {
            Ok(Self(registry))
        }
        pub fn deadline(self, _: Option<tokio::time::Instant>) -> Self {
            self
        }
        pub fn timeout(self, _: Option<std::time::Duration>) -> Self {
            self
        }
        pub fn retry_backoff(self, _: std::time::Duration, _: std::time::Duration) -> Self {
            self
        }
        pub fn batch_size(self, _: std::num::NonZeroUsize) -> Self {
            self
        }
        pub fn on_pending(self, _: impl FnMut(&Never) + Send) -> Self {
            self
        }
        pub async fn publish(self, _: &tokio_util::sync::CancellationToken) -> Result<(), Never> {
            Ok(())
        }
    }
}

pub fn gts_declarations() -> Vec<(String, String)> {
    Vec::new()
}

#[toolkit::consumes(contract = adapter::RegistryApi, from = "registry")]
#[toolkit::gear(name = "x", gts_publication(crates = [crate], publisher = adapter))]
#[derive(Default)]
pub struct X;

#[async_trait::async_trait]
impl toolkit::Gear for X {
    async fn init(&self, _: &toolkit::GearCtx) -> anyhow::Result<()> {
        let _ = Arc::new(());
        Ok(())
    }
}

fn main() {
    // A registry the co-located provider serves elsewhere (`clients.provides`):
    // the publication wire fn uses its process-wide client and builds none.
    let hub = toolkit::ClientHub::new();
    let provided: Arc<adapter::Registry> = Arc::new(adapter::ResolvingClient);
    hub.register_provided_proxy::<adapter::Registry>(provided);
    let input = toolkit::discovery::WireInput::new(
        Arc::new(toolkit::discovery::NullEndpointResolver),
        toolkit::contract_support::wiring::ClientTuning::default(),
    );
    let view = hub.for_gear("x");
    assert_eq!(
        __toolkit_wire_gts_publisher_for_x(&view, input).unwrap(),
        toolkit::discovery::WireOutcome::Provided
    );
    assert!(!view.has_remote_proxy::<adapter::Registry>());
}
