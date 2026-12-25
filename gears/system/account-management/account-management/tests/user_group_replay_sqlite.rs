//! Replay of keyed user-group requests and the audit events of changes,
//! through the service and the repository on a `SQLite` file: every pooled
//! connection opens the file on its own, so concurrent writers really meet.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use account_management::domain::error::DomainError;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::retention::HardDeleteOutcome;
use account_management::domain::user_group::replay::{StoredAnswer, Written, group_path};
use account_management::domain::user_group::service::UserGroupService;
use account_management::infra::storage::entity::{tenants, user_group_operations, user_groups};
use account_management_sdk::{
    CreateUserGroupRequest, UpdateTenantRequest, UpdateUserGroupRequest, UserGroup,
    UserGroupWriteOptions,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use time::{Duration, OffsetDateTime};
use tokio::sync::Barrier;
use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use common::groups::{
    self, EventCollector, Granted, committed_events, fresh, one_group, whole_tenant,
};
use common::*;

/// How often a race is repeated.
const ROUNDS: usize = 10;

/// The rows that one statement of the sweep deletes at most.
const SWEEP_BATCH: u64 = 256;

struct Fixture {
    dir: tempfile::TempDir,
    service: Arc<UserGroupService>,
    harness: Harness,
    tenant: Uuid,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
    let tenant = Uuid::new_v4();
    seed_root(&harness, tenant).await;
    Fixture {
        dir,
        service: groups::service(&harness, mock_enforcer()),
        harness,
        tenant,
    }
}

type Answer = Result<Written<UserGroup>, DomainError>;

fn key(key: &str) -> UserGroupWriteOptions {
    UserGroupWriteOptions::default().with_idempotency_key(key)
}

impl Fixture {
    fn ctx(&self) -> SecurityContext {
        ctx_for(self.tenant)
    }

    async fn create(&self, name: &str, options: UserGroupWriteOptions) -> Answer {
        self.create_as(&self.ctx(), self.tenant, name, options)
            .await
    }

    async fn create_as(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        name: &str,
        options: UserGroupWriteOptions,
    ) -> Answer {
        self.service
            .create(ctx, tenant, CreateUserGroupRequest::new(name), options)
            .await
    }

    async fn rename(
        &self,
        group: &UserGroup,
        name: &str,
        options: UserGroupWriteOptions,
    ) -> Answer {
        let input = UpdateUserGroupRequest::new().with_name(name);
        self.service
            .update(
                &self.ctx(),
                group.tenant_id,
                group.id,
                group.version,
                input,
                options,
            )
            .await
    }

    async fn group(&self, name: &str) -> UserGroup {
        let options = UserGroupWriteOptions::default();
        fresh(self.create(name, options).await.expect("create"))
    }

    async fn child(&self) -> Uuid {
        let child = Uuid::new_v4();
        seed_active_child(&self.harness, child, self.tenant, "child", 1).await;
        child
    }

    async fn stored_groups(&self) -> usize {
        let conn = self.harness.provider.conn().expect("conn");
        user_groups::Entity::find()
            .secure()
            .scope_with(&allow_all())
            .all(&conn)
            .await
            .expect("read groups")
            .len()
    }

    async fn operations(&self) -> Vec<user_group_operations::Model> {
        let conn = self.harness.provider.conn().expect("conn");
        user_group_operations::Entity::find()
            .secure()
            .scope_with(&allow_all())
            .all(&conn)
            .await
            .expect("read operations")
    }

    /// Move the expiry of every stored answer into the past.
    async fn expire_answers(&self) {
        let conn = self.harness.provider.conn().expect("conn");
        user_group_operations::Entity::update_many()
            .col_expr(
                user_group_operations::Column::ExpiresAt,
                Expr::value(OffsetDateTime::now_utc() - Duration::seconds(1)),
            )
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("expire");
    }

    async fn insert_operation(&self, tenant: Uuid, state: i16, expires_at: Option<OffsetDateTime>) {
        let conn = self.harness.provider.conn().expect("conn");
        let row = operation_row(tenant, state, expires_at);
        secure_insert::<user_group_operations::Entity>(row, &allow_all(), &conn)
            .await
            .expect("insert operation");
    }

    async fn events(&self) -> Vec<(String, Option<Uuid>)> {
        committed_events(&self.harness.provider, &self.harness.outbox, self.tenant)
            .await
            .into_iter()
            .map(|event| (event.operation, event.group_id))
            .collect()
    }

    /// Make every insert into `table` fail.
    async fn refuse_inserts(&self, table: &str) {
        let dsn = format!("sqlite://{}", self.dir.path().join("am.db").display());
        let conn = sea_orm::Database::connect(dsn).await.expect("connect");
        conn.execute_unprepared(&format!(
            "CREATE TRIGGER refuse_{table} BEFORE INSERT ON {table} \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;"
        ))
        .await
        .expect("create trigger");
    }

    async fn accept_inserts(&self, table: &str) {
        let dsn = format!("sqlite://{}", self.dir.path().join("am.db").display());
        let conn = sea_orm::Database::connect(dsn).await.expect("connect");
        conn.execute_unprepared(&format!("DROP TRIGGER refuse_{table};"))
            .await
            .expect("drop trigger");
    }
}

fn operation_row(
    tenant: Uuid,
    state: i16,
    expires_at: Option<OffsetDateTime>,
) -> user_group_operations::ActiveModel {
    let now = OffsetDateTime::now_utc();
    user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(tenant),
        group_id: ActiveValue::Set(None),
        target_path: ActiveValue::Set("/path".to_owned()),
        actor_id: ActiveValue::Set(Uuid::nil()),
        actor_type: ActiveValue::Set(None),
        actor_tenant_id: ActiveValue::Set(tenant),
        method: ActiveValue::Set("DELETE".to_owned()),
        replay_key: ActiveValue::Set(None),
        payload_hash: ActiveValue::Set(None),
        state: ActiveValue::Set(state),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(None),
        monitor_id: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(expires_at),
    }
}

