#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Local versus REST (Task 4 step 4): one resolver over one backend, called in process and
//! over the wire, gives the same security context — subject, optional `subject_type`,
//! tenant, exact scopes, `expires_at` and the restored bearer (the presented token, or
//! the backend's `access_token`) — for both operations, and for the static plugin with and
//! without a configured S2S bearer.
//!
//! Contexts are compared through a view without the bearer; bearers are compared as
//! booleans, so a failure prints no credential.

mod remote_fixture;

use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    AuthenticationResult, CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest,
    ClientCredentialsResult, WireSecurityContext,
};
use remote_fixture::{Backend, Directory, Resolver};
use secrecy::{ExposeSecret, SecretString};
use time::UtcDateTime;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const PRESENTED: &str = "equivalence-presented-token";
const EXCHANGED: &str = "equivalence-exchanged-token";

/// A security context without its bearer.
#[derive(Debug, PartialEq)]
struct View {
    subject_id: Uuid,
    subject_type: Option<String>,
    subject_tenant_id: Uuid,
    token_scopes: Vec<String>,
    expires_at: Option<UtcDateTime>,
}

fn view(ctx: &SecurityContext) -> View {
    View {
        subject_id: ctx.subject_id(),
        subject_type: ctx.subject_type().map(str::to_owned),
        subject_tenant_id: ctx.subject_tenant_id(),
        token_scopes: ctx.token_scopes().to_vec(),
        expires_at: ctx.expires_at(),
    }
}

/// The view `identity` must produce.
fn expected(identity: &WireSecurityContext) -> View {
    View {
        subject_id: identity.subject_id,
        subject_type: identity.subject_type.clone(),
        subject_tenant_id: identity.subject_tenant_id,
        token_scopes: identity.token_scopes.clone(),
        expires_at: identity.expires_at,
    }
}

fn bearer_is(ctx: &SecurityContext, expected: Option<&str>) -> bool {
    ctx.bearer_token().map(ExposeSecret::expose_secret) == expected
}

/// The identities under test: no scopes and nothing optional; every scope, a type and an
/// expiry; narrow scopes with sub-second expiry.
fn identities() -> Vec<(&'static str, WireSecurityContext)> {
    let expiry = UtcDateTime::now() + Duration::from_secs(3600);
    vec![
        (
            "plain, []",
            WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), Vec::new()),
        ),
        (
            "typed, [*], expiry",
            WireSecurityContext::new(Uuid::from_u128(3), Uuid::from_u128(4), vec!["*".into()])
                .with_subject_type("user")
                .with_expires_at(expiry),
        ),
        (
            "typed, narrow, expiry",
            WireSecurityContext::new(
                Uuid::from_u128(5),
                Uuid::from_u128(6),
                vec!["orders:read".into(), "orders:write".into()],
            )
            .with_subject_type("service")
            .with_expires_at(expiry + Duration::from_nanos(123_456_789)),
        ),
    ]
}

async fn served(backend: Backend) -> (Resolver, Arc<dyn AuthNResolverApi>) {
    let directory = Arc::new(Directory::default());
    let resolver = remote_fixture::dedicated(backend, &directory).await;
    let remote = remote_fixture::fixed(&resolver.base_url);
    (resolver, remote)
}

async fn authenticated(api: &Arc<dyn AuthNResolverApi>, token: &str) -> AuthenticationResult {
    match api
        .authenticate(remote_fixture::marker(), AuthenticationRequest::new(token))
        .await
    {
        Ok(AuthenticationOutcome::Authenticated(result)) => result,
        _ => panic!("authenticated"),
    }
}

