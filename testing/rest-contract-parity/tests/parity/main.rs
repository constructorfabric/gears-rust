//! A contract declared with `#[toolkit::contract(..., rest(...))]` must behave
//! on the wire exactly like the standalone projection it replaces: the same
//! binding, `OpenAPI` document, requests, attempts, errors and answers.
//!
//! Every migration target of the binding DESIGN is compared here before its
//! gear switches, and API Contracts v2 after it switched.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

mod harness;
mod lists;
mod sample;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{Extension, Router};
use rest_contract_parity as twin;
use serde_json::{Value, json};
use toolkit::Page;
use toolkit::api::OpenApiRegistry;
use toolkit::api::rest::extract::RedactJsonErrors;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

use harness::{Form, Pair, Reply, compare, compare_timeouts};

/// Long enough for a loaded machine: only `compare_timeouts` waits for it.
const TIMEOUT: Duration = Duration::from_secs(20);
const SHORT_TIMEOUT: Duration = Duration::from_millis(700);

/// A form whose routes and client are both generated.
macro_rules! generated {
    ($timeout:expr, $module:path, $client:ident, $register:ident, $binding:ident) => {{
        use $module as sdk;
        Form::new($timeout, &sdk::$binding(), |config, router, openapi| {
            let client = sdk::$client::new(config).unwrap();
            sdk::$register(router, openapi, Arc::new(client))
        })
        .await
    }};
}

/// Declares the two tests of a projection.
macro_rules! parity {
    ($name:ident, $pair:ident, overrides = $overrides:expr) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn contract_and_http() {
                compare(&$pair(TIMEOUT).await, &$overrides).await;
            }

            #[tokio::test]
            async fn timeouts() {
                compare_timeouts(&$pair(SHORT_TIMEOUT).await, &$overrides).await;
            }
        }
    };
}

/// A projection whose routes and clients are generated in both forms.
macro_rules! generated_pair {
    ($pair:ident, $standalone:path, $combined:path, $client:ident, $register:ident, $binding:ident) => {
        async fn $pair(timeout: Duration) -> Pair {
            Pair {
                standalone: generated!(timeout, $standalone, $client, $register, $binding),
                combined: generated!(timeout, $combined, $client, $register, $binding),
            }
        }
    };
}

// API Contracts v2, already combined in its SDK.

generated_pair!(
    payment_v2_pair,
    twin::payment_v2,
    api_contracts_sdk::rest_v2,
    PaymentApiV2RestClient,
    register_payment_api_v2_rest_routes,
    payment_api_v2_rest_http_binding
);
parity!(payment_v2, payment_v2_pair, overrides = no_overrides());

// License Enforcement: the gear registers the two lists by hand.

async fn license_enforcement_pair(timeout: Duration) -> Pair {
    use license_enforcement_sdk::rest as sdk;
    let standalone = Form::new(
        timeout,
        &sdk::license_enforcement_api_rest_http_binding(),
        |config, router, openapi| {
            let client = Arc::new(sdk::LicenseEnforcementApiRestClient::new(config).unwrap());
            let router = sdk::register_license_enforcement_api_rest_routes(
                router,
                openapi,
                Arc::clone(&client) as _,
            );
            lists::register_list_routes(router, openapi, client)
        },
    )
    .await;
    Pair {
        standalone,
        combined: generated!(
            timeout,
            twin::license_enforcement_sdk,
            LicenseEnforcementApiRestClient,
            register_license_enforcement_api_rest_routes,
            license_enforcement_api_rest_http_binding
        ),
    }
}
parity!(
    license_enforcement,
    license_enforcement_pair,
    overrides = [("CheckExplainRequest", check_explain_request())]
);

// Quota Resolver: the tenant-plane route is bound to a rate-limit zone by hand
// in both forms, so there the client is what differs.

