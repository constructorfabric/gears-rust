//! [`OperationBuilder`](toolkit::api::operation_builder::OperationBuilder)
//! route registration for the Account Management gear.
//!
//! Each sub-gear declares its `register_<area>_routes(router, openapi)`
//! function; [`register_routes`] wires them all into the runtime router
//! and attaches the service-level axum extensions consumed by the
//! handlers in [`super::handlers`].

use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::middleware::map_response;
use axum::response::Response;
use toolkit::api::OpenApiRegistry;

use crate::api::rest::handlers::conversions::ConcreteConversionService;
use crate::api::rest::handlers::tenants::ConcreteTenantService;
use crate::domain::metadata::service::MetadataService;
use crate::domain::service_account::service::ServiceAccountService;
use crate::domain::user::service::UserService;
use crate::domain::user_group::deletion::service::UserGroupDeletionService;
use crate::domain::user_group::membership::service::UserGroupMembershipService;
use crate::domain::user_group::service::UserGroupService;

mod conversions;
mod me;
mod metadata;
mod service_accounts;
mod tenants;
mod user_group_members;
mod user_groups;
mod users;

/// Marks a response as not cacheable: what a caller may see of a person changes with
/// the rights of the caller.
async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Wire every Account Management REST route into the supplied
/// `router`. Called once from
/// [`crate::gear::AccountManagementGear::register_rest`].
#[allow(
    clippy::too_many_arguments,
    reason = "one handle per service, passed by name from one place"
)]
pub fn register_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
    tenant_service: Arc<ConcreteTenantService>,
    metadata_service: Arc<MetadataService>,
    user_service: Arc<UserService>,
    service_account_service: Arc<ServiceAccountService>,
    user_group_service: Arc<UserGroupService>,
    user_group_deletion_service: Arc<UserGroupDeletionService>,
    user_group_membership_service: Arc<UserGroupMembershipService>,
    conversion_service: Arc<ConcreteConversionService>,
) -> Router {
    router = tenants::register_tenants_routes(router, openapi);
    router = metadata::register_metadata_routes(router, openapi);
    // The two parts that answer with the names of people.
    let mut people = Router::new();
    people = users::register_users_routes(people, openapi);
    people = user_group_members::register_user_group_members_routes(people, openapi);
    router = router.merge(people.layer(map_response(no_store)));
    router = service_accounts::register_service_accounts_routes(router, openapi);
    router = user_groups::register_user_groups_routes(router, openapi);
    router = conversions::register_conversions_routes(router, openapi);
    router = me::register_me_routes(router, openapi);
    router = router.layer(axum::Extension(tenant_service));
    router = router.layer(axum::Extension(metadata_service));
    router = router.layer(axum::Extension(user_service));
    router = router.layer(axum::Extension(service_account_service));
    router = router.layer(axum::Extension(user_group_service));
    router = router.layer(axum::Extension(user_group_deletion_service));
    router = router.layer(axum::Extension(user_group_membership_service));
    router = router.layer(axum::Extension(conversion_service));
    router
}
