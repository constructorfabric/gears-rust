//! Zone-based throttling: the shared engine, fed from the gateway's operation
//! specs and its `rate_limit_zones` / `in_flight_limit_zones` config.
pub use toolkit_http_middleware::throttling::{
    ServiceRateLimits, ThrottleKeyPruner, ThrottlingConfigError, ThrottlingMap,
    ThrottlingMapNoAuth, throttling_middleware, throttling_no_auth_middleware,
};

use toolkit::api::{OperationSpec, ThrottlingSpec};
use toolkit_http_middleware::throttling::{
    RouteThrottling, ThrottledRoute, ThrottlingSettings, build_maps as build_shared_maps,
};

use crate::config::ApiGatewayConfig;

/// Instrumentation scope of the throttling counters.
const METRICS_SCOPE: &str = "api-gateway";

/// Build both throttling partitions from the gateway's operations and config,
/// sharing zone runtimes across them (see the shared `build_maps`).
///
/// # Errors
/// Returns an error if any entry references an undefined or invalid zone, an
/// identity-keyed zone from a pre-auth operation, an identity-keyed zone bound
/// to an operation that allows anonymous access, or an identity-keyed zone on
/// a tenant operation while `auth_disabled` is true. A tenant-keyed zone has
/// the same rules and is refused on a platform operation as well. It also fails
/// when one zone is bound by both dry-run and enforced operations.
pub fn build_maps(
    specs: &[OperationSpec],
    cfg: &ApiGatewayConfig,
) -> anyhow::Result<(ThrottlingMap, ThrottlingMapNoAuth, ThrottleKeyPruner)> {
    let routes: Vec<ThrottledRoute> = specs.iter().map(throttled_route).collect();
    Ok(build_shared_maps(&routes, &settings(cfg))?)
}

/// The rate-limit zones of `cfg` as gears charge them from their service layers.
///
/// # Errors
/// Returns an error if a configured zone is invalid.
pub fn service_rate_limits(cfg: &ApiGatewayConfig) -> anyhow::Result<ServiceRateLimits> {
    Ok(ServiceRateLimits::new(&settings(cfg))?)
}

/// Record the zones the operations bind over HTTP, so that no zone is enforced
/// both there and in a service layer. Run it before [`build_maps`].
///
/// # Errors
/// Returns an error if an operation binds a zone a gear already took for its
/// service layer.
pub fn reserve_http_zones(
    specs: &[OperationSpec],
    limits: &ServiceRateLimits,
) -> anyhow::Result<()> {
    let routes: Vec<ThrottledRoute> = specs.iter().map(throttled_route).collect();
    Ok(limits.reserve_http(&routes)?)
}

fn throttled_route(spec: &OperationSpec) -> ThrottledRoute {
    ThrottledRoute {
        method: spec.method.clone(),
        path: spec.path.clone(),
        auth: spec.auth,
        throttling: spec.throttling.as_ref().map(|thr| {
            // Destructured so a new `ThrottlingSpec` field fails to compile
            // here instead of being dropped before the engine sees it.
            let ThrottlingSpec {
                rate_limit_zone,
                in_flight_limit_zone,
                require_security_context,
                dry_run,
            } = thr;
            RouteThrottling {
                rate_limit_zone: rate_limit_zone.clone(),
                in_flight_limit_zone: in_flight_limit_zone.clone(),
                require_security_context: *require_security_context,
                dry_run: *dry_run,
            }
        }),
    }
}

fn settings(cfg: &ApiGatewayConfig) -> ThrottlingSettings {
    ThrottlingSettings {
        rate_limit_zones: cfg.rate_limit_zones.clone(),
        in_flight_limit_zones: cfg.in_flight_limit_zones.clone(),
        trusted_proxy_hops: cfg.trusted_proxy_hops,
        metrics_scope: METRICS_SCOPE.to_owned(),
        metrics_prefix: cfg.metrics.prefix.clone(),
        auth_disabled: cfg.auth_disabled,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use http::Method;
    use toolkit::api::operation_builder::{RouteTimeout, VendorExtensions};
    use toolkit_http_middleware::throttling::{
        KeyConfig, KeyType, RateLimitZone, RateSpec, RetryAfter,
    };

    fn spec(auth: toolkit::api::RouteAuth, throttling: Option<ThrottlingSpec>) -> OperationSpec {
        OperationSpec {
            method: Method::GET,
            path: "/x".to_owned(),
            operation_id: None,
            summary: None,
            description: None,
            tags: vec![],
            params: vec![],
            request_body: None,
            responses: vec![],
            handler_id: "test".to_owned(),
            auth,
            credential_header: None,
            exposed: true,
            throttling,
            allowed_request_content_types: None,
            vendor_extensions: VendorExtensions::default(),
            license_requirement: None,
            request_timeout: RouteTimeout::Inherit,
            max_request_body: None,
        }
    }

    fn identity_zone_cfg() -> ApiGatewayConfig {
        let mut cfg = ApiGatewayConfig::default();
        cfg.rate_limit_zones.insert(
            "id".to_owned(),
            RateLimitZone {
                rate_limit: RateSpec { rps: 10 },
                burst_limit: 10,
                response_status_code: 429,
                response_retry_after: RetryAfter::Auto,
                key: KeyConfig {
                    key_type: KeyType::Identity,
                },
                max_keys: 10,
            },
        );
        cfg
    }

    fn post_auth(zone: &str) -> ThrottlingSpec {
        ThrottlingSpec {
            rate_limit_zone: Some(zone.to_owned()),
            in_flight_limit_zone: None,
            require_security_context: true,
            dry_run: false,
        }
    }

    #[test]
    fn the_spec_projection_carries_auth_and_binding() {
        let route = throttled_route(&spec(
            toolkit::api::RouteAuth::Platform,
            Some(post_auth("id")),
        ));
        assert_eq!(route.auth, toolkit::api::RouteAuth::Platform);
        let thr = route.throttling.expect("binding is projected");
        assert_eq!(thr.rate_limit_zone.as_deref(), Some("id"));
        assert!(thr.require_security_context);
        assert!(!thr.dry_run);
    }

    #[test]
    fn gateway_config_rules_still_apply() {
        let mut cfg = identity_zone_cfg();
        let authed = spec(
            toolkit::api::RouteAuth::Authenticated,
            Some(post_auth("id")),
        );
        assert!(build_maps(std::slice::from_ref(&authed), &cfg).is_ok());

        cfg.auth_disabled = true;
        let err = build_maps(&[authed], &cfg).err().expect("auth_disabled");
        assert!(err.to_string().contains("auth_disabled=true"), "{err}");

        let undefined = spec(
            toolkit::api::RouteAuth::Authenticated,
            Some(post_auth("missing")),
        );
        let err = build_maps(&[undefined], &identity_zone_cfg())
            .err()
            .expect("undefined zone");
        assert!(
            err.to_string().contains("undefined rate_limit zone"),
            "{err}"
        );
    }
}
