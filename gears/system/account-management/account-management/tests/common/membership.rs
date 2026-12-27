//! Members of user groups: a fixture with an identity provider and a grant
//! authority, and the scenarios that run on `SQLite` and on Postgres.
//!
//! A scenario about something that happens during an addition uses
//! [`TestIdp::meanwhile`] or [`TestGrantAuthority::meanwhile`]: it runs to its
//! end while the addition waits for the answer. So no scenario depends on the
//! speed of the machine.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use account_management::config::ListingConfig;
use account_management::domain::error::DomainError;
use account_management::domain::user::pending_deprovision::{AttemptId, PendingDeprovisionRepo};
use account_management::domain::user::point_read::UserPointRead;
use account_management::domain::user_group::audit::RequestedBy;
use account_management::domain::user_group::grants::GrantMode::{self, Disabled, Required};
use account_management::domain::user_group::grants::StoredGrantMode;
use account_management::domain::user_group::membership::model::{AdmissionLimits, LinkFilter};
use account_management::domain::user_group::membership::repo::UserGroupMembershipRepo;
use account_management::domain::user_group::membership::service::UserGroupMembershipService;
use account_management::domain::user_group::model::{NewUserGroup, UserGroupPatch};
use account_management::domain::user_group::replay::Written;
use account_management::infra::storage::entity::{
    user_group_grant_mode, user_group_memberships, user_group_removals, user_groups,
};
use account_management::infra::storage::repo_impl::{
    PendingDeprovisionRepoImpl, UserGroupMembershipRepoImpl, UserGroupRepoImpl,
};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use account_management_sdk::{
    IdpDeprovisionUserRequest, IdpGetUserRequest, IdpPluginClient, IdpUser,
    IdpUserOperationFailure, MembershipSelector,
};
use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;
use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_odata::{CursorV1, ODataQuery};
use toolkit_security::{
    AccessScope, ScopeConstraint, ScopeFilter, SecurityContext, pep_properties,
};
use uuid::Uuid;

use super::grant_authority::{
    AssignError, Behavior, Decision, Meanwhile, ROLE_NOT_ASSIGNABLE, TestGrantAuthority,
    start_beside, start_unless, store_mode, stored_mode,
};
use super::groups::{Granted, UnkeyedGroups, committed_events, group_name, one_group};
use super::{
    Harness, TestServices, allow_all, build_services, ctx_for_with_subject, mock_enforcer,
    seed_active_child, seed_root, sorted, types_registry_for_users,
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
    users: Mutex<HashMap<(Uuid, Uuid), IdpUser>>,
    down: AtomicBool,
    /// The users whose record cannot be read, with the text of the failure.
    broken: Mutex<HashMap<Uuid, String>>,
    /// The tenant and the user of each read.
    reads: Mutex<Vec<(Uuid, Uuid)>>,
    meanwhile: Mutex<VecDeque<Meanwhile>>,
    deletions: AtomicUsize,
    /// For each deletion whose answer gets lost, whether the user is gone.
    lost: Mutex<VecDeque<bool>>,
    during_deletion: Mutex<VecDeque<Meanwhile>>,
}

impl TestIdp {
    /// Create a user of the tenant.
    pub fn user(&self, tenant_id: Uuid) -> Uuid {
        let user = IdpUser::new(Uuid::new_v4(), "user");
        let user_id = user.id;
        self.insert(tenant_id, user);
        user_id
    }

    pub fn insert(&self, tenant_id: Uuid, user: IdpUser) {
        let key = (tenant_id, user.id);
        self.users.lock().unwrap().insert(key, user);
    }

    /// Forget the user, as after a deletion that AM does not know of.
    pub fn delete(&self, tenant_id: Uuid, user_id: Uuid) {
        self.users.lock().unwrap().remove(&(tenant_id, user_id));
    }

