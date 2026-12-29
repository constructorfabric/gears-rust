//! Scope Enforcement Middleware
//!
//! Performs coarse-grained early rejection of requests based on token scopes
//! without calling the PDP. This is an optimization for performance-critical routes.
//! The rules come from the host's configuration (the gateway's `route_policies`).
//!
//! See `docs/arch/authorization/DESIGN.md` section "Gateway Scope Enforcement" for details.

use std::sync::Arc;

use axum::response::IntoResponse;
use glob::{MatchOptions, Pattern};

use crate::auth::PlatformAdmitted;
use crate::common;
use crate::errors::ApiGatewayRouteError;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

/// One scope rule: a glob over the concrete request path, an optional method
/// and the scopes of which a token needs any one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeRule {
    /// Glob over the request path (`*` = one segment, `**` = any depth).
    pub path: String,
    /// HTTP method to match, case-insensitively; `None` matches any method.
    pub method: Option<String>,
    /// The rule passes when the token holds any of these scopes. Must not be empty.
    pub required_scopes: Vec<String>,
}

/// A scope rule set that cannot be compiled.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ScopeRuleError {
    /// A rule names no scope, so it would match every token.
    #[error(
        "Route policy rule for path '{path}' has empty required_scopes. \
         This would match all tokens and is likely a config mistake."
    )]
    EmptyRequiredScopes {
        /// The rule's path pattern.
        path: String,
    },
    /// A rule's path is not a valid glob.
    #[error("Invalid glob pattern '{path}' in route_policies: {source}")]
    InvalidPattern {
        /// The rule's path pattern.
        path: String,
        /// The glob parser's error.
        source: glob::PatternError,
    },
}

/// Compiled scope enforcement rules for efficient runtime matching.
#[derive(Clone, Debug)]
pub struct ScopeEnforcementRules {
    /// Compiled glob patterns with their required scopes.
    rules: Arc<[CompiledRule]>,
    /// Whether scope enforcement is enabled.
    enabled: bool,
}

/// A single compiled rule: glob pattern + optional method + required scopes.
#[derive(Clone, Debug)]
struct CompiledRule {
    pattern: Pattern,
    /// HTTP method to match (uppercase). None means match any method.
    method: Option<String>,
    required_scopes: Vec<String>,
}

impl ScopeEnforcementRules {
    /// Compile `rules`, evaluated in order (first match wins). When `enabled`
    /// is false the rules are ignored and every request passes.
    ///
    /// # Errors
    ///
    /// Returns an error if any glob pattern is invalid or if any rule has empty `required_scopes`.
    pub fn new<'a, I>(enabled: bool, rules: I) -> Result<Self, ScopeRuleError>
    where
        I: IntoIterator<Item = &'a ScopeRule>,
    {
        if !enabled {
            return Ok(Self {
                rules: Arc::from([]),
                enabled: false,
            });
        }

        let mut compiled = Vec::new();

        for rule in rules {
            // Validate: empty required_scopes is likely a config mistake
            if rule.required_scopes.is_empty() {
                return Err(ScopeRuleError::EmptyRequiredScopes {
                    path: rule.path.clone(),
                });
            }

            let pattern =
                Pattern::new(&rule.path).map_err(|source| ScopeRuleError::InvalidPattern {
                    path: rule.path.clone(),
                    source,
                })?;

            compiled.push(CompiledRule {
                pattern,
                method: rule.method.as_ref().map(|m| m.to_uppercase()),
                required_scopes: rule.required_scopes.clone(),
            });
        }
        let rules = compiled;

        tracing::info!(
            rules_count = rules.len(),
            "Route policy enforcement enabled with {} rules",
            rules.len()
        );

        Ok(Self {
            rules: Arc::from(rules),
            enabled: true,
        })
    }

