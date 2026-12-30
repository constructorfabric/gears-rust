//! What the runtime plans lazy bindings from: the concrete gear types, the
//! system group and the provider's wiring config. The plans themselves are
//! tested in `binding_tests.rs`, whole startups in the `api-contracts` example.

use std::collections::HashMap;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{DbOptions, HostRuntime};
use crate::binding::{BindingDemand, BindingTarget, ProviderRegistration, Refusal, type_id_of};
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::context::GearCtx;
use crate::contracts::{Gear, SystemCapability};
use crate::registry::RegistryBuilder;

trait ParcelApi: Send + Sync {}

struct Provider;
struct Impostor;
struct Consumer;

#[async_trait::async_trait]
impl Gear for Provider {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}
#[async_trait::async_trait]
impl Gear for Impostor {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}
#[async_trait::async_trait]
impl Gear for Consumer {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}
impl SystemCapability for Provider {}

static DEMAND: BindingDemand = BindingDemand {
    owner_gear: "consumer",
    dep_gear: "provider",
    contract: type_id_of::<dyn ParcelApi>,
    name: "ParcelApi",
    install: Some(|_, _, _| Ok(())),
};
static PROVIDES: ProviderRegistration = ProviderRegistration {
    provider: type_id_of::<Provider>,
    contract: type_id_of::<dyn ParcelApi>,
    config_key: "parcel_api",
    local: true,
};
static PROVIDES_GRPC: ProviderRegistration = ProviderRegistration {
    provider: type_id_of::<Provider>,
    contract: type_id_of::<dyn ParcelApi>,
    config_key: "parcel_api",
    local: false,
};

struct Config(HashMap<String, serde_json::Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

/// The route planned with `provider` in the process, as a system gear if
/// `system`, and `wiring` as its `clients.provides.parcel_api`.
fn route(
    declared: &'static ProviderRegistration,
    provider: Option<Arc<dyn Gear>>,
    system: bool,
    wiring: Option<serde_json::Value>,
) -> Result<BindingTarget, Refusal> {
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta("consumer", &[], Arc::new(Consumer));
    if let Some(provider) = provider {
        builder.register_core_with_meta("provider", &[], provider);
    }
    if system {
        builder.register_system_with_meta("provider", Arc::new(Provider));
    }
    let config = wiring.map(|wiring| {
        let clients = serde_json::json!({ "provides": { "parcel_api": wiring } });
        (
            "provider".to_owned(),
            serde_json::json!({ "clients": clients }),
        )
    });
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().unwrap(),
        Arc::new(Config(config.into_iter().collect())),
        DbOptions::None,
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    );
    let plans = runtime.binding_plans(&[&DEMAND], &[declared]);
    assert_eq!(plans.len(), 1);
    plans[0].route.map(|(target, _)| target)
}

#[tokio::test]
async fn the_provider_is_known_by_its_concrete_type_and_group() {
    let local = Ok(BindingTarget::Local("provider"));
    let provider = || Some(Arc::new(Provider) as Arc<dyn Gear>);
    assert_eq!(route(&PROVIDES, provider(), false, None), local);
    assert_eq!(
        route(&PROVIDES, Some(Arc::new(Impostor)), false, None),
        Err(Refusal::Undeclared)
    );
    assert_eq!(
        route(&PROVIDES, provider(), true, None),
        Err(Refusal::SystemProvider)
    );
    assert_eq!(
        route(&PROVIDES, None, false, None),
        Ok(BindingTarget::OwnProxy)
    );
}

/// A provider without `local` is a local target only when its config makes it
/// register a transport client here.
#[tokio::test]
async fn a_configured_transport_makes_a_grpc_only_provider_local() {
    let wired = |wiring| route(&PROVIDES_GRPC, Some(Arc::new(Provider)), false, wiring);
    let grpc = serde_json::json!({ "transport": "grpc", "endpoint": "http://provider:50051" });
    assert_eq!(wired(None), Ok(BindingTarget::OwnProxy));
    assert_eq!(wired(Some(grpc)), Ok(BindingTarget::Local("provider")));
    // Reported by the provider's own wiring, not here.
    let malformed = serde_json::json!({ "bogus": 1 });
    assert_eq!(wired(Some(malformed)), Ok(BindingTarget::OwnProxy));
}
