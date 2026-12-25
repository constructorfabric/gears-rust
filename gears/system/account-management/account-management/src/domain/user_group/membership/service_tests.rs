#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use account_management_sdk::IdpUserOperationFailure;
use serde_json::json;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::{UserGroupMembershipService, pep};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user_group::grants::GrantMode::Required;
use crate::domain::user_group::membership::model::AdditionOutcome;
use crate::domain::user_group::membership::test_support::{Step, Surroundings, snapshot};
use crate::domain::user_group::replay::{StoredAnswer, Written, member_path};
use crate::domain::user_group::test_support::{
    FakeUserGroupRepo, Policy, RepoCall, TENANT_TYPE, all_of, group_is, owner_in, seed_tenant,
};
use crate::test_support::event_lines::{contains_all, event_lines, only_event_line};

const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0xB);
const USER: Uuid = Uuid::from_u128(0xC);
const CALLER: Uuid = Uuid::from_u128(0xCAFE);

const LINK: [Uuid; 3] = [TENANT, GROUP, USER];

/// The service with an active tenant and a caller who may do everything.
#[domain_model]
struct Fixture {
    service: UserGroupMembershipService,
    policy: Arc<Policy>,
    tenants: Arc<FakeTenantRepo>,
    groups: Arc<FakeUserGroupRepo>,
    around: Arc<Surroundings>,
}

fn fixture() -> Fixture {
    fixture_with(&["add", "remove"], true)
}

fn fixture_with(actions: &[&'static str], enabled: bool) -> Fixture {
    let policy = Policy::granting(actions, &[TENANT]);
    let tenants = Arc::new(FakeTenantRepo::new());
    seed_tenant(&tenants, TENANT, TenantStatus::Active);
    let groups = Arc::new(FakeUserGroupRepo::default());
    let around = Arc::new(Surroundings::default());
    let registry = MockTypesRegistry::new();
    registry.seed(TENANT_TYPE, json!({ "type": "object" }));
    let users = UserPointRead::new(
        Arc::clone(&tenants) as _,
        Arc::clone(&around) as _,
        Arc::new(registry),
    );
    let service = UserGroupMembershipService::new(
        Arc::clone(&tenants) as _,
        Arc::clone(&groups) as _,
        Arc::clone(&around) as _,
        users,
        Arc::clone(&around) as _,
        policy.enforcer(),
        enabled,
    );
    Fixture {
        service,
        policy,
        tenants,
        groups,
        around,
    }
}

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(CALLER)
        .subject_tenant_id(TENANT)
        .build()
        .expect("ctx")
}

type Changed = Result<Written<()>, DomainError>;

impl Fixture {
    async fn add(&self) -> Changed {
        self.add_with("k").await
    }

    async fn add_with(&self, key: &str) -> Changed {
        self.service.add(&ctx(), TENANT, GROUP, USER, key).await
    }

    async fn remove(&self, key: Option<&str>) -> Changed {
        self.service.remove(&ctx(), TENANT, GROUP, USER, key).await
    }

    async fn call(&self, action: &str, tenant_id: Uuid) -> Changed {
        let ctx = ctx();
        match action {
            "add" => self.service.add(&ctx, tenant_id, GROUP, USER, "k").await,
            "remove" => {
                self.service
                    .remove(&ctx, tenant_id, GROUP, USER, None)
                    .await
            }
            other => panic!("no operation needs {other}"),
        }
    }

    /// Let the next commits find their snapshot out of date.
    fn outdate(&self, commits: usize) {
        let mut results = self.around.commits.lock().unwrap();
        results.extend((0..commits).map(|_| Ok(AdditionOutcome::OutOfDate)));
    }
}

/// The steps of one attempt that is committed or found out of date. `number`
/// counts the snapshots of the addition.
fn attempt(number: i64) -> Vec<Step> {
    vec![
        Step::Snapshot(LINK, Required),
        Step::ReadUser([TENANT, USER]),
        Step::AskAuthority([TENANT, GROUP, USER, CALLER]),
        Step::Commit(LINK, Required, snapshot(number)),
    ]
}

