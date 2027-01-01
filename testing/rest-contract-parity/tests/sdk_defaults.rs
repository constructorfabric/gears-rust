//! SDKs with generated REST projections always ship the REST clients and the
//! route registration, whatever Cargo features a build selects.
//!
//! The first test builds the client of every projection and registers the
//! generated routes over it, without sending a request. No crate of this
//! workspace selects the REST features of these SDKs, so it does not compile if
//! a projection loses `unconditional`. The second keeps the old feature names
//! as aliases that select nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use toml::{Table, Value};
use toolkit::api::{
    OpenApiInfo, OpenApiRegistry, OpenApiRegistryImpl, RestRegistrar, RestRouteOptions,
    UnknownOperations,
};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_http::HttpError;

const GENERATED_REST_SDKS: [&str; 9] = [
    "examples/toolkit/api-contracts/api-contracts-sdk",
    "gears/system/authn-resolver/authn-resolver-sdk",
    "gears/system/authz-resolver/authz-resolver-sdk",
    "gears/system/license-enforcement/license-enforcement-sdk",
    "gears/system/license-resolver/license-resolver-sdk",
    "gears/system/quota-enforcement/quota-enforcement-sdk",
    "gears/system/quota-resolver/quota-resolver-sdk",
    "gears/system/resource-group/resource-group-sdk",
    "gears/system/tenant-resolver/tenant-resolver-sdk",
];

/// `contract: client, resolving client, registration, registration with options;`
///
/// Returns the contracts whose generated registration adds no route.
macro_rules! exercise_both_sides {
    ($($api:path: $client:ty, $resolving:ty, $register:path, $register_with:path;)+) => {{
        let mut without_routes = Vec::new();
        $(
            let _: fn(Arc<$resolving>) -> Arc<dyn $api> = |client| client;
            let _: fn(Router, &dyn OpenApiRegistry, Arc<dyn $api>) -> Router = $register;

            let plaintext = ClientConfig::new("http://localhost").with_require_tls(true);
            assert!(matches!(
                <$client>::new(plaintext),
                Err(HttpError::InvalidScheme { .. })
            ));
            let config = ClientConfig::new("https://localhost");
            let service: Arc<dyn $api> = Arc::new(<$client>::new(config).unwrap());
            if !publishes_routes(service, $register_with) {
                without_routes.push(stringify!($api));
            }
        )+
        without_routes
    }};
}

type RegisterWith<A> = fn(
    Router,
    &dyn OpenApiRegistry,
    Arc<A>,
    &RestRouteOptions,
) -> Result<Router, UnknownOperations>;

/// Whether `register` puts any path of `service` in the `OpenAPI` document.
/// Options for an unknown operation must be refused before anything is published.
fn publishes_routes<A: ?Sized>(service: Arc<A>, register: RegisterWith<A>) -> bool {
    let openapi = OpenApiRegistryImpl::new();
    let unknown = "nonexistent_operation";
    let options = RestRouteOptions::default().body_limit(unknown, 1);
    let refused = register(Router::new(), &openapi, Arc::clone(&service), &options);
    assert_eq!(
        refused.err(),
        Some(UnknownOperations(vec![unknown.to_owned()]))
    );
    assert!(openapi.operation_specs.is_empty());

    let options = RestRouteOptions::default();
    let _router = register(Router::new(), &openapi, service, &options).unwrap();
    let document = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    !document.paths.paths.is_empty()
}

