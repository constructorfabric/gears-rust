#![allow(
    clippy::expect_used,
    reason = "integration tests: a failed expectation is the test failing"
)]
//! The bootstrap helper as a host uses it (authn-resolver DESIGN §3.8): a bridge
//! gear takes the `AuthNResolverApi` from its own Hub view (where the
//! `#[consumes]` proxy lives) and publishes a `DynBearerAuthenticator` into the
//! process Hub, unless an authenticator is already there. The published
//! adapter maps outcomes per authn-resolver DESIGN §3.3 and never turns a failure into a success.

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthenticationOutcome, AuthenticationResult, CachePolicy, RejectionReason,
    WireSecurityContext, publish_bearer_authenticator, publish_bearer_authenticator_from,
};
use secrecy::ExposeSecret;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{AuthNError, BearerAuthenticator, DynBearerAuthenticator, SecurityContext};
use uuid::Uuid;

const FOREIGN: &str = "foreign authenticator";

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.authn.publish.v1~"))]
struct Publish;

/// An authenticator a host injected explicitly. It answers a fixed error so a
/// test can tell it apart without building a security context.
struct Foreign;

impl BearerAuthenticator for Foreign {
    async fn authenticate(&self, _token: &str) -> Result<SecurityContext, AuthNError> {
        Err(AuthNError::Other(FOREIGN.to_owned()))
    }
}

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(Uuid::from_u128(7), Uuid::from_u128(8), vec!["*".to_owned()])
}

/// A process Hub and the bridge gear's view of it, with `mock` as the view
/// owner's remote proxy, as `#[consumes]` wires it: invisible to other views.
fn bridge_view(mock: &Arc<MockAuthNResolver>) -> (Arc<ClientHub>, Arc<ClientHub>) {
    let process = Arc::new(ClientHub::new());
    let view = process.for_gear("authn-bridge");
    view.register_remote_proxy::<dyn AuthNResolverApi>(
        Arc::clone(mock) as Arc<dyn AuthNResolverApi>
    );
    assert!(
        process
            .for_gear("another-gear")
            .try_get::<dyn AuthNResolverApi>()
            .is_none(),
        "the proxy belongs to the bridge gear"
    );
    assert!(
        process.try_get::<dyn AuthNResolverApi>().is_none(),
        "the process hub does not see the bridge's proxy before publication"
    );
    (process, view)
}

#[tokio::test]
async fn the_view_proxy_is_published_into_the_process_hub_once() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    let (process, view) = bridge_view(&mock);

    assert!(publish_bearer_authenticator_from(&view, &process).expect("published"));
    let published = process
        .get::<DynBearerAuthenticator>()
        .expect("in the process hub");
    assert!(
        !publish_bearer_authenticator_from(&view, &process).expect("second call"),
        "register-if-absent: the second call keeps the first"
    );
    assert!(Arc::ptr_eq(
        &published,
        &process
            .get::<DynBearerAuthenticator>()
            .expect("still there")
    ));

    let ctx = published
        .authenticate("presented")
        .await
        .expect("authenticated");
    assert_eq!(ctx.subject_id(), Uuid::from_u128(7));
    assert!(
        ctx.bearer_token()
            .is_some_and(|bearer| bearer.expose_secret() == "presented"),
        "the presented bearer is restored"
    );
    assert_eq!(mock.authenticate_call_count(), 1);
}

/// The bridge's own call: publishing from its view registers the
/// authenticator for the whole process (a plain registration is shared by every
/// view), where the `OoP` host reads it after `start`.
#[tokio::test]
async fn publishing_from_the_bridge_view_reaches_every_view() {
    let mock = Arc::new(MockAuthNResolver::new());
    mock.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    let (process, view) = bridge_view(&mock);

    assert!(publish_bearer_authenticator(&view).expect("published"));

    for hub in [Arc::clone(&process), process.for_gear("another-gear")] {
        let ctx = hub
            .get::<DynBearerAuthenticator>()
            .expect("visible process-wide")
            .authenticate("presented")
            .await
            .expect("authenticated");
        assert_eq!(ctx.subject_id(), Uuid::from_u128(7));
    }
    assert_eq!(mock.authenticate_call_count(), 2);
}