fn stored_answer() -> StoredAnswer {
    StoredAnswer {
        status: 204,
        etag: Some("the first answer".to_owned()),
        location: None,
        body: None,
    }
}

// ---- Addition -------------------------------------------------------------

#[tokio::test]
async fn a_link_is_committed_after_a_yes_from_both() {
    let f = fixture();

    let written = f.add().await.expect("added");

    assert_eq!(written, Written::Fresh(()));
    assert_eq!(f.around.take_steps(), attempt(1));
    let given = f.around.given.lock().unwrap();
    assert_eq!(given.len(), 2, "the snapshot and the commit");
    for (_, record) in given.iter() {
        let request = record.replay.as_ref().expect("the key is looked up");
        assert_eq!(
            (request.method, &*request.target_path, &*request.key),
            ("PUT", &*member_path(TENANT, GROUP, USER), "k")
        );
        let event = &record.event;
        assert_eq!((event.operation, event.outcome), ("member_added", "ok"));
        assert_eq!((event.group_id, event.user_id), (Some(GROUP), Some(USER)));
        assert_eq!(event.actor.as_ref().expect("a caller").subject_id, CALLER);
    }
}

#[tokio::test]
async fn a_refused_snapshot_asks_nobody() {
    let f = fixture();
    *f.around.snapshot.lock().unwrap() = Box::new(|| {
        Err(DomainError::UserGroupNotFound {
            detail: "gone".to_owned(),
            resource: GROUP.to_string(),
        })
    });

    let err = f.add().await.expect_err("no group");

    assert!(
        matches!(err, DomainError::UserGroupNotFound { .. }),
        "{err:?}"
    );
    assert_eq!(f.around.take_steps(), attempt(1)[..1]);
}

#[tokio::test]
async fn without_a_yes_from_the_identity_provider_the_authority_is_not_asked() {
    type Expected = fn(&DomainError) -> bool;
    let detail = || "secret host".to_owned();
    let failures: [(IdpUserOperationFailure, Expected); 4] = [
        (
            IdpUserOperationFailure::NotFound { detail: detail() },
            |err| matches!(err, DomainError::UserNotFound { .. }),
        ),
        (
            IdpUserOperationFailure::InvalidRecord { detail: detail() },
            |err| matches!(err, DomainError::Internal { .. }),
        ),
        (
            IdpUserOperationFailure::Unavailable { detail: detail() },
            |err| matches!(err, DomainError::IdpUnavailable { .. }),
        ),
        (
            IdpUserOperationFailure::UnsupportedOperation { detail: detail() },
            |err| matches!(err, DomainError::UnsupportedOperation { .. }),
        ),
    ];
    for (failure, expected) in failures {
        let f = fixture();
        *f.around.user.lock().unwrap() = Err(failure);

        let err = f.add().await.expect_err("no yes");

        assert!(expected(&err), "{err:?}");
        assert!(!format!("{err:?}").contains("secret host"), "{err:?}");
        assert_eq!(f.around.take_steps(), attempt(1)[..2]);
    }
}

/// The provider answers in one way for an absent user, a user of another tenant
/// and a service account, and nothing of its text reaches the caller.
#[tokio::test]
async fn an_absent_user_is_not_found_with_a_fixed_text() {
    for detail in ["no such user", "belongs to tenant 7", "a service account"] {
        let f = fixture();
        *f.around.user.lock().unwrap() = Err(IdpUserOperationFailure::NotFound {
            detail: detail.to_owned(),
        });

        let err = f.add().await.expect_err("no user");

        let DomainError::UserNotFound { detail, resource } = err else {
            panic!("expected UserNotFound, got {err:?}");
        };
        assert_eq!(detail, format!("user {USER} not found in tenant {TENANT}"));
        assert_eq!(resource, USER.to_string());
    }
}