    /// Fail every read of the user with this text.
    pub fn break_record(&self, user_id: Uuid, detail: &str) {
        let mut broken = self.broken.lock().unwrap();
        broken.insert(user_id, detail.to_owned());
    }

    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    pub fn reads(&self) -> usize {
        self.reads.lock().unwrap().len()
    }

    /// The tenant and the user of each read, in order.
    pub fn users_read(&self) -> Vec<(Uuid, Uuid)> {
        self.reads.lock().unwrap().clone()
    }

    /// How often AM has asked for the deletion of a user.
    pub fn deletions(&self) -> usize {
        self.deletions.load(Ordering::SeqCst)
    }

    /// Lose the answer to the next deletion that AM asks for. `deleted` says
    /// whether the user is gone.
    pub fn lose_next_answer(&self, deleted: bool) {
        self.lost.lock().unwrap().push_back(deleted);
    }

    /// As [`Self::meanwhile`], during the next deletion that AM asks for.
    pub fn during_deletion(&self, happens: impl Future<Output = ()> + Send + 'static) {
        let mut during_deletion = self.during_deletion.lock().unwrap();
        during_deletion.push_back(Box::pin(happens));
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
        let key = (req.tenant_context.tenant_id, req.user_id);
        self.reads.lock().unwrap().push(key);
        // The answer is on its way while something else happens.
        let user = self.users.lock().unwrap().get(&key).cloned();
        let meanwhile = self.meanwhile.lock().unwrap().pop_front();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(IdpUserOperationFailure::Unavailable {
                detail: "down".to_owned(),
            });
        }
        if let Some(detail) = self.broken.lock().unwrap().get(&req.user_id) {
            return Err(IdpUserOperationFailure::Unavailable {
                detail: detail.clone(),
            });
        }
        user.ok_or_else(|| IdpUserOperationFailure::NotFound {
            detail: "no such user".to_owned(),
        })
    }

    async fn deprovision_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpDeprovisionUserRequest,
    ) -> Result<(), IdpUserOperationFailure> {
        self.deletions.fetch_add(1, Ordering::SeqCst);
        let meanwhile = self.during_deletion.lock().unwrap().pop_front();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        let lost = self.lost.lock().unwrap().pop_front();
        if lost != Some(false) {
            self.delete(req.tenant_context.tenant_id, req.user_id);
        }
        match lost {
            None => Ok(()),
            Some(_) => Err(IdpUserOperationFailure::Unavailable {
                detail: "timeout".to_owned(),
            }),
        }
    }
}

// ── The fixture ──────────────────────────────────────────────────────

/// A deployment.
#[derive(Clone, Copy)]
pub struct Settings {
    pub mode: GrantMode,
    pub limits: AdmissionLimits,
    /// `user_groups.enabled` of the configuration.
    pub enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Required,
            limits: AdmissionLimits::new(200),
            enabled: true,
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

        let authority = TestGrantAuthority::without_am();
        authority.allow(OWNER_ADMIN, OWNER);
        let grants = start_beside(&authority, &harness.provider, settings.mode).await;
        let grants = grants.expect("start");

