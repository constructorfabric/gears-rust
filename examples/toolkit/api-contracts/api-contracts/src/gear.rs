//! Gear definition and wiring for api-contracts.
//!
//! Demonstrates `#[toolkit::provides]` auto-wiring: the producer gear
//! declares the contract + a local factory; the macro emits the
//! `wire_payment_api` method that handles IR validation, config-driven
//! transport selection (local / REST / gRPC), and `ClientHub` registration.

use std::sync::{Arc, OnceLock};

use api_contracts_sdk::{PaymentApi, PaymentApiV2};
use async_trait::async_trait;
use toolkit::api::OpenApiRegistry;
use toolkit::{Gear, GearCtx, RestApiCapability};
use toolkit_contract::policy::PolicyStack;

use crate::api::rest::routes;
use crate::domain::local_client::{PaymentApiV2LocalClient, PaymentLocalClient};
use crate::domain::service::PaymentDomainService;

/// The one domain store shared by **both** contract versions.
///
/// The two associated factories and the separate gRPC gear use this store
/// so a charge made through either version can be read through the other.
/// For state owned by a single gear, `local = self.build_local` lets the
/// factory read the gear's own fields.
pub(crate) fn domain_service() -> Arc<PaymentDomainService> {
    static DOMAIN: OnceLock<Arc<PaymentDomainService>> = OnceLock::new();
    Arc::clone(DOMAIN.get_or_init(|| Arc::new(PaymentDomainService::new())))
}

/// api-contracts demo gear — provides [`PaymentApi`].
///
/// Auto-wiring rules (declared via `#[toolkit::provides]`):
///
/// - `transports = [local, rest]` — match the default feature set
///   (`rest-client`). The `grpc-client` Cargo feature is opt-in and used
///   by the dedicated gRPC integration test, which constructs the gRPC
///   client manually.
/// - Default policies: `[TracingPolicy]` (applied inside the local client).
/// - Wiring config path:
///   `gears.api-contracts.clients.provides.payment_api`.
/// Two `#[toolkit::provides]` attributes stack: the gear provides both major
/// versions of the payment contract side by side (ADR-0007). Because the trait
/// names differ, each gets its own `wire_*` method and its own wiring config
/// key (`clients.provides.payment_api` / `clients.provides.payment_api_v2`) with no
/// collision.
///
/// v2 also declares `expose = [rest]`: the host mounts its generated routes, and
/// they always answer from `build_local_v2`, even when configuration gives the
/// consumers in this process a remote client. v1 keeps the hand-written
/// `RestApiCapability` below because two of its routes stream. The host joins
/// both and refuses to start on a route or operation id they share.
///
/// The gRPC service of `PaymentApi` is hosted by a separate gear,
/// [`crate::grpc_gear::ApiContractsGrpc`] (feature `grpc-server`).
#[toolkit::gear(name = "api-contracts", capabilities = [rest])]
#[toolkit::provides(
    contract   = api_contracts_sdk::PaymentApi,
    local      = Self::build_local,
    transports = [local, rest],
)]
#[toolkit::provides(
    contract   = api_contracts_sdk::PaymentApiV2,
    local      = Self::build_local_v2,
    transports = [local, rest],
    expose     = [rest],
)]
#[derive(Default)]
pub struct ApiContracts;

impl ApiContracts {
    /// Factory invoked by `#[toolkit::provides]` when wiring resolves to
    /// `ClientWiring::Local`. Signature matches the macro's contract:
    /// `fn(&GearCtx, Arc<PolicyStack>) -> anyhow::Result<Arc<dyn Contract>>`.
    // `#[toolkit::provides]` applies `?` to this factory's return value
    // (`#local_path(ctx, __policies)?`), so `Result` is a required part of
    // the macro's calling convention, not incidental — this example's local
    // path just happens to always succeed.
    #[allow(clippy::unnecessary_wraps)]
    fn build_local(
        _ctx: &GearCtx,
        policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PaymentApi>> {
        Ok(Arc::new(PaymentLocalClient::new(
            domain_service(),
            policies,
        )))
    }

    /// v2 counterpart of [`Self::build_local`], backed by the same domain
    /// store so both versions see the same payments.
    #[allow(clippy::unnecessary_wraps)]
    fn build_local_v2(
        _ctx: &GearCtx,
        policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PaymentApiV2>> {
        Ok(Arc::new(PaymentApiV2LocalClient::new(
            domain_service(),
            policies,
        )))
    }
}

#[async_trait]
impl Gear for ApiContracts {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.wire_payment_api(ctx).await?;
        self.wire_payment_api_v2(ctx).await?;
        tracing::info!("api-contracts initialized");
        Ok(())
    }
}

impl RestApiCapability for ApiContracts {
    fn register_rest(
        &self,
        ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let service = ctx.client_hub().get::<dyn PaymentApi>()?;

        // The macro-generated v1 routes plus the two manual streaming routes
        // (`list_payments` over SSE and `stream_payments` over
        // `multipart/mixed`, both `#[server_manual]`). The v2 routes under
        // `/api-contracts/v2` (ADR-0007 parallel versions) come from `expose`.
        Ok(routes::register_routes(router, openapi, service))
    }
}