#[tokio::test]
async fn without_a_yes_from_the_authority_nothing_is_committed() {
    type Expected = fn(&DomainError) -> bool;
    type Answer = fn() -> Result<(), DomainError>;
    let answers: [(Answer, Expected); 2] = [
        (
            || {
                Err(DomainError::UserGroupGrantRefused {
                    reason: "ROLE_NOT_ASSIGNABLE".to_owned(),
                    detail: "secret role".to_owned(),
                })
            },
            |err| matches!(err, DomainError::UserGroupGrantRefused { .. }),
        ),
        (
            || Err(DomainError::service_unavailable("no answer")),
            |err| matches!(err, DomainError::ServiceUnavailable { .. }),
        ),
    ];
    for (answer, expected) in answers {
        let f = fixture();
        *f.around.authority.lock().unwrap() = Box::new(answer);

        let err = f.add().await.expect_err("no yes");

        assert!(expected(&err), "{err:?}");
        assert_eq!(f.around.take_steps(), attempt(1)[..3]);
    }
}

#[tokio::test]
async fn an_outdated_addition_asks_both_again_and_commits_the_new_snapshot() {
    let f = fixture();
    f.outdate(1);

    f.add().await.expect("the second attempt succeeds");

    assert_eq!(f.around.take_steps(), [attempt(1), attempt(2)].concat());
}

#[tokio::test]
async fn an_addition_that_is_outdated_twice_is_a_conflict() {
    let f = fixture();
    f.outdate(2);

    let err = f.add().await.expect_err("no third attempt");

    let DomainError::UserGroupConflict { reason, .. } = err else {
        panic!("expected UserGroupConflict, got {err:?}");
    };
    assert_eq!(reason, "GROUP_CHANGED");
    assert_eq!(f.around.take_steps(), [attempt(1), attempt(2)].concat());
}

/// A yes for the first snapshot says nothing about the second one.
#[tokio::test]
async fn a_second_attempt_needs_a_new_yes() {
    let f = fixture();
    f.outdate(1);
    let asked = std::sync::atomic::AtomicUsize::new(0);
    *f.around.authority.lock().unwrap() =
        Box::new(
            move || match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Ok(()),
                _ => Err(DomainError::service_unavailable("no answer")),
            },
        );

    f.add().await.expect_err("no second yes");

    let steps = [attempt(1), attempt(2)].concat();
    assert_eq!(f.around.take_steps(), steps[..7], "no second commit");
}

#[tokio::test]
async fn a_refused_commit_is_not_tried_again() {
    let f = fixture();
    let refusal = DomainError::UserGroupMembershipQuotaExceeded { max: 3 };
    f.around.commits.lock().unwrap().push_back(Err(refusal));

    let err = f.add().await.expect_err("too many groups");

    assert!(
        matches!(
            err,
            DomainError::UserGroupMembershipQuotaExceeded { max: 3 }
        ),
        "{err:?}"
    );
    assert_eq!(f.around.take_steps(), attempt(1));
}

#[tokio::test]
async fn a_repeated_addition_gets_the_first_answer_and_asks_nobody() {
    let f = fixture();
    *f.around.snapshot.lock().unwrap() = Box::new(|| Ok(Some(stored_answer())));

    let written = f.add().await.expect("answered");

    assert_eq!(written, Written::Replayed(stored_answer()));
    assert_eq!(f.around.take_steps(), attempt(1)[..1]);
}

#[tokio::test]
async fn an_addition_that_was_carried_out_in_the_meantime_gets_that_answer() {
    let f = fixture();
    let replayed = Ok(AdditionOutcome::Replayed(stored_answer()));
    f.around.commits.lock().unwrap().push_back(replayed);

    let written = f.add().await.expect("answered");

    assert_eq!(written, Written::Replayed(stored_answer()));
    assert_eq!(f.around.take_steps(), attempt(1));
}

// ---- Removal --------------------------------------------------------------