        let harness = Arc::new(harness);
        let idp = Arc::new(TestIdp::default());
        let service = service(
            &harness,
            Arc::clone(&idp) as _,
            &grants,
            settings,
            mock_enforcer(),
        );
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
                Arc::clone(&self.idp) as _,
                &self.grants,
                self.settings,
                enforcer,
            ),
            ..self.clone()
        }
    }

    /// The service with another identity provider.
    pub fn service_over(&self, idp: Arc<dyn IdpPluginClient>) -> Arc<UserGroupMembershipService> {
        let (harness, grants) = (&self.harness, &self.grants);
        service(harness, idp, grants, self.settings, mock_enforcer())
    }

    /// The same process with `user_groups.enabled` switched off.
    #[must_use]
    pub fn switched_off(&self) -> Self {
        let settings = Settings {
            enabled: false,
            ..self.settings
        };
        Self {
            settings,
            ..self.clone()
        }
        .seen_through(mock_enforcer())
    }

    /// Every service of the process, for the router and the SDK client.
    pub fn services(&self) -> TestServices {
        TestServices {
            user_group_deletion_service: self.group_deletion_service(mock_enforcer()),
            user_group_membership_service: Arc::clone(&self.service),
            ..build_services(&self.harness)
        }
    }

    /// Store this mode, as another process would.
    pub async fn store_mode(&self, mode: StoredGrantMode) {
        store_mode(&self.harness.provider, mode).await;
    }

    pub async fn delete_mode(&self) {
        let conn = self.harness.provider.conn().expect("conn");
        user_group_grant_mode::Entity::delete_many()
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("delete the mode");
    }

    /// Another process with the same database, started with this mode.
    pub async fn restarted(&self, mode: GrantMode) -> Self {
        let started = start_beside(&self.authority, &self.harness.provider, mode).await;
        let settings = Settings {
            mode,
            ..self.settings
        };
        Self {
            grants: started.expect("start"),
            settings,
            ..self.clone()
        }
        .seen_through(mock_enforcer())
    }

    pub fn deletions(&self) -> PendingDeprovisionRepoImpl {
        let (provider, outbox) = (&self.harness.provider, &self.harness.outbox);
        PendingDeprovisionRepoImpl::new(Arc::clone(provider), Arc::clone(outbox))
    }

    /// Create a group in `tenant_id`.
    pub async fn group_in(&self, tenant_id: Uuid) -> Uuid {
        let group = NewUserGroup {
            tenant_id,
            id: Uuid::new_v4(),
            name: group_name(&format!("group {}", Uuid::new_v4())),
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

    /// The removals that are remembered, in their order.
    pub async fn removals(&self) -> Vec<user_group_removals::Model> {
        super::groups::stored_removals(&self.harness.provider).await
    }

    /// Let the removal of the user be as if it had happened this much earlier.
    async fn age_removal(&self, user: Uuid, by: std::time::Duration) {
        use user_group_removals::{Column, Entity};
        let removals = self.removals().await;
        let removal = removals.iter().find(|row| row.user_id == user);
        let removed_at = removal.expect("a removal").removed_at - by;
        let conn = self.harness.provider.conn().expect("conn");
        Entity::update_many()
            .col_expr(Column::RemovedAt, Expr::value(removed_at))
            .filter(Column::UserId.eq(user))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("change the time");
    }

    pub async fn start_user_deletion(&self, user: Uuid) {
        let (deletions, attempt) = (self.deletions(), AttemptId::issue());
        let by = asked_by_admin(self.tenant);
        let begun = deletions.begin(self.tenant, user, attempt, &by).await;
        begun.expect("begin");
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

    /// Let this happen during the checks of the next addition: before AM gets the
    /// answer of the identity provider, or the one of the authority.
    fn before_the_commit(
        &self,
        authority_has_decided: bool,
        happens: impl Future<Output = ()> + Send + 'static,
    ) {
        if authority_has_decided {
            self.authority.meanwhile(happens);
        } else {
            self.idp.meanwhile(happens);
        }
    }

    /// How often the identity provider and the authority were asked.
    pub fn asked(&self) -> (usize, usize) {
        (self.idp.reads(), self.authority.questions())
    }
}

fn store(harness: &Harness, settings: Settings) -> UserGroupMembershipRepoImpl {
    let (provider, outbox) = (Arc::clone(&harness.provider), Arc::clone(&harness.outbox));
    UserGroupMembershipRepoImpl::new(provider, outbox, settings.limits)
}

fn service(
    harness: &Harness,
    idp: Arc<dyn IdpPluginClient>,
    grants: &Arc<PublishedGrantGuard>,
    settings: Settings,
    enforcer: PolicyEnforcer,
) -> Arc<UserGroupMembershipService> {
    let (provider, outbox) = (&harness.provider, &harness.outbox);
    let users = UserPointRead::new(
        Arc::clone(&harness.repo) as _,
        idp,
        types_registry_for_users(),
    );
    let memberships = store(harness, settings);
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
        ListingConfig::default().max_top,
        settings.enabled,
    ))
}