    /// Check if the given path and method match any protected route.
    ///
    /// Returns `true` if the path/method matches at least one scope enforcement rule.
    fn matches_protected_route(&self, path: &str, method: &str) -> bool {
        if !self.enabled {
            return false;
        }

        let match_opts = MatchOptions {
            require_literal_separator: true,
            ..MatchOptions::default()
        };

        self.rules.iter().any(|rule| {
            let path_matches = rule.pattern.matches_with(path, match_opts);
            let method_matches = rule
                .method
                .as_ref()
                .is_none_or(|m| m.eq_ignore_ascii_case(method));
            path_matches && method_matches
        })
    }

    /// Check if the given path, method, and token scopes satisfy the scope requirements.
    ///
    /// Returns `Ok(())` if access is allowed, or `Err(canonical)` if denied.
    #[allow(clippy::result_large_err)]
    fn check(
        &self,
        path: &str,
        method: &str,
        token_scopes: &[String],
    ) -> Result<(), CanonicalError> {
        if !self.enabled {
            return Ok(());
        }

        // Only wildcard scope `["*"]` is unrestricted (first-party apps).
        // Empty scopes = no permissions (fail-closed).
        if token_scopes.iter().any(|s| s == "*") {
            return Ok(());
        }

        // Match options: require `/` to be matched literally so `*` doesn't cross path segments
        let match_opts = MatchOptions {
            require_literal_separator: true,
            ..MatchOptions::default()
        };

        // First match wins: find the first matching rule and check scopes against it only.
        // This allows more specific rules to override broader ones when declared first.
        for rule in self.rules.iter() {
            let path_matches = rule.pattern.matches_with(path, match_opts);
            let method_matches = rule
                .method
                .as_ref()
                .is_none_or(|m| m.eq_ignore_ascii_case(method));

            if path_matches && method_matches {
                // Check if token has ANY of the required scopes
                let has_required_scope = rule
                    .required_scopes
                    .iter()
                    .any(|required| token_scopes.contains(required));

                if has_required_scope {
                    return Ok(());
                }

                tracing::warn!(
                    path = %path,
                    method = %method,
                    pattern = %rule.pattern,
                    rule_method = ?rule.method,
                    required_scopes = ?rule.required_scopes,
                    token_scopes = ?token_scopes,
                    "Route policy enforcement denied: insufficient scopes"
                );

                return Err(ApiGatewayRouteError::permission_denied()
                    .with_reason("INSUFFICIENT_SCOPES")
                    .create());
            }
        }

        // No rule matched — allow (unprotected route)
        Ok(())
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
    // Skip if enforcement is disabled
    if !state.rules.enabled {
        return next.run(req).await;
    }

    // `PlatformAdmitted` proves platform admission; tenant token scopes do not apply, and a
    // platform route never carries a tenant `SecurityContext`: its bearer is dropped unvalidated.
    if req.extensions().get::<PlatformAdmitted>().is_some() {
        return next.run(req).await;
    }

    // Use the concrete URI path for glob pattern matching (not MatchedPath which
    // returns the route template like "/{*path}" for catch-all routes).
    let path = req.uri().path();
    let method = req.method().as_str();

    // Get SecurityContext from request extensions (populated by auth middleware)
    let Some(security_context) = req.extensions().get::<SecurityContext>() else {
        // No SecurityContext means auth middleware didn't run or request is unauthenticated.
        // If the path matches a protected route, reject with 401 Unauthorized.
        // Otherwise, let it pass through for public/unprotected routes.
        if state.rules.matches_protected_route(path, method) {
            tracing::warn!(
                path = %path,
                method = %method,
                "Route policy enforcement denied: no SecurityContext for protected route"
            );
            // `instance` / `trace_id` are filled by the canonical error
            // middleware (`toolkit::api::canonical_error_middleware`) on the
            // way out — this middleware sits inside its layer.
            let mut response = CanonicalError::unauthenticated()
                .with_reason("AUTH_REQUIRED")
                .create()
                .into_response();
            // No credentials reached this protected route (RFC 6750 §3).
            common::append_bearer_challenge(&mut response, common::BearerChallenge::NoCredentials);
            return response;
        }
        return next.run(req).await;
    };

    // Check scopes
    if let Err(canonical) = state
        .rules
        .check(path, method, security_context.token_scopes())
    {
        // `instance` / `trace_id` are filled by the canonical error
        // middleware (`toolkit::api::canonical_error_middleware`) on the
        // way out — this middleware sits inside its layer.
        let mut response = canonical.into_response();
        // A valid token reached here but lacked the required scope (RFC 6750 §3.1).
        common::append_bearer_challenge(&mut response, common::BearerChallenge::InsufficientScope);
        return response;
    }

    next.run(req).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use toolkit_canonical_errors::Problem;
    use toolkit_gts::gts_uri;

    /// Test-side stand-in for the gateway's `route_policies` config block.
    struct RoutePoliciesConfig {
        enabled: bool,
        rules: Vec<ScopeRule>,
    }

    impl ScopeEnforcementRules {
        fn from_config(config: &RoutePoliciesConfig) -> Result<Self, ScopeRuleError> {
            Self::new(config.enabled, &config.rules)
        }
    }

    fn build_config(enabled: bool, routes: Vec<(&str, Vec<&str>)>) -> RoutePoliciesConfig {
        build_config_with_methods(
            enabled,
            routes.into_iter().map(|(p, s)| (p, None, s)).collect(),
        )
    }

    type TestRoute<'a> = (&'a str, Option<&'a str>, Vec<&'a str>);

