//! Members of user groups: a fixture with an identity provider and a grant
//! authority, and the scenarios that run on `SQLite` and on Postgres.
//!
//! A scenario about something that happens during an addition uses
//! [`TestIdp::meanwhile`] or [`TestGrantAuthority::meanwhile`]: it runs to its
//! end while the addition waits for the answer. So no scenario depends on the
//! speed of the machine.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use account_management::domain::error::DomainError;
use account_management::domain::user::pending_deprovision::PendingDeprovisionRepo;
use account_management::domain::user::point_read::UserPointRead;
use account_management::domain::user_group::grants::GrantMode::{self, Disabled, Required};
use account_management::domain::user_group::grants::GrantModeRepo;
use account_management::domain::user_group::membership::model::AdmissionLimits;
use account_management::domain::user_group::membership::service::UserGroupMembershipService;
use account_management::domain::user_group::model::{NewUserGroup, UserGroupPatch, UserGroupState};
use account_management::domain::user_group::replay::Written;
use account_management::infra::storage::entity::{
    user_group_grant_mode, user_group_memberships, user_groups,
};
use account_management::infra::storage::repo_impl::{
    GrantModeRepoImpl, PendingDeprovisionRepoImpl, UserGroupMembershipRepoImpl, UserGroupRepoImpl,
};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use account_management_sdk::{
    IdpGetUserRequest, IdpPluginClient, IdpUser, IdpUserOperationFailure,
};
use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tokio::sync::Barrier;
use toolkit::ClientHub;
use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::grant_authority::{
    AssignError, Behavior, Decision, Meanwhile, ROLE_NOT_ASSIGNABLE, TestGrantAuthority,
};
use super::groups::{Granted, UnkeyedGroups, committed_events, one_group};
use super::{
    Harness, allow_all, ctx_for_with_subject, mock_enforcer, seed_active_child, seed_root, sorted,
    types_registry_for_users,
};

/// Adds and removes the members, and may assign no role.
pub const ADMIN: Uuid = Uuid::from_u128(0xCAFE);
/// May assign [`OWNER`].
pub const OWNER_ADMIN: Uuid = Uuid::from_u128(0xBEEF);
pub const OWNER: &str = "owner";

/// How often a race is repeated.
const ROUNDS: usize = 20;

// ── The identity provider ────────────────────────────────────────────

/// Knows users by tenant and has no listing.
#[derive(Default)]
pub struct TestIdp {
    users: Mutex<HashSet<(Uuid, Uuid)>>,
    down: AtomicBool,
    reads: AtomicUsize,
    meanwhile: Mutex<VecDeque<Meanwhile>>,
}

impl TestIdp {
    /// Create a user of the tenant.
    pub fn user(&self, tenant_id: Uuid) -> Uuid {
        let user_id = Uuid::new_v4();
        self.users.lock().unwrap().insert((tenant_id, user_id));
        user_id
    }

    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// Let this happen during the next read that has none yet, before AM gets
    /// the answer.
    pub fn meanwhile(&self, happens: impl Future<Output = ()> + Send + 'static) {
        self.meanwhile.lock().unwrap().push_back(Box::pin(happens));
    }
}

#[async_trait]
impl IdpPluginClient for TestIdp {
    async fn get_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let meanwhile = self.meanwhile.lock().unwrap().pop_front();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(IdpUserOperationFailure::Unavailable {
                detail: "down".to_owned(),
            });
        }
        let key = (req.tenant_context.tenant_id, req.user_id);
        if self.users.lock().unwrap().contains(&key) {
            Ok(IdpUser::new(req.user_id, "user"))
        } else {
            Err(IdpUserOperationFailure::NotFound {
                detail: "no such user".to_owned(),
            })
        }
    }
}

// ── The fixture ──────────────────────────────────────────────────────

/// A deployment.
#[derive(Clone, Copy)]
pub struct Settings {
    pub mode: GrantMode,
    pub limits: AdmissionLimits,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Required,
            limits: AdmissionLimits::new(200),
        }
    }
}