generated_pair!(
    platform_quota_resolver_pair,
    quota_resolver_sdk::rest,
    twin::quota_resolver_sdk,
    PlatformQuotaResolverApiRestClient,
    register_platform_quota_resolver_api_rest_routes,
    platform_quota_resolver_api_rest_http_binding
);
parity!(
    platform_quota_resolver,
    platform_quota_resolver_pair,
    overrides = no_overrides()
);

/// The contract of the SDK over the client of its twin.
struct Bridge<C>(C);

#[async_trait]
impl quota_resolver_sdk::QuotaResolverApi
    for Bridge<twin::quota_resolver_sdk::QuotaResolverApiRestClient>
{
    async fn quota_state(
        &self,
        ctx: SecurityContext,
        request: quota_resolver_sdk::models::QuotaStateRequest,
    ) -> Result<Page<quota_resolver_sdk::models::QuotaState>, CanonicalError> {
        twin::quota_resolver_sdk::QuotaResolverApi::quota_state(&self.0, ctx, request).await
    }
}

async fn quota_resolver_pair(timeout: Duration) -> Pair {
    use quota_resolver_sdk::rest as sdk;
    use twin::quota_resolver_sdk as combined;
    Pair {
        standalone: Form::new(
            timeout,
            &sdk::quota_resolver_api_rest_http_binding(),
            |config, router, openapi| {
                let client = sdk::QuotaResolverApiRestClient::new(config).unwrap();
                sdk::register_quota_state_route(router, openapi, Arc::new(client))
            },
        )
        .await,
        combined: Form::new(
            timeout,
            &combined::quota_resolver_api_rest_http_binding(),
            |config, router, openapi| {
                let client = combined::QuotaResolverApiRestClient::new(config).unwrap();
                sdk::register_quota_state_route(router, openapi, Arc::new(Bridge(client)))
            },
        )
        .await,
    }
}
parity!(
    quota_resolver,
    quota_resolver_pair,
    overrides = no_overrides()
);

// AuthN Resolver: the SDK exports hand-written clients and wraps the generated
// routes. The routes are compared twice: over the generated client of the twin,
// and over the exported client, which consumers use and which has to survive the
// migration.

#[async_trait]
impl authn_resolver_sdk::AuthNResolverApi
    for Bridge<twin::authn_resolver_sdk::AuthNResolverApiRestClient>
{
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: authn_resolver_sdk::AuthenticationRequest,
    ) -> Result<authn_resolver_sdk::AuthenticationOutcome, CanonicalError> {
        twin::authn_resolver_sdk::AuthNResolverApi::authenticate(&self.0, ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: authn_resolver_sdk::ClientCredentialsRequest,
    ) -> Result<authn_resolver_sdk::ClientCredentialsOutcome, CanonicalError> {
        twin::authn_resolver_sdk::AuthNResolverApi::exchange_client_credentials(&self.0, ctx, req)
            .await
    }
}

async fn authn_resolver_pair(timeout: Duration) -> Pair {
    use twin::authn_resolver_sdk as combined;
    let client = |config: ClientConfig| combined::AuthNResolverApiRestClient::new(config).unwrap();
    Pair {
        standalone: Form::new(
            timeout,
            &authn_resolver_sdk::auth_n_resolver_api_rest_http_binding(),
            |config, router, openapi| {
                authn_resolver_sdk::register_auth_n_resolver_api_rest_routes(
                    router,
                    openapi,
                    Arc::new(Bridge(client(config))),
                )
            },
        )
        .await,
        combined: Form::new(
            timeout,
            &combined::auth_n_resolver_api_rest_http_binding(),
            |config, router: Router, openapi: &dyn OpenApiRegistry| {
                combined::register_auth_n_resolver_api_rest_routes(
                    router,
                    openapi,
                    Arc::new(client(config)),
                )
                .route_layer(Extension(RedactJsonErrors))
            },
        )
        .await,
    }
}
parity!(
    authn_resolver,
    authn_resolver_pair,
    overrides = [("ClientCredentialsRequest", client_credentials_request())]
);

/// The contract of the twin over the client that the SDK exports.
struct Exported(authn_resolver_sdk::AuthNResolverApiRestClient);