/// The service of a process without a grant authority, for tests about
/// something else.
pub fn service_without_grants(
    harness: &Harness,
    idp: Arc<dyn IdpPluginClient>,
) -> Arc<UserGroupMembershipService> {
    let settings = Settings {
        mode: Disabled,
        ..Settings::default()
    };
    let grants = PublishedGrantGuard::new(
        settings.mode,
        std::time::Duration::from_secs(30),
        Vec::new(),
    );
    service(harness, idp, &Arc::new(grants), settings, mock_enforcer())
}

impl Members {
    /// Store a link past every check.
    pub async fn link(&self, tenant: Uuid, group: Uuid, user: Uuid) {
        super::groups::insert_membership(&self.harness.provider, tenant, group, user).await;
    }

    /// One page of a lookup in the root tenant, as pairs of user and group, and
    /// the cursor of the next one.
    async fn page(
        &self,
        selector: &MembershipSelector,
        limit: u64,
        cursor: Option<String>,
    ) -> (Vec<(Uuid, Uuid)>, Option<String>) {
        let ctx = ctx_for_with_subject(self.tenant, ADMIN);
        let mut query = ODataQuery::new().with_limit(limit);
        query.cursor = cursor.map(|cursor| CursorV1::decode(&cursor).expect("a cursor"));
        let links = self
            .service
            .list_memberships(&ctx, self.tenant, selector.clone(), query)
            .await
            .expect("a page");
        let items = links.items.iter();
        let pairs = items.map(|link| (link.user_id, link.group_id)).collect();
        (pairs, links.page_info.next_cursor)
    }

    /// Every page of a lookup in the root tenant.
    async fn walk(&self, selector: MembershipSelector, limit: u64) -> Vec<Vec<(Uuid, Uuid)>> {
        let mut pages = Vec::new();
        let mut cursor = None;
        loop {
            let (page, next) = self.page(&selector, limit, cursor).await;
            pages.push(page);
            if next.is_none() {
                return pages;
            }
            assert!(pages.len() < 50, "the walk does not end");
            cursor = next;
        }
    }
}

/// The request of [`ADMIN`] to delete a user of this tenant.
pub fn asked_by_admin(tenant: Uuid) -> RequestedBy {
    RequestedBy {
        actor: (&ctx_for_with_subject(tenant, ADMIN)).into(),
        correlation_id: Some("req-42".to_owned()),
    }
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
    assert!(matches!(changed, Ok(Written::Replayed(()))), "{changed:?}");
}