#[tokio::test]
async fn a_removal_asks_nobody() {
    for key in [None, Some("k")] {
        let f = fixture();

        let written = f.remove(key).await.expect("removed");

        assert_eq!(written, Written::Fresh(()));
        assert_eq!(f.around.take_steps(), [Step::Remove(LINK)]);
        let given = f.around.given.lock().unwrap();
        let [(_, record)] = given.as_slice() else {
            panic!("expected one call, got {given:?}");
        };
        let request = record.replay.as_ref();
        assert_eq!(request.map(|request| &*request.key), key);
        if let Some(request) = request {
            assert_eq!(
                (request.method, &*request.target_path),
                ("DELETE", &*member_path(TENANT, GROUP, USER))
            );
        }
        let event = &record.event;
        assert_eq!((event.operation, event.outcome), ("member_removed", "ok"));
        assert_eq!((event.group_id, event.user_id), (Some(GROUP), Some(USER)));
    }
}

// ---- What comes before ----------------------------------------------------

/// Without a usable key nothing is asked, not even the policy.
#[tokio::test]
async fn an_unusable_key_is_refused_first() {
    let too_long = "k".repeat(256);
    for key in ["", "two words", "\u{e4}", &too_long] {
        // The policy would refuse both operations.
        let f = fixture_with(&[], true);
        for changed in [f.add_with(key).await, f.remove(Some(key)).await] {
            let err = changed.expect_err("no usable key");
            assert!(
                matches!(err, DomainError::Validation { .. }),
                "{key}: {err:?}"
            );
        }
        assert!(f.policy.asked.lock().unwrap().is_empty());
        assert!(f.around.take_steps().is_empty());
    }
}

#[tokio::test]
async fn each_operation_needs_its_own_permission_before_any_read() {
    for granted in [pep::actions::ADD, pep::actions::REMOVE] {
        for action in [pep::actions::ADD, pep::actions::REMOVE] {
            let f = fixture_with(&[granted], true);
            if action == granted {
                f.call(action, TENANT).await.expect(action);
                continue;
            }
            // The tenant does not exist, so a read of it before the policy
            // decision would answer `NotFound`.
            let err = f
                .call(action, Uuid::from_u128(0xDEAD))
                .await
                .expect_err("not granted");
            assert!(
                matches!(err, DomainError::CrossTenantDenied { .. }),
                "{granted} must not open {action}: {err:?}"
            );
            assert!(f.around.take_steps().is_empty());
        }
    }
}

#[tokio::test]
async fn the_policy_is_asked_about_the_tenant_and_the_group() {
    for action in [pep::actions::ADD, pep::actions::REMOVE] {
        let f = fixture();

        f.call(action, TENANT).await.expect(action);

        let asked = f.policy.asked.lock().unwrap();
        let [asked] = asked.as_slice() else {
            panic!("expected one question, got {asked:?}");
        };
        assert_eq!(asked.action.name, action);
        assert_eq!(
            asked.resource.resource_type,
            "gts.cf.core.am.user_group_membership.v1~"
        );
        assert_eq!(asked.resource.id, Some(GROUP));
        let properties = &asked.resource.properties;
        assert_eq!(properties["owner_tenant_id"], TENANT.to_string());
        assert_eq!(properties["id"], GROUP.to_string());
    }
}

/// A grant can cover one group. The tenant is still found, and the store gets
/// the restriction.
#[tokio::test]
async fn a_grant_for_one_group_reaches_the_store() {
    for action in [pep::actions::ADD, pep::actions::REMOVE] {
        let f = fixture();
        *f.policy.constraints.lock().unwrap() =
            vec![all_of(vec![owner_in(&[TENANT]), group_is(GROUP)])];

        f.call(action, TENANT).await.expect(action);

        let given = f.around.given.lock().unwrap();
        assert!(!given.is_empty(), "{action}");
        for (scope, _) in given.iter() {
            let [constraint] = scope.constraints() else {
                panic!("{action}: {scope:?}");
            };
            let names_the_group = constraint
                .filters()
                .iter()
                .any(|filter| filter.uuid_values() == [GROUP]);
            assert!(names_the_group, "{action}: {scope:?}");
        }
    }
}