#[async_trait]
impl twin::authn_resolver_sdk::AuthNResolverApi for Exported {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: authn_resolver_sdk::AuthenticationRequest,
    ) -> Result<authn_resolver_sdk::AuthenticationOutcome, CanonicalError> {
        authn_resolver_sdk::AuthNResolverApi::authenticate(&self.0, ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: authn_resolver_sdk::ClientCredentialsRequest,
    ) -> Result<authn_resolver_sdk::ClientCredentialsOutcome, CanonicalError> {
        authn_resolver_sdk::AuthNResolverApi::exchange_client_credentials(&self.0, ctx, req).await
    }
}

async fn authn_exported_pair(timeout: Duration) -> Pair {
    use twin::authn_resolver_sdk as combined;
    // It refuses plain HTTP unless told otherwise.
    let client = |config: ClientConfig| {
        let config = config.with_require_tls(false);
        authn_resolver_sdk::AuthNResolverApiRestClient::new(config).unwrap()
    };
    Pair {
        standalone: Form::new(
            timeout,
            &authn_resolver_sdk::auth_n_resolver_api_rest_http_binding(),
            |config, router, openapi| {
                authn_resolver_sdk::register_auth_n_resolver_api_rest_routes(
                    router,
                    openapi,
                    Arc::new(client(config)),
                )
            },
        )
        .await,
        combined: Form::new(
            timeout,
            &combined::auth_n_resolver_api_rest_http_binding(),
            |config, router: Router, openapi: &dyn OpenApiRegistry| {
                combined::register_auth_n_resolver_api_rest_routes(
                    router,
                    openapi,
                    Arc::new(Exported(client(config))),
                )
                .route_layer(Extension(RedactJsonErrors))
            },
        )
        .await,
    }
}
parity!(
    authn_exported_client,
    authn_exported_pair,
    overrides = [("ClientCredentialsRequest", client_credentials_request())]
);

/// The exported client sends what the generated one sends. Its answers to a
/// failure differ on purpose: a gateway's 502 or 504 means that the resolver is
/// unavailable, and no text of the peer gets through. A migration that swaps it
/// for the generated client fails here.
#[tokio::test]
async fn the_exported_authn_client_keeps_its_requests_and_its_errors() {
    let exported = authn_exported_pair(TIMEOUT).await.combined;
    let generated = authn_resolver_pair(TIMEOUT).await.combined;
    let overrides = [("ClientCredentialsRequest", client_credentials_request())];
    let operations = harness::operations(&exported.openapi, &overrides);
    assert_eq!(operations.len(), 2);
    for operation in operations {
        let name = &operation.name;
        let success = Reply::json(200, &operation.response);
        let sent = exported.call(&operation.call, &success).await;
        assert_eq!(
            sent,
            generated.call(&operation.call, &success).await,
            "{name}"
        );
        assert_eq!(sent.attempts.len(), 1, "{name}");

        for status in [502, 504] {
            let reply = Reply::json(status, &json!({ "error": "peer detail" }));
            let ours = exported.call(&operation.call, &reply).await;
            let theirs = generated.call(&operation.call, &reply).await;
            assert_eq!(ours.attempts, theirs.attempts, "{name}, {status}");
            assert!(ours.answer.line.starts_with("503"), "{name}: {ours:?}");
            assert!(!theirs.answer.line.starts_with("503"), "{name}: {theirs:?}");
            assert!(!ours.answer.body.contains("peer detail"), "{ours:?}");
        }
    }
}

// AuthZ Resolver and License Resolver.

generated_pair!(
    authz_resolver_pair,
    authz_resolver_sdk::rest,
    twin::authz_resolver_sdk,
    AuthZResolverApiRestClient,
    register_auth_z_resolver_api_rest_routes,
    auth_z_resolver_api_rest_http_binding
);
parity!(
    authz_resolver,
    authz_resolver_pair,
    overrides = no_overrides()
);