#[track_caller]
pub fn assert_conflict(changed: Changed, expected: &str) {
    match changed {
        Err(DomainError::UserGroupConflict { reason, .. }) if reason.as_wire() == expected => {}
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
            a_removal_ends_the_additions_of_this_user_in_progress
            removals_of_others_do_not_disturb_an_addition
            a_hundred_removals_of_strangers_do_not_disturb_an_addition
            only_a_removal_after_the_snapshot_counts
            the_last_removal_of_a_user_is_remembered
            a_removal_is_forgotten_after_five_minutes
            a_rename_and_another_member_do_not_disturb_an_addition
            an_addition_past_its_deadline_is_not_committed
            two_additions_for_one_free_place_end_with_one
            a_hidden_group_counts_and_a_group_of_another_tenant_does_not
            a_user_who_is_being_deleted_is_not_added
            a_user_whose_deletion_was_refused_can_be_added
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
            a_cancelled_switch_lets_an_old_process_add_members_again
            without_grants_the_authority_is_not_asked
            pages_of_links_are_complete_and_ordered_by_user_and_group
            a_walk_goes_on_where_it_was_when_links_come_and_go
            a_lookup_shows_only_what_the_scope_covers
            the_store_keeps_to_the_scope_by_itself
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
    assert_eq!(m.stored_group(group).await, before);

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

/// Whoever got the answer to a removal must be able to rely on it. So an
/// addition that was sent before does not start again by itself.
pub async fn a_removal_ends_the_additions_of_this_user_in_progress(harness: Harness) {
    let m = Members::new(harness).await;
    // Before AM gets the answer of the provider, or the one of the authority.
    for authority_has_decided in [false, true] {
        for was_member in [false, true] {
            let case = format!("{authority_has_decided} {was_member}");
            let (group, user) = (m.group().await, m.user());
            if was_member {
                assert_fresh(m.add(group, user).await);
            }
            let (reads, questions) = m.asked();
            let removing = m.clone();
            m.before_the_commit(authority_has_decided, async move {
                assert_fresh(removing.remove(group, user).await);
            });

            let added = m.add_with(group, user, "k").await;

            assert_conflict(added, "GROUP_CHANGED");
            assert!(m.of(group).await.is_empty(), "{case}: the removal stays");
            assert_eq!(m.asked(), (reads + 1, questions + 1), "{case}: once each");

            // The answer is not stored, so the same request can be sent again.
            assert_fresh(m.add_with(group, user, "k").await);
            assert_eq!(m.of(group).await, [user], "{case}");
            assert_eq!(m.asked(), (reads + 2, questions + 2), "{case}: once each");
        }
    }
}

/// Whoever may only remove members must not be able to hold up additions.
pub async fn removals_of_others_do_not_disturb_an_addition(harness: Harness) {
    let m = Members::new(harness).await;
    for authority_has_decided in [false, true] {
        let (group, other_group) = (m.group().await, m.group().await);
        let (user, member, stranger) = (m.user(), m.user(), m.user());
        assert_fresh(m.add(group, member).await);
        assert_fresh(m.add(other_group, user).await);
        let asked = m.asked();
        let removing = m.clone();
        m.before_the_commit(authority_has_decided, async move {
            for (group, user) in [(group, member), (group, stranger), (other_group, user)] {
                assert_fresh(removing.remove(group, user).await);
            }
        });

        assert_fresh(m.add(group, user).await);

        assert_eq!(m.asked(), (asked.0 + 1, asked.1 + 1), "nothing is repeated");
        assert_eq!(m.of(group).await, [user]);
        assert!(m.of(other_group).await.is_empty());
    }
}

/// A synchronization cleans up while an administrator adds somebody.
pub async fn a_hundred_removals_of_strangers_do_not_disturb_an_addition(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let removing = m.clone();
    m.authority.meanwhile(async move {
        for _ in 0..100 {
            assert_fresh(removing.remove(group, Uuid::new_v4()).await);
        }
    });

    assert_fresh(m.add(group, user).await);

    assert_eq!(m.asked(), (1, 1));
    assert_eq!(m.of(group).await, [user]);
}

pub async fn only_a_removal_after_the_snapshot_counts(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    for _ in 0..2 {
        assert_fresh(m.remove(group, user).await);
        assert_fresh(m.add(group, user).await);

        // There is a removal from before already.
        let removing = m.clone();
        m.idp.meanwhile(async move {
            for _ in 0..2 {
                assert_fresh(removing.remove(group, user).await);
            }
        });
        assert_conflict(m.add(group, user).await, "GROUP_CHANGED");
        assert!(m.of(group).await.is_empty());
    }
}

pub async fn the_last_removal_of_a_user_is_remembered(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, member, stranger) = (m.group().await, m.user(), Uuid::new_v4());
    assert_fresh(m.add(group, member).await);
    let removed = async |user| {
        assert_fresh(m.remove(group, user).await);
        let removals = m.removals().await;
        let mut removals = removals.into_iter().filter(|row| row.user_id == user);
        let row = removals.next().expect("it is remembered");
        assert_eq!(removals.next(), None, "once");
        row
    };

    // With a link and without one.
    for user in [member, stranger] {
        let first = removed(user).await;
        assert_eq!((first.tenant_id, first.group_id), (m.tenant, group));
        let last = removed(user).await;
        assert_eq!(last.revision, first.revision + 1);
        assert!(last.removed_at >= first.removed_at);
    }

    // It is the clock of the database, which can differ a little from this one.
    for removal in m.removals().await {
        let age = OffsetDateTime::now_utc() - removal.removed_at;
        assert!(age.abs() < time::Duration::minutes(1), "{age}");
    }
}

pub async fn a_removal_is_forgotten_after_five_minutes(harness: Harness) {
    const FIVE_MINUTES: std::time::Duration = std::time::Duration::from_secs(300);
    const ALMOST: std::time::Duration = std::time::Duration::from_secs(290);
    let m = Members::new(harness).await;
    let (group, oldest, old) = (m.group().await, m.user(), m.user());
    let (recent, now) = (m.user(), m.user());
    // The oldest one is not the first one that the store meets.
    for user in [now, old, recent, oldest] {
        assert_fresh(m.remove(group, user).await);
    }
    m.age_removal(oldest, 2 * FIVE_MINUTES).await;
    m.age_removal(old, FIVE_MINUTES).await;
    m.age_removal(recent, ALMOST).await;
    let left = async || {
        let removals = m.removals().await;
        removals.iter().map(|row| row.user_id).collect::<Vec<_>>()
    };

    let batch = store(&m.harness, m.settings).delete_old_removals(1).await;
    assert_eq!(batch.expect("delete"), 1);
    assert_eq!(
        left().await,
        [now, old, recent],
        "one batch, the oldest first"
    );
    let rest = m
        .service
        .delete_old_removals(&CancellationToken::new())
        .await;
    assert_eq!(rest.expect("delete"), 1);
    assert_eq!(left().await, [now, recent]);
    let none = m
        .service
        .delete_old_removals(&CancellationToken::new())
        .await;
    assert_eq!(none.expect("delete"), 0);
}

pub async fn a_rename_and_another_member_do_not_disturb_an_addition(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user, other) = (m.group().await, m.user(), m.user());
    let elsewhere = m.clone();
    m.idp.meanwhile(async move {
        let patch = UserGroupPatch {
            name: Some(group_name("renamed")),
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
    // Nothing else happens, only time passes.
    m.authority
        .meanwhile(async { tokio::time::sleep(2 * LIFETIME).await });

    let added = m.add(group, user).await;

    assert_conflict(added, "GROUP_CHANGED");
    assert_eq!(m.asked(), (1, 1));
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
}

pub async fn a_user_whose_deletion_was_refused_can_be_added(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let (deletions, attempt) = (m.deletions(), AttemptId::issue());
    let by = asked_by_admin(m.tenant);
    let begun = deletions.begin(m.tenant, user, attempt, &by).await;
    begun.expect("begin");
    assert_conflict(m.add(group, user).await, "USER_DELETION_PENDING");

    let refused = deletions.refused(m.tenant, user, attempt).await;

    assert!(refused.expect("refused"));
    assert_fresh(m.add(group, user).await);
}

pub async fn a_group_that_is_being_deleted_only_loses_members(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, member, user) = (m.group().await, m.user(), m.user());
    assert_fresh(m.add(group, member).await);
    let elsewhere = m.clone();
    m.authority
        .meanwhile(async move { drop(elsewhere.begin_deletion(group).await) });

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
    let removals = m.removals().await;
    assert_replayed(m.remove_with(group, user, Some("k")).await);
    assert_eq!(m.of(group).await, [user], "the addition stays");
    assert_eq!(m.removals().await, removals, "only the one removal counts");
    // Neither does it end an addition in progress.
    let repeating = m.clone();
    m.idp.meanwhile(async move {
        assert_replayed(repeating.remove_with(group, user, Some("k")).await);
    });
    assert_fresh(m.add(group, user).await);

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
    }
    assert_eq!(m.removals().await, []);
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
    let removals = m.removals().await;
    assert!(
        removals.iter().all(|row| row.group_id == group),
        "{removals:?}"
    );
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

/// The process has started with `required`, and another one has changed the mode
/// since. `closing` is the mode of no process, so no process adds anybody then.
pub async fn nobody_is_added_while_the_stored_mode_differs(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());

    for stored in [StoredGrantMode::Closing, StoredGrantMode::Disabled] {
        m.store_mode(stored).await;
        assert_unavailable(&m.add(group, user).await);
        assert_fresh(m.remove(group, user).await);
    }
    m.delete_mode().await;
    assert_unavailable(&m.add(group, user).await);

    assert_eq!(m.asked(), (0, 0));
    assert!(m.of(group).await.is_empty());
}

/// It is no conflict: the same request would fail on this process every time.
pub async fn a_mode_that_changes_during_an_addition_stops_it(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    for changed_to in [
        Some(StoredGrantMode::Closing),
        Some(StoredGrantMode::Disabled),
        None,
    ] {
        m.store_mode(StoredGrantMode::Required).await;
        let (reads, questions) = m.asked();
        let elsewhere = m.clone();
        m.authority.meanwhile(async move {
            match changed_to {
                Some(mode) => elsewhere.store_mode(mode).await,
                None => elsewhere.delete_mode().await,
            }
        });

        let added = m.add(group, user).await;

        assert_unavailable(&added);
        assert_eq!(m.asked(), (reads + 1, questions + 1), "{changed_to:?}");
    }

    // A process that asks nobody. From now on roles can be assigned to groups.
    let m = m.restarted(Disabled).await;
    for changed_to in [StoredGrantMode::Required, StoredGrantMode::Closing] {
        m.store_mode(StoredGrantMode::Disabled).await;
        let (reads, questions) = m.asked();
        let elsewhere = m.clone();
        m.idp
            .meanwhile(async move { elsewhere.store_mode(changed_to).await });

        let added = m.add(group, user).await;

        assert_unavailable(&added);
        assert_eq!(m.asked(), (reads + 1, questions), "{changed_to:?}");
    }
    assert!(m.of(group).await.is_empty());
}

/// Another process switches grants off, and somebody stops it while it waits for
/// the authority.
pub async fn a_cancelled_switch_lets_an_old_process_add_members_again(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let cancel = CancellationToken::new();
    let (old, stop) = (m.clone(), cancel.clone());
    m.authority.during_check(async move {
        assert_unavailable(&old.add(group, user).await);
        stop.cancel();
        std::future::pending::<()>().await;
    });

    let started = start_unless(&cancel, &m.authority, &m.harness.provider, Disabled).await;

    let err = started.err().expect("cancelled");
    assert!(err.contains("cancelled"), "{err}");
    let stored = stored_mode(&m.harness.provider).await;
    assert_eq!(stored, Some(StoredGrantMode::Required));
    assert_fresh(m.add(group, user).await);
    assert_eq!(m.of(group).await, [user]);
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

/// The ids are random, so the order of the database must be the order of the
/// cursors.
pub async fn pages_of_links_are_complete_and_ordered_by_user_and_group(harness: Harness) {
    let m = Members::new(harness).await;
    let users: Vec<_> = (0..5).map(|_| Uuid::new_v4()).collect();
    let mut expected = Vec::new();
    let mut groups = Vec::new();
    for _ in 0..3 {
        let group = m.group().await;
        groups.push(group);
        for user in &users {
            m.link(m.tenant, group, *user).await;
            expected.push((*user, group));
        }
    }
    expected.sort_unstable();
    // Not asked for, but in the same groups.
    m.link(m.tenant, groups[0], Uuid::new_v4()).await;

    let pages = m.walk(MembershipSelector::Users(users.clone()), 4).await;

    let sizes: Vec<_> = pages.iter().map(Vec::len).collect();
    assert_eq!(sizes, [4, 4, 4, 3]);
    assert_eq!(pages.concat(), expected);

    let pages = m.walk(MembershipSelector::Group(groups[1]), 2).await;
    expected.retain(|(_, group)| *group == groups[1]);
    assert_eq!(pages.concat(), expected);
    assert_eq!(pages.len(), 3);
}

/// The cursor names a place in the order and not a row. The last row of a page
/// can be gone when the next page is read, and a later one can be new.
pub async fn a_walk_goes_on_where_it_was_when_links_come_and_go(harness: Harness) {
    let m = Members::new(harness).await;
    let users = sorted((0..5).map(|_| Uuid::new_v4()).collect());
    let group = m.group().await;
    for user in [users[0], users[1], users[4]] {
        m.link(m.tenant, group, user).await;
    }
    for selector in [
        MembershipSelector::Group(group),
        MembershipSelector::Users(users.clone()),
    ] {
        let (first, cursor) = m.page(&selector, 2, None).await;
        assert_eq!(first, [(users[0], group), (users[1], group)]);

        assert_fresh(m.remove(group, users[1]).await);
        m.link(m.tenant, group, users[2]).await;

        let (second, end) = m.page(&selector, 2, cursor).await;
        assert_eq!(second, [(users[2], group), (users[4], group)]);
        assert_eq!(end, None);

        // As before, for the other lookup.
        assert_fresh(m.remove(group, users[2]).await);
        m.link(m.tenant, group, users[1]).await;
    }
}

pub async fn a_lookup_shows_only_what_the_scope_covers(harness: Harness) {
    let m = Members::new(harness).await;
    let (visible, hidden) = (m.group().await, m.group().await);
    let foreign = m.group_in(m.child).await;
    let users = sorted((0..3).map(|_| Uuid::new_v4()).collect());
    for user in &users {
        m.link(m.tenant, hidden, *user).await;
        m.link(m.child, foreign, *user).await;
    }
    m.link(m.tenant, visible, users[1]).await;
    let of_users = || MembershipSelector::Users(users.clone());
    let limited = m.seen_through(Granted::enforcer(vec![one_group(m.tenant, visible)]));

    let all = m.walk(of_users(), 100).await;
    let pages = limited.walk(of_users(), 1).await;

    assert_eq!(all.concat().len(), 4, "one tenant only");
    assert_eq!(pages, [[(users[1], visible)]]);
    let ctx = ctx_for_with_subject(m.tenant, ADMIN);
    for group in [hidden, foreign] {
        let members = limited
            .service
            .list_members(&ctx, m.tenant, group, ODataQuery::new())
            .await;
        assert!(
            matches!(members, Err(DomainError::UserGroupNotFound { .. })),
            "{members:?}"
        );
    }
}

/// Whether or not the service looked for the group before.
pub async fn the_store_keeps_to_the_scope_by_itself(harness: Harness) {
    let m = Members::new(harness).await;
    let (visible, hidden) = (m.group().await, m.group().await);
    let foreign = m.group_in(m.child).await;
    let users = [Uuid::new_v4(), Uuid::new_v4()];
    for user in users {
        m.link(m.tenant, hidden, user).await;
        m.link(m.child, foreign, user).await;
    }
    m.link(m.tenant, visible, users[0]).await;
    let only_visible = ScopeConstraint::new(vec![
        ScopeFilter::eq(pep_properties::OWNER_TENANT_ID, m.tenant),
        ScopeFilter::eq(pep_properties::RESOURCE_ID, visible),
    ]);
    let scope = AccessScope::single(only_visible);
    let store = store(&m.harness, m.settings);
    for (filter, rows) in [
        (LinkFilter::Group(hidden), 0),
        (LinkFilter::Group(foreign), 0),
        (LinkFilter::Group(visible), 1),
        (LinkFilter::Users(users.into()), 1),
        (LinkFilter::Users(BTreeSet::new()), 0),
    ] {
        let links = store
            .list(&scope, m.tenant, &filter, &ODataQuery::new())
            .await
            .expect("a page");
        assert_eq!(links.items.len(), rows, "{filter:?}");
    }
}