/// A process of AM with an active root tenant and an active child, whose
/// callers may do everything in both.
#[derive(Clone)]
pub struct Members {
    pub harness: Arc<Harness>,
    pub service: Arc<UserGroupMembershipService>,
    pub idp: Arc<TestIdp>,
    pub authority: Arc<TestGrantAuthority>,
    pub grants: Arc<PublishedGrantGuard>,
    pub settings: Settings,
    pub tenant: Uuid,
    pub child: Uuid,
}

pub type Changed = Result<Written<()>, DomainError>;

impl Members {
    pub async fn new(harness: Harness) -> Self {
        Self::with(harness, Settings::default()).await
    }

    pub async fn with(harness: Harness, settings: Settings) -> Self {
        let (tenant, child) = (Uuid::new_v4(), Uuid::new_v4());
        seed_root(&harness, tenant).await;
        seed_active_child(&harness, child, tenant, "child", 1).await;

        let authority = TestGrantAuthority::for_every_group();
        authority.allow(OWNER_ADMIN, OWNER);
        let hub = ClientHub::new();
        authority.bind(&hub, "guard");
        let grants = PublishedGrantGuard::new(
            settings.mode,
            std::time::Duration::from_secs(30),
            vec![authority.instance("guard")],
        );
        let modes = GrantModeRepoImpl::new(Arc::clone(&harness.provider));
        grants.start(&hub, &modes).await.expect("start");

        let harness = Arc::new(harness);
        let idp = Arc::new(TestIdp::default());
        let grants = Arc::new(grants);
        let service = service(&harness, &idp, &grants, settings, mock_enforcer());
        Self {
            harness,
            service,
            idp,
            authority,
            grants,
            settings,
            tenant,
            child,
        }
    }

    /// The same process as a caller with another policy sees it.
    #[must_use]
    pub fn seen_through(&self, enforcer: PolicyEnforcer) -> Self {
        Self {
            service: service(
                &self.harness,
                &self.idp,
                &self.grants,
                self.settings,
                enforcer,
            ),
            ..self.clone()
        }
    }

    pub fn modes(&self) -> GrantModeRepoImpl {
        GrantModeRepoImpl::new(Arc::clone(&self.harness.provider))
    }

    pub fn deletions(&self) -> PendingDeprovisionRepoImpl {
        PendingDeprovisionRepoImpl::new(Arc::clone(&self.harness.provider))
    }

    /// Create a group in `tenant_id`.
    pub async fn group_in(&self, tenant_id: Uuid) -> Uuid {
        let group = NewUserGroup {
            tenant_id,
            id: Uuid::new_v4(),
            name: format!("group {}", Uuid::new_v4()),
        };
        UnkeyedGroups::new(&self.harness.provider, &self.harness.outbox)
            .create(&AccessScope::for_tenant(tenant_id), &group)
            .await
            .expect("create")
            .id
    }

    pub async fn group(&self) -> Uuid {
        self.group_in(self.tenant).await
    }

    /// Create a user of the root tenant.
    pub fn user(&self) -> Uuid {
        self.idp.user(self.tenant)
    }

    pub async fn add_as(&self, admin: Uuid, group: Uuid, user: Uuid, key: &str) -> Changed {
        let ctx = ctx_for_with_subject(self.tenant, admin);
        self.service.add(&ctx, self.tenant, group, user, key).await
    }

    pub async fn add_with(&self, group: Uuid, user: Uuid, key: &str) -> Changed {
        self.add_as(ADMIN, group, user, key).await
    }

    /// Add with a key that no other request has.
    pub async fn add(&self, group: Uuid, user: Uuid) -> Changed {
        self.add_with(group, user, &Uuid::new_v4().to_string())
            .await
    }

    pub async fn remove_with(&self, group: Uuid, user: Uuid, key: Option<&str>) -> Changed {
        let ctx = ctx_for_with_subject(self.tenant, ADMIN);
        self.service
            .remove(&ctx, self.tenant, group, user, key)
            .await
    }

    pub async fn remove(&self, group: Uuid, user: Uuid) -> Changed {
        self.remove_with(group, user, None).await
    }