generated_pair!(
    platform_license_resolver_pair,
    license_resolver_sdk::rest,
    twin::license_resolver_sdk,
    PlatformLicenseResolverApiRestClient,
    register_platform_license_resolver_api_rest_routes,
    platform_license_resolver_api_rest_http_binding
);
parity!(
    platform_license_resolver,
    platform_license_resolver_pair,
    overrides = no_overrides()
);

generated_pair!(
    license_resolver_pair,
    license_resolver_sdk::rest,
    twin::license_resolver_sdk,
    LicenseResolverApiRestClient,
    register_license_resolver_api_rest_routes,
    license_resolver_api_rest_http_binding
);
parity!(
    license_resolver,
    license_resolver_pair,
    overrides = no_overrides()
);

// Quota Enforcement: three projections under one base path.

generated_pair!(
    quota_manager_pair,
    quota_enforcement_sdk::rest,
    twin::quota_enforcement_sdk,
    QuotaManagerApiRestClient,
    register_quota_manager_api_rest_routes,
    quota_manager_api_rest_http_binding
);
parity!(
    quota_manager,
    quota_manager_pair,
    overrides = no_overrides()
);

generated_pair!(
    quota_enforcement_pair,
    quota_enforcement_sdk::rest,
    twin::quota_enforcement_sdk,
    QuotaEnforcementApiRestClient,
    register_quota_enforcement_api_rest_routes,
    quota_enforcement_api_rest_http_binding
);
parity!(
    quota_enforcement,
    quota_enforcement_pair,
    overrides = no_overrides()
);

generated_pair!(
    quota_operator_pair,
    quota_enforcement_sdk::rest,
    twin::quota_enforcement_sdk,
    QuotaOperatorApiRestClient,
    register_quota_operator_api_rest_routes,
    quota_operator_api_rest_http_binding
);
parity!(
    quota_operator,
    quota_operator_pair,
    overrides = no_overrides()
);

fn no_overrides() -> [(&'static str, Value); 0] {
    []
}

/// Its schema documents both objects without their properties.
fn check_explain_request() -> Value {
    json!({
        "subject": { "type": sample::TEXT, "id": "tenant", "metadata": { "seats": 1 } },
        "resource": { "type": sample::TEXT, "metadata": {} }
    })
}

/// The digest has a fixed length.
fn client_credentials_request() -> Value {
    json!({
        "client_id": "client",
        "client_secret": "secret",
        "scopes": ["read", "write"],
        "fresh": true,
        "replace_if_token_sha256": "A".repeat(43)
    })
}

/// The three Quota Enforcement projections share a base path and a host: axum
/// panics on a repeated route, and the ids must differ too.
#[tokio::test]
async fn quota_enforcement_projections_share_one_host() {
    use twin::quota_enforcement_sdk as combined;
    let form = Form::new(
        TIMEOUT,
        &combined::quota_manager_api_rest_http_binding(),
        |config, router, openapi| {
            let manager = combined::QuotaManagerApiRestClient::new(config.clone()).unwrap();
            let enforcement = combined::QuotaEnforcementApiRestClient::new(config.clone()).unwrap();
            let operator = combined::QuotaOperatorApiRestClient::new(config).unwrap();
            let router = combined::register_quota_manager_api_rest_routes(
                router,
                openapi,
                Arc::new(manager),
            );
            let router = combined::register_quota_enforcement_api_rest_routes(
                router,
                openapi,
                Arc::new(enforcement),
            );
            combined::register_quota_operator_api_rest_routes(router, openapi, Arc::new(operator))
        },
    )
    .await;
    let ids: Vec<&Value> = form.openapi["paths"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|item| item.as_object().unwrap().values())
        .map(|operation| &operation["operationId"])
        .collect();
    let unique: std::collections::HashSet<_> = ids.iter().map(|id| id.as_str().unwrap()).collect();
    assert_eq!(ids.len(), 22);
    assert_eq!(unique.len(), ids.len(), "{}", json!(ids));
}