#[tokio::test]
async fn the_tenant_must_be_visible_and_active() {
    let (hidden, suspended) = (Uuid::from_u128(0x10), Uuid::from_u128(0x11));
    for action in [pep::actions::ADD, pep::actions::REMOVE] {
        let f = fixture();
        seed_tenant(&f.tenants, hidden, TenantStatus::Active);
        seed_tenant(&f.tenants, suspended, TenantStatus::Suspended);
        *f.policy.constraints.lock().unwrap() = vec![all_of(vec![owner_in(&[TENANT, suspended])])];

        let of_hidden = f.call(action, hidden).await.expect_err("hidden");
        let of_suspended = f.call(action, suspended).await.expect_err("suspended");

        assert!(
            matches!(of_hidden, DomainError::NotFound { .. }),
            "{action}: {of_hidden:?}"
        );
        assert!(
            matches!(of_suspended, DomainError::Validation { .. }),
            "{action}: {of_suspended:?}"
        );
        assert!(f.around.take_steps().is_empty());
    }
}

// ---- User groups are off --------------------------------------------------

#[tokio::test]
async fn nobody_is_added_while_user_groups_are_off() {
    let f = fixture_with(&["add"], false);

    let err = f.add().await.expect_err("off");

    assert!(matches!(err, DomainError::UserGroupsDisabled), "{err:?}");
    assert!(f.around.take_steps().is_empty());
    let calls = f.groups.take_calls();
    assert!(
        matches!(calls.as_slice(), [RepoCall::FindAnswer(request)] if request.key == "k"),
        "only the key is looked up: {calls:?}"
    );
}

#[tokio::test]
async fn a_repeated_addition_keeps_its_answer_while_user_groups_are_off() {
    let f = fixture_with(&["add"], false);
    *f.groups.answer.lock().unwrap() = Some(stored_answer());

    let written = f.add().await.expect("answered");

    assert_eq!(written, Written::Replayed(stored_answer()));
}

#[tokio::test]
async fn a_removal_works_while_user_groups_are_off() {
    let f = fixture_with(&["remove"], false);

    f.remove(None).await.expect("removed");

    assert_eq!(f.around.take_steps(), [Step::Remove(LINK)]);
}

// ---- Audit ----------------------------------------------------------------

#[tracing_test::traced_test]
#[tokio::test]
async fn a_refused_addition_leaves_one_line_with_the_user_and_the_reason() {
    let f = fixture();
    // The outbox writes the line of a change.
    f.add().await.expect("added");
    *f.around.user.lock().unwrap() = Err(IdpUserOperationFailure::NotFound {
        detail: "secret host".to_owned(),
    });

    f.add().await.expect_err("no user");

    logs_assert(|lines| {
        contains_all(
            only_event_line(lines)?,
            [
                "event=\"member_added\"".to_owned(),
                "outcome=\"denied\"".to_owned(),
                "reason=\"USER_NOT_FOUND\"".to_owned(),
                format!("subject_id={CALLER}"),
                format!(" tenant_id={TENANT}"),
                format!("group_id={GROUP}"),
                format!("user_id={USER}"),
            ],
        )
    });
    assert!(!logs_contain("secret host"));
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_refused_removal_and_an_unusable_key_leave_a_line_too() {
    let f = fixture_with(&["add"], true);

    f.remove(None).await.expect_err("not granted");
    f.add_with("").await.expect_err("no key");

    logs_assert(|lines| match event_lines(lines).as_slice() {
        [removal, addition] => {
            contains_all(
                removal,
                ["event=\"member_removed\"", "reason=\"CROSS_TENANT_DENIED\""],
            )?;
            contains_all(
                addition,
                ["event=\"member_added\"", "reason=\"VALIDATION\""],
            )
        }
        other => Err(format!("expected two lines, got {other:?}")),
    });
}