    /// The members of the group, whatever its tenant is.
    pub async fn of(&self, group: Uuid) -> Vec<Uuid> {
        let conn = self.harness.provider.conn().expect("conn");
        let links = user_group_memberships::Entity::find()
            .filter(user_group_memberships::Column::GroupId.eq(group))
            .secure()
            .scope_with(&allow_all())
            .all(&conn)
            .await
            .expect("read memberships");
        sorted(links.into_iter().map(|link| link.user_id).collect())
    }

    pub async fn stored_group(&self, group: Uuid) -> user_groups::Model {
        let conn = self.harness.provider.conn().expect("conn");
        user_groups::Entity::find()
            .filter(user_groups::Column::Id.eq(group))
            .secure()
            .scope_with(&allow_all())
            .one(&conn)
            .await
            .expect("read the group")
            .expect("the group is stored")
    }

    /// What the deletion of a group does first.
    pub async fn start_group_deletion(&self, group: Uuid) {
        let conn = self.harness.provider.conn().expect("conn");
        user_groups::Entity::update_many()
            .col_expr(
                user_groups::Column::State,
                Expr::value(UserGroupState::Deleting.as_smallint()),
            )
            .col_expr(
                user_groups::Column::MembershipRevision,
                Expr::col(user_groups::Column::MembershipRevision).add(1),
            )
            .filter(user_groups::Column::Id.eq(group))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("mark the group");
    }

    pub async fn start_user_deletion(&self, user: Uuid) {
        let deletions = self.deletions();
        deletions.record(self.tenant, user).await.expect("record");
    }

    /// The committed changes of members: operation, group and user.
    pub async fn events(&self) -> Vec<(String, Uuid, Uuid)> {
        let harness = &self.harness;
        committed_events(&harness.provider, &harness.outbox, self.tenant)
            .await
            .into_iter()
            .filter_map(|event| {
                let ids = event.group_id.zip(event.user_id);
                ids.map(|(group, user)| (event.operation, group, user))
            })
            .collect()
    }

    /// How often the identity provider and the authority were asked.
    pub fn asked(&self) -> (usize, usize) {
        (self.idp.reads(), self.authority.questions())
    }
}

fn service(
    harness: &Harness,
    idp: &Arc<TestIdp>,
    grants: &Arc<PublishedGrantGuard>,
    settings: Settings,
    enforcer: PolicyEnforcer,
) -> Arc<UserGroupMembershipService> {
    let (provider, outbox) = (&harness.provider, &harness.outbox);
    let users = UserPointRead::new(
        Arc::clone(&harness.repo) as _,
        Arc::clone(idp) as _,
        types_registry_for_users(),
    );
    let memberships =
        UserGroupMembershipRepoImpl::new(Arc::clone(provider), Arc::clone(outbox), settings.limits);
    Arc::new(UserGroupMembershipService::new(
        Arc::clone(&harness.repo) as _,
        Arc::new(UserGroupRepoImpl::new(
            Arc::clone(provider),
            Arc::clone(outbox),
        )),
        Arc::new(memberships),
        users,
        Arc::clone(grants) as _,
        enforcer,
        true,
    ))
}

#[track_caller]
pub fn assert_fresh(changed: Changed) {
    match changed {
        Ok(Written::Fresh(())) => {}
        other => panic!("expected a fresh answer, got {other:?}"),
    }
}

#[track_caller]
pub fn assert_replayed(changed: Changed) {
    let Ok(Written::Replayed(answer)) = changed else {
        panic!("expected a replay, got {changed:?}");
    };
    assert_eq!((answer.status, answer.etag, answer.body), (204, None, None));
}

#[track_caller]
pub fn assert_conflict(changed: Changed, expected: &str) {
    match changed {
        Err(DomainError::UserGroupConflict { reason, .. }) if reason == expected => {}
        other => panic!("expected {expected}, got {other:?}"),
    }
}

#[track_caller]
fn assert_unavailable(changed: &Changed) {
    assert!(
        matches!(changed, Err(DomainError::ServiceUnavailable { .. })),
        "{changed:?}"
    );
}