#[track_caller]
fn replayed(written: Written<UserGroup>) -> StoredAnswer {
    match written {
        Written::Replayed(answer) => answer,
        Written::Fresh(group) => panic!("expected a replay, got a fresh answer: {group:?}"),
    }
}

#[track_caller]
fn assert_conflict(answer: Answer, expected: &str) {
    let err = answer.expect_err(expected);
    let DomainError::UserGroupConflict { reason, .. } = &err else {
        panic!("expected UserGroupConflict {expected}, got {err:?}");
    };
    assert_eq!(*reason, expected);
}

// ---------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------

/// The switch stops new groups. An answer that a caller has already got, and
/// the refusal of a reused key, do not depend on it.
#[tokio::test]
async fn a_repeated_create_is_answered_while_user_groups_are_off() {
    let f = fixture().await;
    let first = fresh(f.create("Night shift", key("k")).await.expect("create"));
    let off = Fixture {
        service: groups::service_with_switch(&f.harness, mock_enforcer(), false),
        ..f
    };

    let repeated = off.create("Night shift", key("k")).await.expect("replay");
    assert!(matches!(repeated, Written::Replayed(_)), "{repeated:?}");
    assert_eq!(repeated.into_group().expect("group"), first);
    assert_conflict(
        off.create("Day shift", key("k")).await,
        "IDEMPOTENCY_KEY_REUSED",
    );

    off.expire_answers().await;
    for options in [key("k"), key("new"), UserGroupWriteOptions::default()] {
        let err = off.create("Day shift", options).await.expect_err("off");
        assert!(matches!(err, DomainError::UserGroupsDisabled), "{err:?}");
    }
    assert_eq!(off.stored_groups().await, 1);
    assert_eq!(off.operations().await.len(), 1, "nothing was recorded");
}