#[tokio::test]
async fn an_injected_authenticator_keeps_precedence() {
    let mock = Arc::new(MockAuthNResolver::new());
    let (process, view) = bridge_view(&mock);
    process.register::<DynBearerAuthenticator>(Arc::new(DynBearerAuthenticator::new(Foreign)));

    assert!(!publish_bearer_authenticator_from(&view, &process).expect("no error"));
    assert!(!publish_bearer_authenticator(&process).expect("no error"));

    let answer = process
        .get::<DynBearerAuthenticator>()
        .expect("the injected one")
        .authenticate("presented")
        .await;
    assert!(
        matches!(&answer, Err(AuthNError::Other(text)) if text == FOREIGN),
        "the injected authenticator answers"
    );
    assert_eq!(
        mock.authenticate_call_count(),
        0,
        "the resolver is not asked"
    );
}

#[test]
fn without_a_resolver_in_the_source_nothing_is_published() {
    let process = Arc::new(ClientHub::new());
    let view = process.for_gear("authn-bridge");

    assert!(publish_bearer_authenticator_from(&view, &process).is_err());
    assert!(process.try_get::<DynBearerAuthenticator>().is_none());
}

/// The authn-resolver DESIGN §3.3 mapping through the published adapter: a rejection is an
/// invalid token, unavailability and deadlines are `Unavailable` (retryable),
/// everything else is `Other` with fixed text; none is a success.
#[tokio::test]
async fn the_published_adapter_maps_outcomes() {
    const SENTINEL: &str = "publish-mapping-sentinel";
    let unusable = Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(
            WireSecurityContext::new(Uuid::nil(), Uuid::from_u128(8), Vec::new()),
            CachePolicy::NoStore,
        ),
    ));
    let cases: [Case; 6] = [
        (
            "rejected",
            Ok(MockAuthNResolver::rejected(RejectionReason::Expired)),
            |error| matches!(error, AuthNError::InvalidToken),
        ),
        (
            "unavailable",
            Err(CanonicalError::service_unavailable()
                .with_detail(SENTINEL)
                .create()),
            |error| matches!(error, AuthNError::Unavailable),
        ),
        (
            "unauthenticated",
            Err(CanonicalError::unauthenticated()
                .with_reason(SENTINEL)
                .create()),
            other,
        ),
        (
            "internal",
            Err(CanonicalError::internal(SENTINEL).create()),
            other,
        ),
        (
            "deadline exceeded",
            Err(Publish::deadline_exceeded(SENTINEL).create()),
            |error| matches!(error, AuthNError::Unavailable),
        ),
        ("an unusable success", unusable, other),
    ];
    for (case, answer, expected) in cases {
        let mock = Arc::new(MockAuthNResolver::new());
        mock.authenticate_returns(answer);
        let (process, view) = bridge_view(&mock);
        publish_bearer_authenticator_from(&view, &process).expect("published");

        let result = process
            .get::<DynBearerAuthenticator>()
            .expect("published")
            .authenticate("presented")
            .await;

        let Err(error) = result else {
            panic!("{case}: a failure is never a success");
        };
        assert!(expected(&error), "{case}: mapped per DESIGN section 3.3");
        assert!(
            !format!("{error:?}").contains(SENTINEL),
            "{case}: no backend text"
        );
    }
}

/// A case name, the resolver's answer and the expected mapping.
type Case = (
    &'static str,
    Result<AuthenticationOutcome, CanonicalError>,
    fn(&AuthNError) -> bool,
);

fn other(error: &AuthNError) -> bool {
    matches!(error, AuthNError::Other(_))
}