#[track_caller]
fn assert_not_assignable(changed: &Changed) {
    let Err(DomainError::UserGroupGrantRefused { reason, .. }) = changed else {
        panic!("expected UserGroupGrantRefused, got {changed:?}");
    };
    assert_eq!(reason, ROLE_NOT_ASSIGNABLE);
}

// ── The scenarios ────────────────────────────────────────────────────

/// One test per scenario. `$setup` is a function that returns the harness of a
/// new database and whatever must live as long as the database.
macro_rules! membership_scenarios {
    ($setup:path) => {
        membership_scenarios! { $setup =>
            a_member_is_added_and_removed
            a_request_that_changes_nothing_leaves_no_event
            two_users_added_at_once_are_both_members
            a_removal_outdates_an_addition_in_progress
            a_removal_before_each_commit_ends_the_addition
            a_rename_and_another_member_do_not_disturb_an_addition
            an_addition_past_its_deadline_is_not_committed
            two_additions_for_one_free_place_end_with_one
            a_hidden_group_counts_and_a_group_of_another_tenant_does_not
            a_user_who_is_being_deleted_is_not_added
            a_group_that_is_being_deleted_only_loses_members
            a_repeated_request_changes_nothing
            a_request_that_finished_in_the_meantime_is_answered_from_it
            a_link_never_crosses_tenants
            a_grant_for_one_group_covers_only_that_group
            a_role_and_a_member_need_the_same_right_in_either_order
            a_role_that_arrives_during_an_addition_is_seen
            a_race_of_a_role_and_a_member_is_decided_in_one_order
            a_removal_works_while_nobody_answers
            nobody_is_added_while_the_stored_mode_differs
            a_mode_that_changes_during_an_addition_stops_it
            without_grants_the_authority_is_not_asked
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::membership::$scenario(harness).await;
            }
        )+
    };
}

pub async fn a_member_is_added_and_removed(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let before = m.stored_group(group).await;

    assert_fresh(m.add(group, user).await);
    assert_eq!(m.of(group).await, [user]);
    assert_eq!(m.asked(), (1, 1));
    assert_eq!(m.stored_group(group).await, before);

    assert_fresh(m.remove(group, user).await);
    assert!(m.of(group).await.is_empty());
    assert_eq!(m.asked(), (1, 1), "a removal asks nobody");
    // Only the revision: a client that holds the ETag must not see a change.
    let after = user_groups::Model {
        membership_revision: before.membership_revision + 1,
        ..before
    };
    assert_eq!(m.stored_group(group).await, after);

    assert_eq!(
        m.events().await,
        [
            ("member_added".to_owned(), group, user),
            ("member_removed".to_owned(), group, user),
        ]
    );
}

pub async fn a_request_that_changes_nothing_leaves_no_event(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.remove(group, user).await);
    assert_eq!(m.stored_group(group).await.membership_revision, 1);
    assert_fresh(m.add(group, user).await);

    // Checked like the first one, so the answer does not tell them apart.
    assert_fresh(m.add(group, user).await);

    assert_eq!(m.asked(), (2, 2));
    assert_eq!(m.of(group).await, [user]);
    assert_eq!(m.events().await, [("member_added".to_owned(), group, user)]);
}

pub async fn two_users_added_at_once_are_both_members(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    let users = [m.user(), m.user()];
    // Both have their snapshot before either of them commits.
    let both_wait = Arc::new(Barrier::new(2));
    for _ in users {
        let both_wait = Arc::clone(&both_wait);
        m.idp.meanwhile(async move {
            both_wait.wait().await;
        });
    }

    let (one, two) = tokio::join!(m.add(group, users[0]), m.add(group, users[1]));

    assert_fresh(one);
    assert_fresh(two);
    assert_eq!(m.of(group).await, sorted(users.to_vec()));
    assert_eq!(m.asked(), (2, 2), "one question each");
}