#[tokio::test]
async fn a_repeated_create_returns_the_first_group_and_leaves_one() {
    let f = fixture().await;

    let first = fresh(f.create("Night shift", key("k")).await.expect("create"));
    // The answer is the first one, whatever happened to the group since.
    f.rename(&first, "Day shift", UserGroupWriteOptions::default())
        .await
        .expect("rename");
    let second = f.create("Night shift", key("k")).await.expect("replay");

    let answer = replayed(second.clone());
    assert_eq!(
        (answer.status, answer.etag.as_deref()),
        (201, Some("\"1\""))
    );
    assert!(
        answer
            .location
            .expect("location")
            .ends_with(&first.id.to_string())
    );
    assert_eq!(second.into_group().expect("group"), first);
    assert_eq!(f.stored_groups().await, 1);
}

#[tokio::test]
async fn a_request_without_a_key_is_never_replayed() {
    let f = fixture().await;
    f.group("Night shift").await;

    let again = f
        .create("Night shift", UserGroupWriteOptions::default())
        .await;

    assert_conflict(again, "GROUP_NAME_TAKEN");
    assert!(f.operations().await.is_empty());
}

#[tokio::test]
async fn a_repeated_rename_answers_although_its_version_is_stale() {
    let f = fixture().await;
    let group = f.group("Night shift").await;

    let first = fresh(
        f.rename(&group, "Day shift", key("k"))
            .await
            .expect("rename"),
    );
    let second = f.rename(&group, "Day shift", key("k")).await;

    let second = second.expect("the first answer");
    assert_eq!(replayed(second.clone()).etag.as_deref(), Some("\"2\""));
    assert_eq!(second.into_group().expect("group"), first);
    // Without the key the same request is stale.
    let unkeyed = f
        .rename(&group, "Day shift", UserGroupWriteOptions::default())
        .await
        .expect_err("version 1 is stale");
    assert!(
        matches!(unkeyed, DomainError::UserGroupPreconditionFailed { .. }),
        "{unkeyed:?}"
    );
}

#[tokio::test]
async fn a_rename_that_changed_nothing_is_replayed_too() {
    let f = fixture().await;
    let group = f.group("Night shift").await;

    let first = fresh(f.rename(&group, "Night shift", key("k")).await.expect("ok"));
    f.rename(&group, "Day shift", UserGroupWriteOptions::default())
        .await
        .expect("rename");
    let second = f.rename(&group, "Night shift", key("k")).await.expect("ok");

    assert_eq!(first, group);
    assert!(matches!(second, Written::Replayed(_)), "{second:?}");
    assert_eq!(second.into_group().expect("group"), group);
}

#[tokio::test]
async fn a_key_is_refused_for_another_payload() {
    let f = fixture().await;
    let group = fresh(f.create("Night shift", key("k")).await.expect("create"));
    let renamed = fresh(
        f.rename(&group, "Day shift", key("k"))
            .await
            .expect("rename"),
    );

    // The refusal comes before every check of the change: the name is taken
    // and the version is current.
    assert_conflict(
        f.create("Day shift", key("k")).await,
        "IDEMPOTENCY_KEY_REUSED",
    );
    assert_conflict(
        f.rename(&renamed, "Day shift", key("k")).await,
        "IDEMPOTENCY_KEY_REUSED",
    );
    assert_eq!(f.stored_groups().await, 1);
}

