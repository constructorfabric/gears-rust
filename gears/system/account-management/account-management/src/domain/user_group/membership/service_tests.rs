#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use account_management_sdk::{
    IdpUserOperationFailure, MembershipSelector, USER_GROUP_RESOURCE_TYPE, USER_RESOURCE_TYPE,
    UserGroupMember, UserGroupMembership,
};
use serde_json::json;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::{UserGroupMembershipService, pep};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user_group::grants::GrantMode::Required;
use crate::domain::user_group::membership::model::{LinkFilter, MembershipLink};
use crate::domain::user_group::membership::test_support::{SNAPSHOT, Step, Surroundings};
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
    fixture_with(&["add", "remove", "list"], true)
}

fn fixture_with(actions: &[&'static str], enabled: bool) -> Fixture {
    fixture_paged(actions, enabled, 200)
}

fn fixture_paged(actions: &[&'static str], enabled: bool, listing_max_top: u32) -> Fixture {
    let policy = Policy::granting(actions, &[TENANT]);
    let tenants = Arc::new(FakeTenantRepo::new());
    seed_tenant(&tenants, TENANT, TenantStatus::Active);
    let groups = Arc::new(FakeUserGroupRepo::default());
    groups.seed_as(TENANT, GROUP, "Admins");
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
        listing_max_top,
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
type Links = Result<Page<UserGroupMembership>, DomainError>;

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
            "list" => {
                let lookup = self.lookup_in(tenant_id, MembershipSelector::Group(GROUP));
                lookup.await.map(|_| Written::Fresh(()))
            }
            other => panic!("no operation needs {other}"),
        }
    }

    async fn lookup_in(&self, tenant_id: Uuid, selector: MembershipSelector) -> Links {
        self.lookup_page(tenant_id, selector, None).await
    }

    async fn lookup_page(
        &self,
        tenant_id: Uuid,
        selector: MembershipSelector,
        limit: Option<u64>,
    ) -> Links {
        let mut query = ODataQuery::new();
        query.limit = limit;
        self.service
            .list_memberships(&ctx(), tenant_id, selector, query)
            .await
    }

    /// The selection and the page size of the one lookup that reached the store.
    fn listed(&self) -> (LinkFilter, Option<u64>) {
        let steps = self.around.take_steps();
        let [Step::List(TENANT, filter, query)] = steps.as_slice() else {
            panic!("expected one lookup, got {steps:?}");
        };
        (filter.clone(), query.limit)
    }
}