pub async fn a_removal_outdates_an_addition_in_progress(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    // The removal can come before or after the decision of the authority, and
    // be about another user.
    for case in 0..3 {
        let (user, other) = (m.user(), m.user());
        let (reads, questions) = m.asked();
        let removing = m.clone();
        let removed = if case == 1 { other } else { user };
        let removal = async move { assert_fresh(removing.remove(group, removed).await) };
        if case == 2 {
            m.authority.meanwhile(removal);
        } else {
            m.idp.meanwhile(removal);
        }

        assert_fresh(m.add(group, user).await);

        assert_eq!(
            m.asked(),
            (reads + 2, questions + 2),
            "case {case}: both were asked again"
        );
        assert!(m.of(group).await.contains(&user), "case {case}");
    }
}

pub async fn a_removal_before_each_commit_ends_the_addition(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    for _ in 0..2 {
        let removing = m.clone();
        m.authority
            .meanwhile(async move { assert_fresh(removing.remove(group, user).await) });
    }

    let added = m.add_with(group, user, "k").await;

    assert_conflict(added, "GROUP_CHANGED");
    assert!(m.of(group).await.is_empty());
    assert_eq!(m.asked(), (2, 2), "there is no third attempt");
    // A refusal is not stored, so the same request can be sent again.
    assert_fresh(m.add_with(group, user, "k").await);
    assert_eq!(m.of(group).await, [user]);
}

pub async fn a_rename_and_another_member_do_not_disturb_an_addition(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user, other) = (m.group().await, m.user(), m.user());
    let elsewhere = m.clone();
    m.idp.meanwhile(async move {
        let patch = UserGroupPatch {
            name: Some("renamed".to_owned()),
        };
        let scope = AccessScope::for_tenant(elsewhere.tenant);
        UnkeyedGroups::new(&elsewhere.harness.provider, &elsewhere.harness.outbox)
            .update(&scope, elsewhere.tenant, group, 1, &patch)
            .await
            .expect("rename");
        assert_fresh(elsewhere.add(group, other).await);
    });

    assert_fresh(m.add(group, user).await);

    assert_eq!(m.asked(), (2, 2), "one question for each user");
    assert_eq!(m.of(group).await, sorted(vec![user, other]));
    let group = m.stored_group(group).await;
    assert_eq!((&*group.name, group.version), ("renamed", 2));
}

pub async fn an_addition_past_its_deadline_is_not_committed(harness: Harness) {
    const LIFETIME: std::time::Duration = std::time::Duration::from_millis(100);
    let settings = Settings {
        limits: AdmissionLimits {
            lifetime: LIFETIME.try_into().expect("a short time"),
            ..AdmissionLimits::new(200)
        },
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, user) = (m.group().await, m.user());
    for _ in 0..2 {
        // Nothing else happens, only time passes.
        m.authority
            .meanwhile(async { tokio::time::sleep(2 * LIFETIME).await });
    }

    let added = m.add(group, user).await;

    assert_conflict(added, "GROUP_CHANGED");
    assert_eq!(m.asked(), (2, 2));
    assert!(m.of(group).await.is_empty());
}