    fn build_config_with_methods(enabled: bool, routes: Vec<TestRoute<'_>>) -> RoutePoliciesConfig {
        let rules = routes
            .into_iter()
            .map(|(path, method, scopes)| ScopeRule {
                path: path.to_owned(),
                method: method.map(String::from),
                required_scopes: scopes.into_iter().map(String::from).collect(),
            })
            .collect();

        RoutePoliciesConfig { enabled, rules }
    }

    mod middleware {
        use super::*;
        use axum::Router;
        use axum::body::Body;
        use axum::extract::Request;
        use axum::middleware::{Next, from_fn, from_fn_with_state};
        use axum::routing::get;
        use http::{StatusCode, header};
        use toolkit_security::{PlatformIdentity, PlatformSecurityContext};
        use tower::ServiceExt as _;

        /// What reaches the scope layer: nothing, a tenant context with
        /// `scopes`, or an admitted platform caller.
        #[derive(Clone)]
        enum Caller {
            None,
            Tenant(Vec<String>),
            Platform,
        }

        async fn status_and_challenge(caller: Caller) -> (StatusCode, Option<String>) {
            let rules = ScopeEnforcementRules::from_config(&build_config(
                true,
                vec![("/admin/*", vec!["admin"])],
            ))
            .unwrap();
            let app = Router::new()
                .route("/admin/users", get(|| async { "ok" }))
                .layer(from_fn_with_state(
                    ScopeEnforcementState { rules },
                    scope_enforcement_middleware,
                ))
                .layer(from_fn(move |mut req: Request, next: Next| {
                    let caller = caller.clone();
                    async move {
                        match caller {
                            Caller::None => {}
                            Caller::Tenant(scopes) => {
                                let ctx = SecurityContext::builder()
                                    .subject_id(uuid::Uuid::from_u128(1))
                                    .subject_tenant_id(uuid::Uuid::from_u128(2))
                                    .token_scopes(scopes)
                                    .build()
                                    .unwrap();
                                req.extensions_mut().insert(ctx);
                            }
                            Caller::Platform => {
                                req.extensions_mut().insert(PlatformSecurityContext::new(
                                    PlatformIdentity::Shared {
                                        name: "flight-control".to_owned(),
                                    },
                                ));
                                crate::auth::admit_platform_request(&mut req).unwrap();
                            }
                        }
                        next.run(req).await
                    }
                }));
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/admin/users")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let challenge = response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .map(|v| v.to_str().unwrap().to_owned());
            (response.status(), challenge)
        }