#[tokio::test]
async fn a_refused_create_stores_nothing_and_its_retry_runs() {
    let f = fixture().await;
    let holder = f.group("Night shift").await;

    assert_conflict(f.create("Night shift", key("k")).await, "GROUP_NAME_TAKEN");
    assert!(f.operations().await.is_empty());
    f.rename(&holder, "Day shift", UserGroupWriteOptions::default())
        .await
        .expect("rename");

    let retry = fresh(f.create("Night shift", key("k")).await.expect("retry"));

    assert_eq!(retry.name, "Night shift");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_creates_with_one_key_create_one_group() {
    let f = Arc::new(fixture().await);

    for round in 0..ROUNDS {
        let start = Arc::new(Barrier::new(2));
        let creates = [(); 2].map(|()| {
            let (f, start) = (Arc::clone(&f), Arc::clone(&start));
            tokio::spawn(async move {
                start.wait().await;
                f.create(&format!("Group {round}"), key(&format!("k{round}")))
                    .await
            })
        });
        let mut ids = Vec::new();
        let mut replays = 0;
        for task in creates {
            let written = task.await.expect("join").expect("both get an answer");
            replays += usize::from(matches!(written, Written::Replayed(_)));
            ids.push(written.into_group().expect("group").id);
        }

        assert_eq!((ids[0], replays), (ids[1], 1), "round {round}");
        assert_eq!(f.stored_groups().await, round + 1);
    }
}

#[tokio::test]
async fn an_answer_counts_for_24_hours() {
    let f = fixture().await;
    let first = fresh(f.create("Night shift", key("k")).await.expect("create"));
    let [stored] = f.operations().await.try_into().expect("one row");
    assert_eq!(
        stored.expires_at.expect("an expiry") - stored.created_at,
        Duration::hours(24)
    );

    f.expire_answers().await;

    // The key is free again, for another payload too.
    let next = fresh(f.create("Day shift", key("k")).await.expect("create"));
    assert_ne!(next.id, first.id);
    let again = f.create("Day shift", key("k")).await.expect("replay");
    assert!(matches!(again, Written::Replayed(_)), "{again:?}");
    assert_eq!(again.into_group().expect("group"), next);
    assert_eq!(f.operations().await.len(), 1);
}

#[tokio::test]
async fn a_key_belongs_to_one_caller() {
    let f = fixture().await;
    let child = f.child().await;
    let someone = Uuid::from_u128(0xCAFE);
    let callers = [
        ctx_for_with_subject(f.tenant, someone),
        // Another person of the same home tenant.
        ctx_for_with_subject(f.tenant, Uuid::from_u128(0xBEEF)),
        // The same id in another home tenant is another person.
        ctx_for_with_subject(child, someone),
    ];

    for (n, caller) in callers.iter().enumerate() {
        let name = format!("Group {n}");
        let first = f.create_as(caller, child, &name, key("k")).await;
        let first = fresh(first.expect("the key is new for this caller"));
        let second = f.create_as(caller, child, &name, key("k")).await;
        let second = second.expect("replay");
        assert!(matches!(second, Written::Replayed(_)), "caller {n}");
        assert_eq!(second.into_group().expect("group").id, first.id);
    }
    assert_eq!(f.stored_groups().await, callers.len());
}

#[tokio::test]
async fn a_key_belongs_to_one_operation_and_target() {
    let f = fixture().await;
    let child = f.child().await;
    let one = fresh(f.create("One", key("k")).await.expect("create"));
    let two = f.group("Two").await;
    let foreign = f.create_as(&f.ctx(), child, "One", key("k")).await;
    fresh(foreign.expect("another tenant"));
    // No operation of this feature shares its path with another one. The
    // deletion of a group will share it with the rename.
    let conn = f.harness.provider.conn().expect("conn");
    let deletion = user_group_operations::ActiveModel {
        target_path: ActiveValue::Set(group_path(f.tenant, one.id)),
        actor_id: ActiveValue::Set(f.ctx().subject_id()),
        replay_key: ActiveValue::Set(Some("k".to_owned())),
        payload_hash: ActiveValue::Set(Some(vec![0; 32])),
        ..operation_row(f.tenant, 0, None)
    };
    secure_insert::<user_group_operations::Entity>(deletion, &allow_all(), &conn)
        .await
        .expect("insert operation");

    for (group, name) in [(one, "Three"), (two, "Four")] {
        let renamed = f.rename(&group, name, key("k")).await;
        assert_eq!(fresh(renamed.expect("a new request")).name, name);
    }
    assert_eq!(f.operations().await.len(), 5);
}

/// The scope of a caller can be checked against an operation as against the
/// group itself, also when the group is gone.
#[tokio::test]
async fn an_operation_names_the_group_it_is_about() {
    let f = fixture().await;
    let created = fresh(f.create("Night shift", key("c")).await.expect("create"));
    fresh(
        f.rename(&created, "Day shift", key("r"))
            .await
            .expect("rename"),
    );
    let other = fresh(f.create("Late shift", key("o")).await.expect("create"));

    for (group, methods) in [
        (&created, ["PATCH", "POST"].as_slice()),
        (&other, &["POST"]),
    ] {
        let conn = f.harness.provider.conn().expect("conn");
        let mut found: Vec<_> = user_group_operations::Entity::find()
            .secure()
            .scope_with(&AccessScope::for_resource(group.id))
            .all(&conn)
            .await
            .expect("read operations")
            .into_iter()
            .map(|row| (row.method, row.group_id))
            .collect();
        found.sort_unstable();
        let expected: Vec<_> = methods
            .iter()
            .map(|method| ((*method).to_owned(), Some(group.id)))
            .collect();
        assert_eq!(found, expected);
    }
}

/// No create and no rename leaves an unfinished row today, but the table has
/// them. Such a row has no answer to give, and that is not a broken row.
#[tokio::test]
async fn a_repeated_request_whose_first_run_is_not_finished_is_a_conflict() {
    const UNFINISHED: i16 = 0;
    let f = fixture().await;
    fresh(f.create("Night shift", key("k")).await.expect("create"));
    let conn = f.harness.provider.conn().expect("conn");
    user_group_operations::Entity::update_many()
        .col_expr(
            user_group_operations::Column::State,
            Expr::value(UNFINISHED),
        )
        .col_expr(
            user_group_operations::Column::Response,
            Expr::value(Option::<serde_json::Value>::None),
        )
        .col_expr(
            user_group_operations::Column::ExpiresAt,
            Expr::value(Option::<OffsetDateTime>::None),
        )
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("reopen the operation");

    let err = f.create("Night shift", key("k")).await;

    let err = err.expect_err("there is no answer yet");
    assert!(matches!(err, DomainError::Aborted { .. }), "{err:?}");
    // Another payload is refused first, finished or not.
    assert_conflict(
        f.create("Day shift", key("k")).await,
        "IDEMPOTENCY_KEY_REUSED",
    );
    assert_eq!(f.stored_groups().await, 1);
    assert_eq!(f.operations().await.len(), 1);
}

/// A replay passes the same gates as the first request.
#[tokio::test]
async fn a_replay_needs_the_permission_and_a_visible_active_tenant() {
    let f = fixture().await;
    let child = f.child().await;
    let repeat = |service: Arc<UserGroupService>, ctx: SecurityContext| async move {
        let input = CreateUserGroupRequest::new("Night shift");
        service.create(&ctx, child, input, key("k")).await
    };
    fresh(
        repeat(Arc::clone(&f.service), f.ctx())
            .await
            .expect("create"),
    );

    let read_only = groups::service(&f.harness, enforcer_allowing(&["read", "update"]));
    let denied = repeat(read_only, f.ctx()).await.expect_err("no permission");
    assert!(
        matches!(denied, DomainError::CrossTenantDenied { .. }),
        "{denied:?}"
    );

    let conn = f.harness.provider.conn().expect("conn");
    tenants::Entity::update_many()
        .col_expr(tenants::Column::Status, Expr::value(SUSPENDED))
        .filter(tenants::Column::Id.eq(child))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("suspend");
    let inactive = repeat(Arc::clone(&f.service), f.ctx())
        .await
        .expect_err("the tenant is suspended");
    assert!(
        matches!(inactive, DomainError::Validation { .. }),
        "{inactive:?}"
    );
}

/// The replay comes before the group is read. So the caller still gets the
/// answer to a request of their own when the grant has moved to another group,
/// and when the group is gone. A new request gets neither.
#[tokio::test]
async fn a_repeated_rename_answers_after_the_grant_moved_and_after_the_group_is_gone() {
    let f = fixture().await;
    let group = f.group("Night shift").await;
    let other = f.group("Late shift").await;
    let granted = |group: Uuid| {
        let policy = Granted::enforcer(vec![one_group(f.tenant, group)]);
        groups::service(&f.harness, policy)
    };
    let rename = |service: Arc<UserGroupService>, options: UserGroupWriteOptions| {
        let input = UpdateUserGroupRequest::new().with_name("Day shift");
        let (ctx, tenant, group) = (f.ctx(), f.tenant, group.id);
        async move { service.update(&ctx, tenant, group, 1, input, options).await }
    };
    let assert_missing = |answer: Answer| {
        let err = answer.expect_err("the caller cannot see the group");
        assert!(
            matches!(err, DomainError::UserGroupNotFound { .. }),
            "{err:?}"
        );
    };
    let first = rename(granted(group.id), key("k")).await;
    let first = StoredAnswer::changed(&fresh(first.expect("rename"))).expect("answer");

    let moved = rename(granted(other.id), key("k")).await;
    assert_eq!(replayed(moved.expect("their own answer")), first);
    assert_missing(rename(granted(other.id), key("new")).await);

    let conn = f.harness.provider.conn().expect("conn");
    user_groups::Entity::delete_many()
        .filter(user_groups::Column::Id.eq(group.id))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("delete the group");
    let gone = rename(granted(group.id), key("k")).await;
    assert_eq!(replayed(gone.expect("their own answer")), first);
    assert_missing(rename(granted(group.id), key("new")).await);
}

/// The tenant is checked before the replay. A caller who can no longer see it
/// gets no answer from it, not even their own.
#[tokio::test]
async fn a_hidden_tenant_replays_nothing() {
    let f = fixture().await;
    let child = f.child().await;
    let create = |service: Arc<UserGroupService>| {
        let ctx = f.ctx();
        async move {
            let input = CreateUserGroupRequest::new("Night shift");
            service.create(&ctx, child, input, key("k")).await
        }
    };
    let rename = |service: Arc<UserGroupService>, group: Uuid| {
        let ctx = f.ctx();
        async move {
            let input = UpdateUserGroupRequest::new().with_name("Day shift");
            service.update(&ctx, child, group, 1, input, key("k")).await
        }
    };
    let visible = Granted::enforcer(vec![whole_tenant(child)]);
    let visible = groups::service(&f.harness, visible);
    let group = fresh(create(Arc::clone(&visible)).await.expect("create")).id;
    fresh(rename(Arc::clone(&visible), group).await.expect("rename"));
    replayed(create(Arc::clone(&visible)).await.expect("replay"));
    replayed(rename(visible, group).await.expect("replay"));

    let hidden = Granted::enforcer(vec![whole_tenant(f.tenant)]);
    let hidden = groups::service(&f.harness, hidden);
    for answer in [
        create(Arc::clone(&hidden)).await,
        rename(hidden, group).await,
    ] {
        let err = answer.expect_err("the tenant is hidden");
        let DomainError::NotFound { resource, .. } = &err else {
            panic!("expected NotFound, got {err:?}");
        };
        assert_eq!(resource, &child.to_string());
    }
}

// ---------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------

#[tokio::test]
async fn each_committed_change_leaves_one_event_and_nothing_else_does() {
    let f = fixture().await;

    let created = fresh(f.create("Night shift", key("c")).await.expect("create"));
    let renamed = fresh(
        f.rename(&created, "Day shift", key("r"))
            .await
            .expect("rename"),
    );
    // Replayed, unchanged, refused.
    f.create("Night shift", key("c")).await.expect("replay");
    f.rename(&created, "Day shift", key("r"))
        .await
        .expect("replay");
    let unkeyed = UserGroupWriteOptions::default;
    f.rename(&renamed, "Day shift", unkeyed())
        .await
        .expect("nothing to change");
    f.create("Day shift", unkeyed()).await.expect_err("taken");
    f.rename(&created, "Late", unkeyed())
        .await
        .expect_err("stale");

    assert_eq!(
        f.events().await,
        [
            ("user_group_create".to_owned(), Some(created.id)),
            ("user_group_update".to_owned(), Some(created.id)),
        ]
    );
}

/// The change, its event and its answer are one transaction: when one of them
/// cannot be stored, none of them is.
#[tokio::test]
async fn a_rolled_back_change_leaves_neither_an_event_nor_an_answer() {
    let f = fixture().await;

    for table in ["user_group_operations", "am_user_groups_outbox_incoming"] {
        f.refuse_inserts(table).await;
        let err = f.create("Night shift", key("k")).await;
        let err = err.expect_err("the test refuses the insert");
        assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
        f.accept_inserts(table).await;

        assert_eq!(f.stored_groups().await, 0, "{table}");
        assert!(f.operations().await.is_empty(), "{table}");
    }
    assert_eq!(f.events().await, []);
}

#[tokio::test]
async fn an_event_carries_the_caller_apart_from_the_tenant_and_no_name() {
    let f = fixture().await;
    let child = f.child().await;
    let caller = SecurityContext::builder()
        .subject_id(Uuid::from_u128(0xCAFE))
        .subject_type("user")
        .subject_tenant_id(f.tenant)
        .build()
        .expect("ctx");

    let create = f.create_as(&caller, child, "Night shift", key("k"));
    let group = toolkit::api::with_request_id(Some("req-42".to_owned()), create).await;
    let group = fresh(group.expect("create"));

    let harness = &f.harness;
    let events = committed_events(&harness.provider, &harness.outbox, child).await;
    let [event] = events.as_slice() else {
        panic!("expected one event, got {events:?}");
    };
    let actor = event.actor.as_ref().expect("a caller");
    assert_eq!(actor.subject_id, caller.subject_id());
    assert_eq!(actor.subject_type.as_deref(), Some("user"));
    assert_eq!(actor.subject_tenant_id, f.tenant);
    assert_eq!((event.tenant_id, event.group_id), (child, Some(group.id)));
    assert_eq!((event.outcome.as_str(), &event.reason), ("ok", &None));
    assert_eq!(event.correlation_id.as_deref(), Some("req-42"));
    assert!(!format!("{event:?}").contains("Night shift"));
}

/// The commit wakes the outbox. A row that nobody announces would wait for
/// the reconciler, which looks once a minute.
#[tokio::test]
async fn an_event_is_delivered_right_after_the_commit() {
    let f = fixture().await;
    let mut collector = EventCollector::start(f.harness.provider.db()).await;
    let harness = Harness {
        repo: Arc::clone(&f.harness.repo),
        provider: Arc::clone(&f.harness.provider),
        outbox: Arc::clone(collector.pipeline.outbox()),
    };
    collector.pipeline.first_reconcile_pass().await;

    let created = groups::service(&harness, mock_enforcer())
        .create(
            &f.ctx(),
            f.tenant,
            CreateUserGroupRequest::new("Night shift"),
            UserGroupWriteOptions::default(),
        )
        .await
        .map(fresh)
        .expect("create");

    assert_eq!(collector.next().await.group_id, Some(created.id));
    collector.pipeline.stop().await;
}

/// A write to a tenant reads the tenant first. `SQLite` lets such a
/// transaction wait for another writer, here the outbox, only when it begins
/// as an immediate one. The shipped configurations set that mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tenant_writes_succeed_beside_a_running_outbox() {
    const TENANTS: usize = 4;
    const WRITES: usize = 25;
    let dir = tempfile::tempdir().expect("temp dir");
    let mut harness = setup_sqlite_file_immediate(&dir).await.expect("setup");
    let mut collector = EventCollector::start(harness.provider.db()).await;
    harness.outbox = Arc::clone(collector.pipeline.outbox());
    let root = Uuid::new_v4();
    seed_root(&harness, root).await;
    let service = groups::service(&harness, mock_enforcer());

    let mut writers = tokio::task::JoinSet::new();
    for tenant in 0..TENANTS {
        let child = Uuid::new_v4();
        seed_active_child(&harness, child, root, &format!("child {tenant}"), 1).await;
        let tenants = Arc::clone(&harness.repo);
        writers.spawn(async move {
            for write in 0..WRITES {
                let name = format!("tenant {tenant} name {write}");
                let patch = UpdateTenantRequest::new().with_name(name);
                tenants
                    .update_tenant_mutable(&allow_all(), child, &patch)
                    .await
                    .expect("the tenant write waits for its turn");
            }
        });
        let service = Arc::clone(&service);
        writers.spawn(async move {
            for write in 0..WRITES {
                let input = CreateUserGroupRequest::new(format!("Group {write}"));
                let options = UserGroupWriteOptions::default();
                service
                    .create(&ctx_for(root), child, input, options)
                    .await
                    .expect("the group write waits for its turn");
            }
        });
    }
    while let Some(writer) = writers.join_next().await {
        writer.expect("every write succeeds");
    }

    for _ in 0..TENANTS * WRITES {
        collector.next().await;
    }
    collector.pipeline.stop().await;
}