pub async fn two_additions_for_one_free_place_end_with_one(harness: Harness) {
    let settings = Settings {
        limits: AdmissionLimits::new(2),
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let user = m.user();
    let groups = [m.group().await, m.group().await, m.group().await];
    assert_fresh(m.add(groups[0], user).await);
    let both_wait = Arc::new(Barrier::new(2));
    for _ in 0..2 {
        let both_wait = Arc::clone(&both_wait);
        m.idp.meanwhile(async move {
            both_wait.wait().await;
        });
    }

    let (one, two) = tokio::join!(m.add(groups[1], user), m.add(groups[2], user));

    let refused = match (one, two) {
        (Ok(_), Err(refused)) | (Err(refused), Ok(_)) => refused,
        other => panic!("expected one success, got {other:?}"),
    };
    assert!(
        matches!(
            refused,
            DomainError::UserGroupMembershipQuotaExceeded { max: 2 }
        ),
        "{refused:?}"
    );
    // A link that is already there takes no place, and a removal gives one back.
    assert_fresh(m.add(groups[0], user).await);
    assert_fresh(m.remove(groups[0], user).await);
    for group in &groups[1..] {
        assert_fresh(m.add(*group, user).await);
    }
}

pub async fn a_hidden_group_counts_and_a_group_of_another_tenant_does_not(harness: Harness) {
    let settings = Settings {
        limits: AdmissionLimits::new(1),
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, hidden, foreign) = (m.group().await, m.group().await, m.group_in(m.child).await);
    let user = m.user();
    // The same id in another tenant is another user.
    super::groups::insert_membership(&m.harness.provider, m.child, foreign, user).await;
    let limited = m.seen_through(Granted::enforcer(vec![one_group(m.tenant, group)]));
    assert_fresh(limited.add(group, user).await);
    assert_fresh(limited.remove(group, user).await);
    assert_fresh(m.add(hidden, user).await);

    let added = limited.add(group, user).await;

    assert!(
        matches!(
            added,
            Err(DomainError::UserGroupMembershipQuotaExceeded { max: 1 })
        ),
        "{added:?}"
    );
}

pub async fn a_user_who_is_being_deleted_is_not_added(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user, member) = (m.group().await, m.user(), m.user());
    assert_fresh(m.add(group, member).await);

    // The deletion starts while the addition is checked.
    for stage in 0..2 {
        let user = m.user();
        let (reads, questions) = m.asked();
        let elsewhere = m.clone();
        let deletion = async move { elsewhere.start_user_deletion(user).await };
        if stage == 0 {
            m.idp.meanwhile(deletion);
        } else {
            m.authority.meanwhile(deletion);
        }
        assert_conflict(m.add(group, user).await, "USER_DELETION_PENDING");
        assert_eq!(m.asked(), (reads + 1, questions + 1));
        assert_eq!(m.of(group).await, [member]);
    }

    // It started before.
    let asked = m.asked();
    m.start_user_deletion(user).await;
    m.start_user_deletion(member).await;
    assert_conflict(m.add(group, user).await, "USER_DELETION_PENDING");
    assert_eq!(m.asked(), asked, "nobody is asked");
    assert_fresh(m.remove(group, member).await);
    assert!(m.of(group).await.is_empty());

    // It ended without a deletion of the user.
    let deletions = m.deletions();
    deletions.clear(m.tenant, user).await.expect("clear");
    assert_fresh(m.add(group, user).await);
}

pub async fn a_group_that_is_being_deleted_only_loses_members(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, member, user) = (m.group().await, m.user(), m.user());
    assert_fresh(m.add(group, member).await);
    let elsewhere = m.clone();
    m.authority
        .meanwhile(async move { elsewhere.start_group_deletion(group).await });

    assert_conflict(m.add(group, user).await, "GROUP_DELETING");
    let asked = m.asked();
    assert_eq!(asked, (2, 2));
    assert_conflict(m.add(group, user).await, "GROUP_DELETING");
    assert_eq!(m.asked(), asked, "nobody is asked");
    assert_eq!(m.of(group).await, [member]);

    assert_fresh(m.remove(group, member).await);
    assert!(m.of(group).await.is_empty());
}

pub async fn a_repeated_request_changes_nothing(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add_with(group, user, "k").await);
    let asked = m.asked();

    assert_replayed(m.add_with(group, user, "k").await);
    assert_eq!(m.asked(), asked, "nobody is asked");

    // The answer to the addition was lost, and somebody removed the user since.
    // The same key is free for a removal.
    assert_fresh(m.remove_with(group, user, Some("k")).await);
    assert_replayed(m.add_with(group, user, "k").await);
    assert!(m.of(group).await.is_empty(), "the removal stays");

    assert_fresh(m.add_with(group, user, "new").await);
    assert_replayed(m.remove_with(group, user, Some("k")).await);
    assert_eq!(m.of(group).await, [user], "the addition stays");
    let revision = m.stored_group(group).await.membership_revision;
    assert_eq!(revision, 1, "only the one removal counts");

    // The key belongs to the caller, the method and the member.
    assert_fresh(m.add_as(OWNER_ADMIN, group, user, "k").await);
    assert_fresh(m.add_with(group, m.user(), "k").await);
}