        #[tokio::test]
        async fn a_protected_route_without_a_context_is_401_with_a_realm_challenge() {
            assert_eq!(
                status_and_challenge(Caller::None).await,
                (
                    StatusCode::UNAUTHORIZED,
                    Some(r#"Bearer realm="api""#.to_owned())
                )
            );
        }

        #[tokio::test]
        async fn a_missing_scope_is_403_with_an_insufficient_scope_challenge() {
            assert_eq!(
                status_and_challenge(Caller::Tenant(vec!["read".to_owned()])).await,
                (
                    StatusCode::FORBIDDEN,
                    Some(r#"Bearer error="insufficient_scope""#.to_owned())
                )
            );
            assert_eq!(
                status_and_challenge(Caller::Tenant(vec!["admin".to_owned()])).await,
                (StatusCode::OK, None)
            );
        }

        #[tokio::test]
        async fn an_admitted_platform_caller_skips_tenant_scopes() {
            assert_eq!(
                status_and_challenge(Caller::Platform).await,
                (StatusCode::OK, None)
            );
        }
    }

    #[test]
    fn disabled_enforcement_always_passes() {
        let config = build_config(false, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // Even with no scopes, should pass when disabled
        assert!(rules.check("/admin/users", "GET", &[]).is_ok());
    }

    #[test]
    fn first_party_app_always_passes() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // First-party apps have ["*"] scope
        let scopes = vec!["*".to_owned()];
        assert!(rules.check("/admin/users", "GET", &scopes).is_ok());
    }

    #[test]
    fn matching_scope_passes() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let scopes = vec!["admin".to_owned()];
        assert!(rules.check("/admin/users", "GET", &scopes).is_ok());
    }

    #[test]
    fn any_of_required_scopes_passes() {
        let config = build_config(
            true,
            vec![("/events/v1/*", vec!["read:events", "write:events"])],
        );
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // Having just one of the required scopes should pass
        let scopes = vec!["read:events".to_owned()];
        assert!(rules.check("/events/v1/list", "GET", &scopes).is_ok());

        let scopes = vec!["write:events".to_owned()];
        assert!(rules.check("/events/v1/create", "POST", &scopes).is_ok());
    }

    #[test]
    fn missing_scope_returns_forbidden() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // No matching scope
        let scopes = vec!["read:events".to_owned()];
        let result = rules.check("/admin/users", "GET", &scopes);
        assert!(result.is_err());

        let canonical = result.unwrap_err();
        let problem: Problem = canonical.into();
        assert_eq!(problem.status, Some(403));
        assert_eq!(
            problem.problem_type,
            gts_uri!("cf.core.errors.err.v1~cf.core.err.permission_denied.v1~")
        );
        assert_eq!(problem.context["reason"], "INSUFFICIENT_SCOPES");
    }

    #[test]
    fn empty_scopes_returns_forbidden() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // Empty scopes = no permissions (fail-closed)
        let result = rules.check("/admin/users", "GET", &[]);
        assert!(result.is_err());

