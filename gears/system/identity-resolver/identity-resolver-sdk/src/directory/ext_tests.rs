use std::sync::Arc;

use toolkit_canonical_errors::Problem;
use uuid::Uuid;

use super::*;
use crate::ids::UserId;
use crate::testing::{MockIdentityDirectory, TestDirectory, TestGroupInfo, TestUser, TestViewer};

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce));
const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11cf));
const MISSING: UserId = UserId(Uuid::from_u128(0x000a_11d0));
const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0));
const HIDDEN_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e1));
const NO_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e2));

const VIEWER: TestViewer = TestViewer::new(Uuid::from_u128(0x51ee), TENANT);

fn ctx() -> SecurityContext {
    VIEWER.context()
}

fn directory() -> Arc<dyn IdentityDirectoryApi> {
    let user = |id| UserInfo::new(id, TENANT).with_display_name("a-name");
    let group = |id| GroupInfo::new(id, TENANT, "a-group-name");
    let hidden = TestUser::new(user(HIDDEN)).hidden_from([&VIEWER]);
    let hidden_group = TestGroupInfo::new(group(HIDDEN_GROUP)).hidden_from([&VIEWER]);
    Arc::new(MockIdentityDirectory::new(
        TestDirectory::new()
            .with_users([user(USER).into(), hidden])
            .with_groups([group(GROUP).into(), hidden_group]),
    ))
}

/// Everything that a caller, a log and the wire can see of an error.
fn seen<T: std::fmt::Debug>(answer: Result<T, CanonicalError>) -> String {
    let err = answer.expect_err("no record");
    assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
    let problem = serde_json::to_string(&Problem::from(err.clone())).expect("a problem");
    format!("{err} {err:?} {problem}")
}

/// It works on the trait object that a consumer gets from the hub.
#[tokio::test]
async fn one_record_is_found() {
    let directory = directory();
    let user = directory.get_user(ctx(), UserRef::new(TENANT, USER)).await;
    assert_eq!(
        user.expect("a user").display_name.as_deref(),
        Some("a-name")
    );
    let group = directory.get_group(ctx(), TENANT, GROUP).await;
    assert_eq!(group.expect("a group").name, "a-group-name");
}

#[tokio::test]
async fn a_missing_and_a_hidden_record_give_the_same_error() {
    let directory = directory();
    let user = |id| directory.get_user(ctx(), UserRef::new(TENANT, id));
    let (missing, hidden) = (seen(user(MISSING).await), seen(user(HIDDEN).await));
    assert_eq!(missing, hidden);
    assert!(!missing.contains(&MISSING.0.to_string()), "{missing}");

    let group = |id| directory.get_group(ctx(), TENANT, id);
    let (missing, hidden) = (seen(group(NO_GROUP).await), seen(group(HIDDEN_GROUP).await));
    assert_eq!(missing, hidden);
}

/// Only an answer without the record is `NotFound`.
#[tokio::test]
async fn every_other_error_stays_as_it_is() {
    let directory = directory();
    let abroad = TenantId(Uuid::from_u128(0x7e4b));
    let user = directory.get_user(ctx(), UserRef::new(abroad, USER)).await;
    assert!(matches!(user, Err(CanonicalError::PermissionDenied { .. })));
    let group = directory.get_group(ctx(), abroad, GROUP).await;
    assert!(matches!(
        group,
        Err(CanonicalError::PermissionDenied { .. })
    ));
}