/// A client that gives up and repeats its request can have both in progress.
pub async fn a_request_that_finished_in_the_meantime_is_answered_from_it(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    let mut events = Vec::new();
    for removed_since in [false, true] {
        let user = m.user();
        let (reads, questions) = m.asked();
        let elsewhere = m.clone();
        m.idp.meanwhile(async move {
            assert_fresh(elsewhere.add_with(group, user, "k").await);
            if removed_since {
                assert_fresh(elsewhere.remove(group, user).await);
            }
        });

        assert_replayed(m.add_with(group, user, "k").await);

        assert_eq!(m.of(group).await.contains(&user), !removed_since);
        assert_eq!(
            m.asked(),
            (reads + 2, questions + 2),
            "there is no second attempt"
        );
        events.push(("member_added".to_owned(), group, user));
        if removed_since {
            events.push(("member_removed".to_owned(), group, user));
        }
    }
    assert_eq!(m.events().await, events);
}

pub async fn a_link_never_crosses_tenants(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, foreign_group) = (m.group().await, m.group_in(m.child).await);
    let (user, foreign_user) = (m.user(), m.idp.user(m.child));

    // The provider answers for a service account as for an absent user.
    for stranger in [foreign_user, Uuid::new_v4()] {
        let added = m.add(group, stranger).await;
        let Err(DomainError::UserNotFound { detail, .. }) = &added else {
            panic!("expected UserNotFound, got {added:?}");
        };
        let expected = format!("user {stranger} not found in tenant {}", m.tenant);
        assert_eq!(detail, &expected);
    }
    assert_eq!(m.authority.questions(), 0);

    let reads = m.idp.reads();
    for stranger in [foreign_group, Uuid::new_v4()] {
        for changed in [m.add(stranger, user).await, m.remove(stranger, user).await] {
            let Err(DomainError::UserGroupNotFound { detail, .. }) = &changed else {
                panic!("expected UserGroupNotFound, got {changed:?}");
            };
            assert_eq!(detail, &format!("user group {stranger} not found"));
        }
    }
    assert_eq!(m.idp.reads(), reads, "nothing is said about the user");
    for group in [group, foreign_group] {
        assert!(m.of(group).await.is_empty());
        assert_eq!(m.stored_group(group).await.membership_revision, 0);
    }
}

pub async fn a_grant_for_one_group_covers_only_that_group(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, hidden, user) = (m.group().await, m.group().await, m.user());
    assert_fresh(m.add(hidden, user).await);
    let limited = m.seen_through(Granted::enforcer(vec![one_group(m.tenant, group)]));

    assert_fresh(limited.add(group, user).await);
    assert_fresh(limited.remove(group, user).await);
    for changed in [
        limited.add(hidden, m.user()).await,
        limited.remove(hidden, user).await,
    ] {
        assert!(
            matches!(changed, Err(DomainError::UserGroupNotFound { .. })),
            "{changed:?}"
        );
    }

    assert_eq!(m.of(hidden).await, [user]);
    assert_eq!(m.stored_group(hidden).await.membership_revision, 0);
}

pub async fn a_role_and_a_member_need_the_same_right_in_either_order(harness: Harness) {
    let m = Members::new(harness).await;

    // The role first, then the member.
    for (admin, may) in [(ADMIN, false), (OWNER_ADMIN, true)] {
        let (group, user) = (m.group().await, m.user());
        m.assign(OWNER_ADMIN, group).await.expect("assign");
        let added = m.add_as(admin, group, user, "k").await;
        if may {
            assert_fresh(added);
        } else {
            assert_not_assignable(&added);
        }
        assert_eq!(m.of(group).await == [user], may);
    }

    // The member first, then the role.
    for (admin, assigned) in [(ADMIN, Err(AssignError::NotAllowed)), (OWNER_ADMIN, Ok(()))] {
        let (group, user) = (m.group().await, m.user());
        assert_fresh(m.add_as(admin, group, user, "k").await);
        assert_eq!(m.assign(admin, group).await, assigned);
    }
}

pub async fn a_role_that_arrives_during_an_addition_is_seen(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let elsewhere = m.clone();
    m.idp.meanwhile(async move {
        let assigned = elsewhere.assign(OWNER_ADMIN, group).await;
        assigned.expect("assign");
    });

    let added = m.add(group, user).await;

    assert_not_assignable(&added);
    assert!(m.of(group).await.is_empty());
}

