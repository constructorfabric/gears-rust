//! Scope enforcement: the shared layer, configured from `route_policies`.
//!
//! The types here keep the gateway's public API (`from_config`, the
//! middleware state and signature). They are transparent wrappers: the rules,
//! matching and refusals are the shared `toolkit-http-middleware` layer's.
//!
//! See `docs/arch/authorization/DESIGN.md` section "Gateway Scope Enforcement" for details.
use toolkit_http_middleware::scope_enforcement as shared;

use crate::config::{RoutePoliciesConfig, RoutePolicyRule};

/// Compiled scope enforcement rules for efficient runtime matching.
#[derive(Clone, Debug)]
pub struct ScopeEnforcementRules(shared::ScopeEnforcementRules);

impl ScopeEnforcementRules {
    /// Build scope enforcement rules from configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if any glob pattern is invalid or if any rule has empty `required_scopes`.
    pub fn from_config(config: &RoutePoliciesConfig) -> Result<Self, anyhow::Error> {
        let rules: Vec<shared::ScopeRule> = config
            .rules
            .iter()
            .map(|rule| {
                // Destructured so a new `RoutePolicyRule` field fails to compile
                // here instead of never reaching enforcement.
                let RoutePolicyRule {
                    path,
                    method,
                    required_scopes,
                } = rule;
                shared::ScopeRule {
                    path: path.clone(),
                    method: method.clone(),
                    required_scopes: required_scopes.clone(),
                }
            })
            .collect();
        Ok(Self(shared::ScopeEnforcementRules::new(
            config.enabled,
            &rules,
        )?))
    }
}

/// Scope enforcement middleware state.
#[derive(Clone)]
pub struct ScopeEnforcementState {
    pub rules: ScopeEnforcementRules,
}

/// Scope enforcement middleware.
///
/// Checks if the request's token scopes satisfy the configured requirements
/// for the matched route pattern. Returns 403 Forbidden if scopes are insufficient.
///
/// This middleware MUST run AFTER the auth middleware (which populates `SecurityContext`).
pub async fn scope_enforcement_middleware(
    axum::extract::State(state): axum::extract::State<ScopeEnforcementState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let shared_state = shared::ScopeEnforcementState {
        rules: state.rules.0,
    };
    shared::scope_enforcement_middleware(axum::extract::State(shared_state), req, next).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use http::{Request, StatusCode};
    use tower::ServiceExt as _;

    fn config(required_scopes: Vec<String>) -> RoutePoliciesConfig {
        RoutePoliciesConfig {
            enabled: true,
            rules: vec![RoutePolicyRule {
                path: "/admin/*".to_owned(),
                method: Some("get".to_owned()),
                required_scopes,
            }],
        }
    }

    #[test]
    fn config_rules_compile() {
        assert!(ScopeEnforcementRules::from_config(&config(vec!["admin".to_owned()])).is_ok());
        assert!(
            ScopeEnforcementRules::from_config(&RoutePoliciesConfig::default()).is_ok(),
            "disabled policies compile to a pass-through"
        );
    }

    #[test]
    fn an_empty_scope_list_is_refused_with_the_config_message() {
        let err = ScopeEnforcementRules::from_config(&config(vec![])).expect_err("must fail");
        assert!(err.to_string().contains("empty required_scopes"), "{err}");
    }

    /// The gateway middleware, mounted as `gear.rs` mounts it, runs the shared
    /// enforcement: a protected route without a context is refused, an
    /// unprotected one passes.
    #[tokio::test]
    async fn the_gateway_middleware_delegates_to_the_shared_layer() {
        let rules = ScopeEnforcementRules::from_config(&config(vec!["admin".to_owned()]))
            .expect("rules compile");
        let app = Router::new()
            .route("/admin/x", get(|| async { "ok" }))
            .route("/public", get(|| async { "ok" }))
            .layer(from_fn_with_state(
                ScopeEnforcementState { rules },
                scope_enforcement_middleware,
            ));
        let status = |uri: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(status("/admin/x").await, StatusCode::UNAUTHORIZED);
        assert_eq!(status("/public").await, StatusCode::OK);
    }
}