        let canonical = result.unwrap_err();
        let problem: Problem = canonical.into();
        assert_eq!(problem.status, Some(403));
        assert_eq!(
            problem.problem_type,
            gts_uri!("cf.core.errors.err.v1~cf.core.err.permission_denied.v1~")
        );
    }

    #[test]
    fn unmatched_route_passes() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // Route doesn't match any pattern, should pass even with unrelated scope
        let scopes = vec!["unrelated:scope".to_owned()];
        assert!(rules.check("/public/health", "GET", &scopes).is_ok());
    }

    #[test]
    fn glob_single_star_matches_single_segment_only() {
        let config = build_config(true, vec![("/api/*/items", vec!["api:read"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let scopes = vec!["api:read".to_owned()];

        // Single * matches exactly one path segment (doesn't cross `/`)
        assert!(rules.check("/api/v1/items", "GET", &scopes).is_ok());
        assert!(rules.check("/api/v2/items", "GET", &scopes).is_ok());

        // Multiple segments do NOT match single * pattern (no scope check triggered)
        let unrelated_scopes = vec!["unrelated:scope".to_owned()];
        assert!(
            rules
                .check("/api/v1/nested/items", "GET", &unrelated_scopes)
                .is_ok()
        ); // doesn't match pattern
    }

    #[test]
    fn glob_double_star_matches_multiple_segments() {
        let config = build_config(true, vec![("/api/**", vec!["api:access"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let scopes = vec!["api:access".to_owned()];

        // ** matches any number of path segments
        assert!(rules.check("/api/v1", "GET", &scopes).is_ok());
        assert!(rules.check("/api/v1/items", "GET", &scopes).is_ok());
        assert!(
            rules
                .check("/api/v1/items/123/details", "GET", &scopes)
                .is_ok()
        );
    }

    #[test]
    fn invalid_glob_pattern_returns_error() {
        let config = build_config(true, vec![("/admin/[invalid", vec!["admin"])]);
        let result = ScopeEnforcementRules::from_config(&config);
        assert!(result.is_err());
    }

    #[test]
    fn empty_required_scopes_returns_error() {
        let config = build_config(true, vec![("/admin/*", vec![])]);
        let result = ScopeEnforcementRules::from_config(&config);
        let err = result.expect_err("should fail with empty required_scopes");
        assert!(
            err.to_string().contains("empty required_scopes"),
            "error should mention empty required_scopes: {err}"
        );
    }

    #[test]
    fn multiple_non_overlapping_rules() {
        // Non-overlapping patterns: each path matches exactly one rule
        let config = build_config(
            true,
            vec![
                ("/admin/*", vec!["admin"]),
                ("/events/**", vec!["events:read"]),
            ],
        );
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // Admin route needs admin scope
        let admin_scopes = vec!["admin".to_owned()];
        assert!(rules.check("/admin/users", "GET", &admin_scopes).is_ok());

        // Events route needs events:read scope
        let events_scopes = vec!["events:read".to_owned()];
        assert!(
            rules
                .check("/events/v1/list", "GET", &events_scopes)
                .is_ok()
        );

        // Wrong scope for admin route
        assert!(rules.check("/admin/users", "GET", &events_scopes).is_err());

        // Wrong scope for events route
        assert!(
            rules
                .check("/events/v1/list", "GET", &admin_scopes)
                .is_err()
        );
    }

    #[test]
    fn overlapping_rules_first_match_wins() {
        // Path /api/admin/users matches BOTH rules with DIFFERENT scope requirements.
        // First-match-wins: only the first matching rule is evaluated.
        let config = build_config(
            true,
            vec![
                ("/api/**", vec!["basic"]), // Matches /api/admin/users, requires "basic"
                ("/api/admin/**", vec!["admin"]), // Also matches, requires "admin" (never evaluated)
            ],
        );
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // /api/admin/users matches both rules, but first rule wins
        let basic_scopes = vec!["basic".to_owned()];
        let admin_scopes = vec!["admin".to_owned()];

        // "basic" scope passes because first rule (/api/**) is evaluated
        assert!(
            rules
                .check("/api/admin/users", "GET", &basic_scopes)
                .is_ok()
        );

        // "admin" scope also passes (it satisfies the first rule too? No - let's check)
        // Actually "admin" does NOT satisfy ["basic"], so it should fail
        assert!(
            rules
                .check("/api/admin/users", "GET", &admin_scopes)
                .is_err()
        );

        // This demonstrates first-match-wins: even though second rule requires "admin",
        // the first rule requiring "basic" takes precedence for /api/admin/users
    }

    #[test]
    fn matches_protected_route_returns_true_for_matching_path() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        assert!(rules.matches_protected_route("/admin/users", "GET"));
        assert!(rules.matches_protected_route("/admin/settings", "POST"));
    }

    #[test]
    fn matches_protected_route_returns_false_for_non_matching_path() {
        let config = build_config(true, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        assert!(!rules.matches_protected_route("/public/health", "GET"));
        assert!(!rules.matches_protected_route("/api/v1/users", "GET"));
    }

    #[test]
    fn matches_protected_route_returns_false_when_disabled() {
        let config = build_config(false, vec![("/admin/*", vec!["admin"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // Even matching paths return false when enforcement is disabled
        assert!(!rules.matches_protected_route("/admin/users", "GET"));
    }

    #[test]
    fn first_match_wins_more_specific_rule_first() {
        // More specific rule declared first should take precedence
        let config = build_config(
            true,
            vec![
                ("/api/admin/**", vec!["admin"]), // More specific, declared first
                ("/api/**", vec!["basic"]),       // Broader, declared second
            ],
        );
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        // /api/admin/users matches first rule, requires "admin"
        let admin_scopes = vec!["admin".to_owned()];
        let basic_scopes = vec!["basic".to_owned()];

        // Admin scope passes (matches first rule)
        assert!(
            rules
                .check("/api/admin/users", "GET", &admin_scopes)
                .is_ok()
        );

        // Basic scope fails for /api/admin/users (first rule requires admin)
        assert!(
            rules
                .check("/api/admin/users", "GET", &basic_scopes)
                .is_err()
        );

        // Basic scope passes for /api/other (matches second rule)
        assert!(rules.check("/api/other", "GET", &basic_scopes).is_ok());
    }

    #[test]
    fn first_match_wins_broader_rule_first() {
        // If broader rule is declared first, it takes precedence
        let config = build_config(
            true,
            vec![
                ("/api/**", vec!["basic"]),       // Broader, declared first
                ("/api/admin/**", vec!["admin"]), // More specific, declared second (never reached)
            ],
        );
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let basic_scopes = vec!["basic".to_owned()];

        // /api/admin/users matches first rule (/api/**), so "basic" is sufficient
        assert!(
            rules
                .check("/api/admin/users", "GET", &basic_scopes)
                .is_ok()
        );
    }

    #[test]
    fn method_matching_specific_method() {
        // Rule with specific method only matches that method
        let config = build_config_with_methods(
            true,
            vec![
                ("/users/*", Some("POST"), vec!["users:write"]),
                ("/users/*", Some("GET"), vec!["users:read"]),
            ],
        );
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let read_scopes = vec!["users:read".to_owned()];
        let write_scopes = vec!["users:write".to_owned()];

        // GET with read scope passes
        assert!(rules.check("/users/123", "GET", &read_scopes).is_ok());

        // POST with write scope passes
        assert!(rules.check("/users/123", "POST", &write_scopes).is_ok());

        // GET with write scope fails (first matching rule requires users:write for POST)
        // Actually GET matches second rule which requires users:read
        assert!(rules.check("/users/123", "GET", &write_scopes).is_err());

        // POST with read scope fails (POST rule requires users:write)
        assert!(rules.check("/users/123", "POST", &read_scopes).is_err());
    }

    #[test]
    fn method_matching_any_method() {
        // Rule without method matches any method
        let config = build_config_with_methods(true, vec![("/api/**", None, vec!["api:access"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let scopes = vec!["api:access".to_owned()];

        // All methods should match
        assert!(rules.check("/api/users", "GET", &scopes).is_ok());
        assert!(rules.check("/api/users", "POST", &scopes).is_ok());
        assert!(rules.check("/api/users", "PUT", &scopes).is_ok());
        assert!(rules.check("/api/users", "DELETE", &scopes).is_ok());
    }

    #[test]
    fn method_matching_case_insensitive() {
        // Method matching should be case-insensitive
        let config =
            build_config_with_methods(true, vec![("/api/**", Some("get"), vec!["api:read"])]);
        let rules = ScopeEnforcementRules::from_config(&config).unwrap();

        let scopes = vec!["api:read".to_owned()];

        // Should match regardless of case
        assert!(rules.check("/api/users", "GET", &scopes).is_ok());
        assert!(rules.check("/api/users", "get", &scopes).is_ok());
        assert!(rules.check("/api/users", "Get", &scopes).is_ok());
    }
}