async fn issued(
    api: &Arc<dyn AuthNResolverApi>,
    request: ClientCredentialsRequest,
) -> ClientCredentialsResult {
    match api
        .exchange_client_credentials(remote_fixture::marker(), request)
        .await
    {
        Ok(ClientCredentialsOutcome::Issued(result)) => result,
        _ => panic!("issued"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticate_gives_the_same_context_locally_and_over_rest() {
    let mock = Arc::new(MockAuthNResolver::new());
    let (resolver, remote) = served(Backend::Double(
        Arc::clone(&mock) as Arc<dyn AuthNResolverPluginBackend>
    ))
    .await;
    let local = resolver.local();
    let presented = SecretString::from(PRESENTED.to_owned());

    for (case, identity) in identities() {
        for (cache, access_token) in [
            (CachePolicy::NoStore, None),
            (
                CachePolicy::MaxAge(Duration::from_secs(60)),
                Some(EXCHANGED),
            ),
        ] {
            let mut result = AuthenticationResult::new(identity.clone(), cache);
            if let Some(token) = access_token {
                result = result.with_access_token(token);
            }
            mock.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(result)));

            let here = authenticated(&local, PRESENTED).await;
            let there = authenticated(&remote, PRESENTED).await;
            let (here_ctx, there_ctx) = (
                here.security_context(&presented).unwrap(),
                there.security_context(&presented).unwrap(),
            );

            let label = format!("{case}, exchanged: {}", access_token.is_some());
            assert_eq!(view(&here_ctx), expected(&identity), "{label}: local");
            assert_eq!(view(&there_ctx), expected(&identity), "{label}: REST");
            assert_eq!(here.cache, there.cache, "{label}: cache policy");
            let restored = Some(access_token.unwrap_or(PRESENTED));
            assert!(
                bearer_is(&here_ctx, restored) && bearer_is(&there_ctx, restored),
                "{label}: the restored bearer"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_gives_the_same_context_locally_and_over_rest() {
    let mock = Arc::new(MockAuthNResolver::new());
    let (resolver, remote) = served(Backend::Double(
        Arc::clone(&mock) as Arc<dyn AuthNResolverPluginBackend>
    ))
    .await;
    let local = resolver.local();

    for (case, identity) in identities() {
        mock.exchange_returns(Ok(ClientCredentialsOutcome::Issued(
            ClientCredentialsResult::new(
                identity.clone(),
                CachePolicy::MaxAge(Duration::from_secs(60)),
            )
            .with_access_token(EXCHANGED),
        )));
        let request = || ClientCredentialsRequest::new("svc", "svc-secret");

        let here = issued(&local, request()).await;
        let there = issued(&remote, request()).await;
        let (here_ctx, there_ctx) = (
            here.security_context().unwrap(),
            there.security_context().unwrap(),
        );

        assert_eq!(view(&here_ctx), expected(&identity), "{case}: local");
        assert_eq!(view(&there_ctx), expected(&identity), "{case}: REST");
        assert_eq!(here.cache, there.cache, "{case}: cache policy");
        assert!(
            bearer_is(&here_ctx, Some(EXCHANGED)) && bearer_is(&there_ctx, Some(EXCHANGED)),
            "{case}: the issued bearer"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_static_plugin_gives_the_same_contexts_locally_and_over_rest() {
    let without_bearer = {
        let mut config = remote_fixture::static_config();
        config["s2s_credentials"][0]
            .as_object_mut()
            .unwrap()
            .remove("bearer_token");
        config
    };
    let user = View {
        subject_id: Uuid::from_u128(11),
        subject_type: None,
        subject_tenant_id: Uuid::from_u128(12),
        token_scopes: vec!["read".to_owned()],
        expires_at: None,
    };
    let service = || View {
        subject_id: Uuid::from_u128(21),
        subject_type: None,
        subject_tenant_id: Uuid::from_u128(22),
        // The fixture configures none: the static identity's default.
        token_scopes: vec!["*".to_owned()],
        expires_at: None,
    };
    for (case, config, s2s_bearer) in [
        (
            "configured S2S bearer",
            remote_fixture::static_config(),
            Some(remote_fixture::STATIC_S2S_TOKEN),
        ),
        ("no configured S2S bearer", without_bearer, None),
    ] {
        let (resolver, remote) = served(Backend::StaticWith(config)).await;
        let local = resolver.local();
        let presented = SecretString::from(remote_fixture::STATIC_USER_TOKEN.to_owned());

        let here = authenticated(&local, remote_fixture::STATIC_USER_TOKEN).await;
        let there = authenticated(&remote, remote_fixture::STATIC_USER_TOKEN).await;
        let (here_ctx, there_ctx) = (
            here.security_context(&presented).unwrap(),
            there.security_context(&presented).unwrap(),
        );
        assert_eq!(view(&here_ctx), user, "{case}: authenticate, local");
        assert_eq!(view(&there_ctx), user, "{case}: authenticate, REST");
        let user_bearer = Some(remote_fixture::STATIC_USER_TOKEN);
        assert!(
            bearer_is(&here_ctx, user_bearer) && bearer_is(&there_ctx, user_bearer),
            "{case}: authenticate, the presented bearer"
        );

        let request = || {
            ClientCredentialsRequest::new(
                remote_fixture::STATIC_CLIENT_ID,
                remote_fixture::STATIC_CLIENT_SECRET,
            )
        };
        let here = issued(&local, request()).await;
        let there = issued(&remote, request()).await;
        let (here_ctx, there_ctx) = (
            here.security_context().unwrap(),
            there.security_context().unwrap(),
        );
        assert_eq!(view(&here_ctx), service(), "{case}: exchange, local");
        assert_eq!(view(&there_ctx), service(), "{case}: exchange, REST");
        assert!(
            bearer_is(&here_ctx, s2s_bearer) && bearer_is(&there_ctx, s2s_bearer),
            "{case}: exchange, the configured bearer or none"
        );
    }
}
