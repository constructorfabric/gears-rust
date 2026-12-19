//! [`OperationBuilder`](toolkit::api::operation_builder::OperationBuilder)
//! route registration for the Account Management gear.
//!
//! Each sub-gear declares its `register_<area>_routes(router, openapi)`
//! function; [`register_routes`] wires them all into the runtime router
//! and attaches the service-level axum extensions consumed by the
//! handlers in [`super::handlers`].
//!
//! The routes are the server side of the SDK's REST projection
//! (`account_management_sdk::rest`): every contract method is
//! `#[server_manual]` and served by a hand-written route here, so the
//! generated `register_account_management_api_rest_routes` currently adds
//! none. It is still mounted, with the local client, so a method added to
//! the projection without `#[server_manual]` is served without further
//! wiring.

use std::sync::Arc;

use account_management_sdk::AccountManagementApi;
use axum::Router;
use toolkit::api::OpenApiRegistry;

use crate::api::rest::handlers::conversions::ConcreteConversionService;
use crate::api::rest::handlers::tenants::ConcreteTenantService;
use crate::client::AccountManagementClientImpl;
use crate::domain::metadata::service::MetadataService;
use crate::domain::service_account::service::ServiceAccountService;
use crate::domain::user::service::UserService;

mod conversions;
mod me;
mod metadata;
mod service_accounts;
mod tenants;
mod users;

/// Wire every Account Management REST route into the supplied
/// `router`. Called once from
/// [`crate::gear::AccountManagementGear::register_rest`].
///
/// The routes are served by the services passed in, never by a
/// `ClientHub` lookup: a hub entry wired to a remote provider would
/// forward the request instead of serving it.
pub fn register_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
    tenant_service: Arc<ConcreteTenantService>,
    metadata_service: Arc<MetadataService>,
    user_service: Arc<UserService>,
    service_account_service: Arc<ServiceAccountService>,
    conversion_service: Arc<ConcreteConversionService>,
) -> Router {
    router = tenants::register_tenants_routes(router, openapi);
    router = metadata::register_metadata_routes(router, openapi);
    router = users::register_users_routes(router, openapi);
    router = service_accounts::register_service_accounts_routes(router, openapi);
    router = conversions::register_conversions_routes(router, openapi);
    router = me::register_me_routes(router, openapi);
    let api: Arc<dyn AccountManagementApi> = Arc::new(AccountManagementClientImpl::new(
        Arc::clone(&tenant_service),
        Arc::clone(&user_service),
        Arc::clone(&service_account_service),
        Arc::clone(&metadata_service),
    ));
    router = account_management_sdk::rest::register_account_management_api_rest_routes(
        router, openapi, api,
    );
    router = router.layer(axum::Extension(tenant_service));
    router = router.layer(axum::Extension(metadata_service));
    router = router.layer(axum::Extension(user_service));
    router = router.layer(axum::Extension(service_account_service));
    router = router.layer(axum::Extension(conversion_service));
    router
}
