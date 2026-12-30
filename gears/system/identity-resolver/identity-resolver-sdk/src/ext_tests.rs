use std::sync::Arc;

use toolkit_canonical_errors::Problem;
use uuid::Uuid;

use super::*;
use crate::ids::{TenantId, UserId};
use crate::testing::{MockIdentityResolver, TestRecords, TestUser, TestViewer};

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce));
const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11cf));
const MISSING: UserId = UserId(Uuid::from_u128(0x000a_11d0));

const VIEWER: TestViewer = TestViewer::new(Uuid::from_u128(0x51ee), TENANT);

fn ctx() -> SecurityContext {
    VIEWER.context()
}

fn resolver() -> Arc<dyn IdentityResolverApi> {
    let user = |id| UserInfo::new(id, TENANT).with_display_name("a-name");
    let hidden = TestUser::new(user(HIDDEN)).hidden_from([&VIEWER]);
    Arc::new(MockIdentityResolver::new(
        TestRecords::new()
            .with_users([user(USER).into(), hidden])
            .with_viewers([VIEWER]),
    ))
}

/// Everything that a caller, a log and the wire can see of an error.
fn seen<T: std::fmt::Debug>(answer: Result<T, CanonicalError>) -> String {
    let err = answer.expect_err("no user");
    assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
    let problem = serde_json::to_string(&Problem::from(err.clone())).expect("a problem");
    format!("{err} {err:?} {problem}")
}

/// It works on the trait object that a consumer gets from the hub.
#[tokio::test]
async fn one_user_is_found() {
    let resolver = resolver();
    let user = resolver.get_user(ctx(), UserRef::new(TENANT, USER)).await;
    assert_eq!(
        user.expect("a user").display_name.as_deref(),
        Some("a-name")
    );
}

#[tokio::test]
async fn a_missing_and_a_hidden_user_give_the_same_error() {
    let resolver = resolver();
    let user = |id| resolver.get_user(ctx(), UserRef::new(TENANT, id));
    let (missing, hidden) = (seen(user(MISSING).await), seen(user(HIDDEN).await));
    assert_eq!(missing, hidden);
    assert!(!missing.contains(&MISSING.0.to_string()), "{missing}");
}

/// Only an answer without the user is `NotFound`.
#[tokio::test]
async fn every_other_error_stays_as_it_is() {
    let resolver = resolver();
    let abroad = TenantId(Uuid::from_u128(0x7e4b));
    let user = resolver.get_user(ctx(), UserRef::new(abroad, USER)).await;
    assert!(matches!(user, Err(CanonicalError::PermissionDenied { .. })));
}