// ---------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_sweep_deletes_expired_rows_and_keeps_unfinished_ones() {
    const UNFINISHED: i16 = 0;
    const COMPLETED: i16 = 1;
    let f = fixture().await;
    let now = OffsetDateTime::now_utc();
    let past = now - Duration::hours(1);
    f.insert_operation(f.tenant, UNFINISHED, None).await;
    f.insert_operation(f.tenant, COMPLETED, Some(now + Duration::hours(1)))
        .await;
    f.insert_operation(f.tenant, COMPLETED, Some(past)).await;

    let deleted = f.service.delete_expired_operations().await.expect("sweep");

    assert_eq!(deleted, 1);
    let mut left: Vec<_> = f
        .operations()
        .await
        .into_iter()
        .map(|row| (row.state, row.expires_at.is_some()))
        .collect();
    left.sort_unstable();
    assert_eq!(left, [(UNFINISHED, false), (COMPLETED, true)]);
}

#[tokio::test]
async fn one_sweep_deletes_more_than_one_batch() {
    let f = fixture().await;
    let past = OffsetDateTime::now_utc() - Duration::hours(1);
    for _ in 0..=SWEEP_BATCH {
        f.insert_operation(f.tenant, 1, Some(past)).await;
    }

    let deleted = f.service.delete_expired_operations().await.expect("sweep");

    assert_eq!(deleted, SWEEP_BATCH + 1);
    assert!(f.operations().await.is_empty());
}

#[tokio::test]
async fn hard_deletion_removes_the_operations_of_the_tenant_only() {
    let f = fixture().await;
    let child = f.child().await;
    for tenant in [child, f.tenant] {
        f.insert_operation(tenant, 1, Some(OffsetDateTime::now_utc()))
            .await;
        f.insert_operation(tenant, 0, None).await;
    }
    f.harness
        .repo
        .schedule_deletion(
            &AccessScope::allow_all(),
            child,
            Uuid::nil(),
            OffsetDateTime::now_utc(),
            None,
        )
        .await
        .expect("soft delete");
    let worker = Uuid::new_v4();
    stamp_retention_claim(
        &f.harness.provider,
        child,
        worker,
        OffsetDateTime::now_utc(),
    )
    .await
    .expect("claim");

    let outcome = f
        .harness
        .repo
        .hard_delete_one(&allow_all(), child, worker, false)
        .await
        .expect("hard delete");

    assert_eq!(outcome, HardDeleteOutcome::Cleaned);
    let left = f.operations().await;
    assert_eq!(left.len(), 2);
    assert!(left.iter().all(|row| row.tenant_id == f.tenant), "{left:?}");
}