/// The steps of an addition up to its commit.
fn addition() -> [Step; 4] {
    [
        Step::Snapshot(LINK, Required),
        Step::ReadUser([TENANT, USER]),
        Step::AskAuthority([TENANT, GROUP, USER, CALLER]),
        Step::Commit(LINK, Required, SNAPSHOT),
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
    assert_eq!(f.around.take_steps(), addition());
    let records = f.around.records.lock().unwrap();
    assert_eq!(records.len(), 2, "the snapshot and the commit");
    for record in records.iter() {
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
    assert_eq!(f.around.take_steps(), addition()[..1]);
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
        assert_eq!(f.around.take_steps(), addition()[..2]);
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
        assert_eq!(f.around.take_steps(), addition()[..3]);
    }
}

/// Not even when the snapshot was out of date: whoever was told in the meantime
/// that the user is removed must be able to rely on it.
#[tokio::test]
async fn a_refused_commit_is_not_tried_again() {
    type Refusal = fn() -> DomainError;
    let refusals: [Refusal; 2] = [
        || DomainError::UserGroupMembershipQuotaExceeded { max: 3 },
        || DomainError::UserGroupConflict {
            reason: "GROUP_CHANGED",
            detail: "out of date".to_owned(),
        },
    ];
    for refusal in refusals {
        let f = fixture();
        f.around.commits.lock().unwrap().push_back(Err(refusal()));

        let err = f.add().await.expect_err("refused");

        assert_eq!(err.to_string(), refusal().to_string());
        assert_eq!(f.around.take_steps(), addition());
    }
}

#[tokio::test]
async fn a_repeated_addition_gets_the_first_answer_and_asks_nobody() {
    let f = fixture();
    *f.around.snapshot.lock().unwrap() = Box::new(|| Ok(Some(stored_answer())));

    let written = f.add().await.expect("answered");

    assert_eq!(written, Written::Replayed(stored_answer()));
    assert_eq!(f.around.take_steps(), addition()[..1]);
}

#[tokio::test]
async fn an_addition_that_was_carried_out_in_the_meantime_gets_that_answer() {
    let f = fixture();
    let replayed = Ok(Written::Replayed(stored_answer()));
    f.around.commits.lock().unwrap().push_back(replayed);

    let written = f.add().await.expect("answered");

    assert_eq!(written, Written::Replayed(stored_answer()));
    assert_eq!(f.around.take_steps(), addition());
}

// ---- Removal --------------------------------------------------------------

#[tokio::test]
async fn a_removal_asks_nobody() {
    for key in [None, Some("k")] {
        let f = fixture();

        let written = f.remove(key).await.expect("removed");

        assert_eq!(written, Written::Fresh(()));
        assert_eq!(f.around.take_steps(), [Step::Remove(LINK)]);
        let records = f.around.records.lock().unwrap();
        let [record] = records.as_slice() else {
            panic!("expected one call, got {records:?}");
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

// ---- Lookups --------------------------------------------------------------

fn users(count: u128) -> Vec<Uuid> {
    (1..=count).map(Uuid::from_u128).collect()
}

/// The two lookups of a group ask the store for the same links.
#[tokio::test]
async fn a_lookup_reaches_the_store_with_one_selection() {
    let f = fixture();
    let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let ctx = ctx();

    f.service
        .list_members(&ctx, TENANT, GROUP, ODataQuery::new())
        .await
        .expect("members");
    assert_eq!(f.listed(), (LinkFilter::Group(GROUP), Some(50)));
    f.lookup_in(TENANT, MembershipSelector::Group(GROUP))
        .await
        .expect("links of a group");
    assert_eq!(f.listed(), (LinkFilter::Group(GROUP), Some(50)));
    f.lookup_in(TENANT, MembershipSelector::Users(vec![two, one, two]))
        .await
        .expect("links of users");
    let both = LinkFilter::Users([one, two].into());
    assert_eq!(f.listed(), (both, Some(50)));
}

#[tokio::test]
async fn a_lookup_takes_1_to_100_users() {
    let f = fixture();
    // The bound is on what the caller sends.
    let mut repeated = users(100);
    repeated.push(Uuid::from_u128(1));

    for bad in [Vec::new(), users(101), repeated] {
        let count = bad.len();
        let refused = f.lookup_in(TENANT, MembershipSelector::Users(bad)).await;
        let err = refused.expect_err("out of range");
        assert!(
            matches!(err, DomainError::Validation { .. }),
            "{count}: {err:?}"
        );
        assert!(f.around.take_steps().is_empty());
    }
    for good in [users(1), users(100)] {
        let selection = LinkFilter::Users(good.iter().copied().collect());
        f.lookup_in(TENANT, MembershipSelector::Users(good))
            .await
            .expect("in range");
        assert_eq!(f.listed().0, selection);
    }
}

#[tokio::test]
async fn a_page_has_1_to_100_links_and_a_deployment_can_lower_it() {
    let one = || MembershipSelector::Users(users(1));
    for (listing_max_top, asked, applied) in [
        (200, None, 50),
        (200, Some(1), 1),
        (200, Some(100), 100),
        (20, None, 20),
        (20, Some(100), 20),
    ] {
        let f = fixture_paged(&["list"], true, listing_max_top);
        f.lookup_page(TENANT, one(), asked).await.expect("in range");
        assert_eq!(f.listed().1, Some(applied), "{listing_max_top} {asked:?}");
    }
    let f = fixture();
    for bad in [0, 101, u64::MAX] {
        let refused = f.lookup_page(TENANT, one(), Some(bad)).await;
        let err = refused.expect_err("out of range");
        assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
        assert!(f.around.take_steps().is_empty());
    }
}

/// A group that the caller cannot see is not found, and the store of the links
/// is not even asked.
#[tokio::test]
async fn the_group_of_a_lookup_must_be_visible() {
    let f = fixture();
    let (other, absent) = (Uuid::from_u128(0xE), Uuid::from_u128(0xF));
    f.groups.seed_as(TENANT, other, "Other");
    *f.policy.constraints.lock().unwrap() =
        vec![all_of(vec![owner_in(&[TENANT]), group_is(GROUP)])];
    let ctx = ctx();

    for hidden in [other, absent] {
        let members = f
            .service
            .list_members(&ctx, TENANT, hidden, ODataQuery::new())
            .await
            .err();
        let links = f
            .lookup_in(TENANT, MembershipSelector::Group(hidden))
            .await
            .err();
        for err in [members, links] {
            let Some(DomainError::UserGroupNotFound { detail, .. }) = err else {
                panic!("expected UserGroupNotFound, got {err:?}");
            };
            assert_eq!(detail, format!("user group {hidden} not found"));
        }
    }
    assert!(f.around.take_steps().is_empty());
}

/// A provider that takes a request and never answers must not take the links
/// with it.
#[tokio::test(start_paused = true)]
async fn a_hanging_identity_provider_leaves_the_links_without_names() {
    let f = fixture();
    // The policy of the platform names users by their tenant.
    *f.policy.constraints.lock().unwrap() = vec![
        all_of(vec![owner_in(&[TENANT])]),
        all_of(vec![group_is(TENANT)]),
    ];
    f.around.hangs.store(true, Ordering::SeqCst);
    let link = |user_id| MembershipLink {
        user_id,
        group_id: GROUP,
    };
    *f.around.links.lock().unwrap() = users(100).into_iter().map(link).collect();
    let limit = std::time::Duration::from_secs(3);
    let ctx = ctx();

    let members = f
        .service
        .list_members(&ctx, TENANT, GROUP, ODataQuery::new());
    let members = tokio::time::timeout(limit, members).await;
    let links = f.lookup_in(TENANT, MembershipSelector::Group(GROUP));
    let links = tokio::time::timeout(limit, links).await;

    let members = members.expect("in time").expect("members").items;
    let nameless = |user_id| UserGroupMember::new(user_id, None, None);
    assert_eq!(
        members,
        users(100).into_iter().map(nameless).collect::<Vec<_>>()
    );
    let links = links.expect("in time").expect("links").items;
    let nameless = |user_id| UserGroupMembership::new(user_id, GROUP, None, None);
    assert_eq!(
        links,
        users(100).into_iter().map(nameless).collect::<Vec<_>>()
    );
}

/// Nothing that a page waits for has a budget of its own, or the caller would
/// wait for one after the other.
#[tokio::test(start_paused = true)]
async fn all_names_of_a_page_share_two_seconds() {
    let budget = std::time::Duration::from_secs(2);
    let ctx = ctx();
    for (case, silent) in [
        (
            "the policy",
            vec![USER_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE],
        ),
        ("the policy about groups", vec![USER_GROUP_RESOURCE_TYPE]),
        ("the identity provider", vec![]),
    ] {
        let f = fixture_with(&["list", "read"], true);
        *f.policy.constraints.lock().unwrap() = vec![
            all_of(vec![owner_in(&[TENANT])]),
            all_of(vec![group_is(TENANT)]),
        ];
        *f.policy.hangs_about.lock().unwrap() = silent;
        f.around.hangs.store(true, Ordering::SeqCst);
        *f.around.links.lock().unwrap() = vec![MembershipLink {
            user_id: USER,
            group_id: GROUP,
        }];
        let limit = std::time::Duration::from_mins(1);

        let start = tokio::time::Instant::now();
        let links = f.lookup_in(TENANT, MembershipSelector::Group(GROUP));
        let links = tokio::time::timeout(limit, links).await;
        assert_eq!(start.elapsed(), budget, "links, silent: {case}");
        assert_eq!(links.expect("in time").expect("links").items.len(), 1);

        let start = tokio::time::Instant::now();
        let members = f
            .service
            .list_members(&ctx, TENANT, GROUP, ODataQuery::new());
        let members = tokio::time::timeout(limit, members).await;
        assert_eq!(start.elapsed(), budget, "members, silent: {case}");
        assert_eq!(members.expect("in time").expect("members").items.len(), 1);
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
    for granted in pep::actions::ALL {
        for action in pep::actions::ALL {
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
    for action in pep::actions::ALL {
        let f = fixture();

        f.call(action, TENANT).await.expect(action);

        let asked = f.policy.asked.lock().unwrap();
        let [asked] = asked.as_slice() else {
            panic!("expected one question, got {asked:?}");
        };
        assert_eq!(asked.action.name, *action);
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
    for action in pep::actions::ALL {
        let f = fixture();
        *f.policy.constraints.lock().unwrap() =
            vec![all_of(vec![owner_in(&[TENANT]), group_is(GROUP)])];

        f.call(action, TENANT).await.expect(action);

        let scopes = f.around.scopes.lock().unwrap();
        assert!(!scopes.is_empty(), "{action}");
        for scope in scopes.iter() {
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
    for action in pep::actions::ALL {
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
async fn removals_and_lookups_work_while_user_groups_are_off() {
    let f = fixture_with(&["remove", "list"], false);

    f.remove(None).await.expect("removed");
    assert_eq!(f.around.take_steps(), [Step::Remove(LINK)]);

    f.call("list", TENANT).await.expect("listed");
    assert_eq!(f.listed().0, LinkFilter::Group(GROUP));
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