// The HTTP client starts a background task, so building one needs a runtime.
#[tokio::test]
async fn every_projection_has_clients_and_routes() {
    use api_contracts_sdk as api;
    use authn_resolver_sdk as authn;
    use authz_resolver_sdk as authz;
    use license_enforcement_sdk as enforcement;
    use license_resolver_sdk as license;
    use quota_enforcement_sdk as quota;
    use quota_resolver_sdk as quota_resolver;
    use resource_group_sdk as groups;
    use tenant_resolver_sdk as tenant;

    // A FIPS build has no fallback provider. `toolkit::bootstrap` would install
    // the same one, but this crate does not enable that feature.
    toolkit_security::tls::configured_provider()
        .install_default()
        .unwrap();

    let without_routes = exercise_both_sides! {
        api::PaymentApi: api::PaymentApiRestClient, api::PaymentApiRestResolvingClient,
            api::rest::register_payment_api_rest_routes,
            api::rest::register_payment_api_rest_routes_with;
        api::PaymentApiV2: api::PaymentApiV2RestClient, api::PaymentApiV2RestResolvingClient,
            api::rest_v2::register_payment_api_v2_rest_routes,
            api::rest_v2::register_payment_api_v2_rest_routes_with;
        authn::AuthNResolverApi: authn::AuthNResolverApiRestClient,
            authn::AuthNResolverApiRestResolvingClient,
            authn::register_auth_n_resolver_api_rest_routes,
            authn::register_auth_n_resolver_api_rest_routes_with;
        authz::AuthZResolverApi: authz::AuthZResolverApiRestClient,
            authz::AuthZResolverApiRestResolvingClient,
            authz::rest::register_auth_z_resolver_api_rest_routes,
            authz::rest::register_auth_z_resolver_api_rest_routes_with;
        enforcement::LicenseEnforcementApi: enforcement::LicenseEnforcementApiRestClient,
            enforcement::LicenseEnforcementApiRestResolvingClient,
            enforcement::rest::register_license_enforcement_api_rest_routes,
            enforcement::rest::register_license_enforcement_api_rest_routes_with;
        license::LicenseResolverApi: license::LicenseResolverApiRestClient,
            license::LicenseResolverApiRestResolvingClient,
            license::rest::register_license_resolver_api_rest_routes,
            license::rest::register_license_resolver_api_rest_routes_with;
        license::PlatformLicenseResolverApi: license::PlatformLicenseResolverApiRestClient,
            license::PlatformLicenseResolverApiRestResolvingClient,
            license::rest::register_platform_license_resolver_api_rest_routes,
            license::rest::register_platform_license_resolver_api_rest_routes_with;
        quota::QuotaManagerApi: quota::QuotaManagerApiRestClient,
            quota::QuotaManagerApiRestResolvingClient,
            quota::rest::register_quota_manager_api_rest_routes,
            quota::rest::register_quota_manager_api_rest_routes_with;
        quota::QuotaEnforcementApi: quota::QuotaEnforcementApiRestClient,
            quota::QuotaEnforcementApiRestResolvingClient,
            quota::rest::register_quota_enforcement_api_rest_routes,
            quota::rest::register_quota_enforcement_api_rest_routes_with;
        quota::QuotaOperatorApi: quota::QuotaOperatorApiRestClient,
            quota::QuotaOperatorApiRestResolvingClient,
            quota::rest::register_quota_operator_api_rest_routes,
            quota::rest::register_quota_operator_api_rest_routes_with;
        quota_resolver::PlatformQuotaResolverApi:
            quota_resolver::PlatformQuotaResolverApiRestClient,
            quota_resolver::PlatformQuotaResolverApiRestResolvingClient,
            quota_resolver::rest::register_platform_quota_resolver_api_rest_routes,
            quota_resolver::rest::register_platform_quota_resolver_api_rest_routes_with;
        quota_resolver::QuotaResolverApi: quota_resolver::QuotaResolverApiRestClient,
            quota_resolver::QuotaResolverApiRestResolvingClient,
            quota_resolver::rest::register_quota_state_route,
            quota_resolver::rest::register_quota_resolver_api_rest_routes_with;
        groups::ResourceGroupApi: groups::ResourceGroupApiRestClient,
            groups::ResourceGroupApiRestResolvingClient,
            groups::rest::register_resource_group_api_rest_routes,
            groups::rest::register_resource_group_api_rest_routes_with;
        groups::PlatformResourceGroupReadApi: groups::PlatformResourceGroupReadApiRestClient,
            groups::PlatformResourceGroupReadApiRestResolvingClient,
            groups::rest::register_platform_resource_group_read_api_rest_routes,
            groups::rest::register_platform_resource_group_read_api_rest_routes_with;
        tenant::PlatformTenantResolverApi: tenant::PlatformTenantResolverApiRestClient,
            tenant::PlatformTenantResolverApiRestResolvingClient,
            tenant::register_platform_tenant_resolver_api_rest_routes,
            tenant::register_platform_tenant_resolver_api_rest_routes_with;
    };
    // Every method of these two is `#[server_manual]`.
    assert_eq!(
        without_routes,
        [
            "quota_resolver::QuotaResolverApi",
            "groups::PlatformResourceGroupReadApi",
        ]
    );

    // The combined form also implements the registrar behind `expose = [rest]`.
    assert_registrar::<dyn api::PaymentApiV2>();
}

fn assert_registrar<A: RestRegistrar + ?Sized>() {}

#[test]
fn the_old_feature_names_exist_and_select_nothing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for sdk in GENERATED_REST_SDKS {
        let manifest: Table = fs::read_to_string(root.join(sdk).join("Cargo.toml"))
            .unwrap_or_else(|e| panic!("{sdk}: {e}"))
            .parse()
            .unwrap_or_else(|e| panic!("{sdk}: {e}"));
        let features = manifest["features"].as_table().unwrap();
        let default = features.get("default").and_then(Value::as_array);
        for name in ["rest-client", "rest-server"] {
            let selected = features.get(name).and_then(Value::as_array);
            assert!(
                selected.is_some_and(Vec::is_empty),
                "{sdk}: `{name}` must stay an empty feature, found {selected:?}"
            );
            assert!(
                default.is_none_or(|default| default.iter().all(|f| f.as_str() != Some(name))),
                "{sdk}: `{name}` is a default feature"
            );
        }
    }
}