impl Members {
    async fn assign(&self, admin: Uuid, group: Uuid) -> Result<(), AssignError> {
        let assigned = self.authority.assign(admin, self.tenant, group, OWNER);
        assigned.await.map(drop)
    }
}

/// A member gets a role that the one who added them may not assign only if
/// somebody who may assign it did so afterwards.
pub async fn a_race_of_a_role_and_a_member_is_decided_in_one_order(harness: Harness) {
    let m = Members::new(harness).await;
    for round in 0..ROUNDS {
        let (group, user) = (m.group().await, m.user());
        let start = Arc::new(Barrier::new(2));
        let addition = tokio::spawn({
            let (m, start) = (m.clone(), Arc::clone(&start));
            async move {
                start.wait().await;
                m.add(group, user).await
            }
        });
        let assignment = tokio::spawn({
            let m = m.clone();
            async move {
                start.wait().await;
                m.assign(OWNER_ADMIN, group).await
            }
        });
        let added = addition.await.expect("join");
        assignment.await.expect("join").expect("assign");

        let decisions = m.authority.decisions(group);
        let members = m.of(group).await;
        match added {
            Ok(Written::Fresh(())) => {
                assert_eq!(
                    decisions,
                    [Decision::Admitted, Decision::Assigned],
                    "round {round}"
                );
                assert_eq!(members, [user], "round {round}");
            }
            Err(DomainError::UserGroupGrantRefused { .. }) => {
                assert_eq!(
                    decisions,
                    [Decision::Assigned, Decision::Refused],
                    "round {round}"
                );
                assert!(members.is_empty(), "round {round}");
            }
            other => panic!("round {round}: {other:?}"),
        }
    }
}

pub async fn a_removal_works_while_nobody_answers(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user, other) = (m.group().await, m.user(), m.user());
    assert_fresh(m.add(group, user).await);

    m.idp.set_down(true);
    m.authority.behave(Behavior::Fail);
    let added = m.add(group, other).await;
    assert!(
        matches!(added, Err(DomainError::IdpUnavailable { .. })),
        "{added:?}"
    );
    m.idp.set_down(false);
    assert_unavailable(&m.add(group, other).await);
    assert_eq!(m.of(group).await, [user]);

    m.idp.set_down(true);
    let asked = m.asked();
    assert_fresh(m.remove(group, user).await);
    assert_eq!(m.asked(), asked);
    assert!(m.of(group).await.is_empty());
}

pub async fn nobody_is_added_while_the_stored_mode_differs(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());

    // Another process has switched grants off.
    let changed = m.modes().change(Required, Disabled).await;
    assert!(changed.expect("change"));
    assert_unavailable(&m.add(group, user).await);
    assert_fresh(m.remove(group, user).await);

    // Nobody has stored a mode.
    let conn = m.harness.provider.conn().expect("conn");
    user_group_grant_mode::Entity::delete_many()
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("delete the mode");
    assert_unavailable(&m.add(group, user).await);

    assert_eq!(m.asked(), (0, 0));
    assert!(m.of(group).await.is_empty());
}

pub async fn a_mode_that_changes_during_an_addition_stops_it(harness: Harness) {
    let settings = Settings {
        mode: Disabled,
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, user) = (m.group().await, m.user());
    let modes = m.modes();
    // From now on roles can be assigned to groups, and this process would not
    // ask anybody.
    m.idp.meanwhile(async move {
        let changed = modes.change(Disabled, Required).await;
        assert!(changed.expect("change"));
    });

    let added = m.add(group, user).await;

    assert_unavailable(&added);
    assert!(m.of(group).await.is_empty());
    assert_eq!(m.asked(), (1, 0), "there is no second attempt");
}

pub async fn without_grants_the_authority_is_not_asked(harness: Harness) {
    let settings = Settings {
        mode: Disabled,
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, user) = (m.group().await, m.user());
    m.authority.behave(Behavior::Fail);

    assert_fresh(m.add(group, user).await);

    assert_eq!(m.of(group).await, [user]);
    assert_eq!(m.asked(), (1, 0));
}
