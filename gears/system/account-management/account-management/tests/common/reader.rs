//! The reader for authorization: the scenarios that run on `SQLite` and on
//! Postgres, with [`Members`] as the deployment.

use std::sync::Arc;
use std::time::{Duration, Instant};

use account_management::domain::user_group::grants::GrantMode::Disabled;
use account_management::domain::user_group::grants::StoredGrantMode;
use account_management::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use account_management::infra::storage::repo_impl::AmDbProvider;
use identity_resolver_sdk::{PlatformUserGroupReadApi, TenantId, UserGroupId, UserId, UserRef};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use super::Harness;
use super::driver_log::logged;
use super::grant_authority::{reader, start_beside, start_unless};
use super::groups::insert_groups;
use super::membership::{Members, Settings, assert_fresh};

/// Long enough for every read that ends at all.
const NEVER_REACHED: Duration = Duration::from_secs(30);

// ── The questions ────────────────────────────────────────────────────

pub async fn groups_of(
    reader: &dyn PlatformUserGroupReadApi,
    tenant: Uuid,
    user: Uuid,
) -> Result<Vec<Uuid>, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    let user = UserRef::new(TenantId(tenant), UserId(user));
    let groups = reader.get_direct_group_ids(&ctx, user).await?;
    Ok(groups.into_iter().map(|group| group.0).collect())
}

pub async fn can_get_a_role(
    reader: &dyn PlatformUserGroupReadApi,
    tenant: Uuid,
    group: Uuid,
) -> Result<bool, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    reader
        .validate_group_principal(&ctx, TenantId(tenant), UserGroupId(group))
        .await
}

#[track_caller]
fn assert_no_answer<T: std::fmt::Debug>(answer: Result<T, CanonicalError>) {
    let err = answer.expect_err("no answer");
    assert_eq!(err.status_code(), 503, "{err:?}");
}

impl Members {
    /// The reader of this process.
    pub fn reader(&self) -> Arc<dyn PlatformUserGroupReadApi> {
        reader(&self.harness.provider, &self.grants, NEVER_REACHED)
    }

    /// The groups of a user of the root tenant.
    async fn groups_of(&self, user: Uuid) -> Vec<Uuid> {
        let groups = groups_of(&*self.reader(), self.tenant, user).await;
        groups.expect("the groups")
    }

    /// Whether a group of the root tenant can get a role.
    async fn can_get_a_role(&self, group: Uuid) -> Result<bool, CanonicalError> {
        can_get_a_role(&*self.reader(), self.tenant, group).await
    }
}

// ── The scenarios ────────────────────────────────────────────────────

/// One test per scenario, as [`membership_scenarios`].
macro_rules! reader_scenarios {
    ($setup:path) => {
        reader_scenarios! { $setup =>
            any_number_of_groups_takes_one_statement
            one_group_above_the_ceiling_is_an_error
            a_group_that_is_being_deleted_still_counts_and_gets_no_role
            the_same_user_id_in_another_tenant_is_another_user
            without_group_grants_the_links_still_count
            another_stored_mode_gives_no_answer_about_a_group
            no_group_gets_a_role_during_the_switch
            a_cancelled_switch_gives_the_answers_back
            a_read_inside_a_transaction_is_an_error
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::reader::$scenario(harness).await;
            }
        )+
    };
}

pub async fn any_number_of_groups_takes_one_statement(harness: Harness) {
    let m = Members::new(harness).await;
    let reader = m.reader();
    let most = usize::try_from(MAX_GROUPS_PER_USER).expect("a small number");
    for groups in [0, 3, 25, 26, 100, most] {
        let (user, other) = (Uuid::new_v4(), Uuid::new_v4());
        let provider = &m.harness.provider;
        let expected = insert_groups(provider, m.tenant, groups, &[user, other]).await;
        m.link(m.tenant, m.group().await, other).await;

        let (read, log) = logged(groups_of(&*reader, m.tenant, user)).await;

        assert!(read.expect("the groups") == expected, "{groups} groups");
        assert_eq!(log.statements().len(), 1, "{groups} groups: {log:?}");
        assert!(!log.contains(&user.to_string()), "{log:?}");
    }
}

/// It cannot happen through AM. Whoever got the first 10,000 would not know that
/// something is missing.
pub async fn one_group_above_the_ceiling_is_an_error(harness: Harness) {
    let m = Members::new(harness).await;
    let above = usize::try_from(MAX_GROUPS_PER_USER).expect("a small number") + 1;
    let (user, other) = (Uuid::new_v4(), Uuid::new_v4());
    insert_groups(&m.harness.provider, m.tenant, above, &[user]).await;
    let group = m.group().await;
    m.link(m.tenant, group, other).await;

    let (read, log) = logged(groups_of(&*m.reader(), m.tenant, user)).await;

    let err = read.expect_err("no shortened set");
    assert_eq!(err.status_code(), 500);
    assert_eq!(log.statements().len(), 1, "{log:?}");
    let [line] = log.errors()[..] else {
        panic!("one error, got {log:?}");
    };
    assert!(line.contains(&m.tenant.to_string()), "{line}");
    for text in [format!("{err:?}"), format!("{log:?}")] {
        assert!(!text.contains(&user.to_string()), "{text}");
    }
    assert_eq!(m.groups_of(other).await, [group]);
}

pub async fn a_group_that_is_being_deleted_still_counts_and_gets_no_role(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let (answer, log) = logged(m.can_get_a_role(group)).await;
    assert!(answer.expect("an answer"));
    assert_eq!(log.statements().len(), 1, "{log:?}");

    m.start_group_deletion(group).await;

    assert!(!m.can_get_a_role(group).await.expect("an answer"));
    assert_eq!(m.groups_of(user).await, [group]);
    assert_fresh(m.remove(group, user).await);
    assert!(m.groups_of(user).await.is_empty());
}

pub async fn the_same_user_id_in_another_tenant_is_another_user(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, foreign) = (m.group().await, m.group_in(m.child).await);
    let user = Uuid::new_v4();
    m.link(m.tenant, group, user).await;
    m.link(m.child, foreign, user).await;
    let reader = m.reader();

    for (tenant, own, other) in [(m.tenant, group, foreign), (m.child, foreign, group)] {
        let groups = groups_of(&*reader, tenant, user).await;
        assert_eq!(groups.expect("the groups"), [own]);
        for (asked, expected) in [(own, true), (other, false), (Uuid::new_v4(), false)] {
            let answer = can_get_a_role(&*reader, tenant, asked).await;
            assert_eq!(answer.expect("an answer"), expected);
        }
    }
}

pub async fn without_group_grants_the_links_still_count(harness: Harness) {
    let settings = Settings {
        mode: Disabled,
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, deleting, user) = (m.group().await, m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    m.link(m.tenant, deleting, user).await;
    m.start_group_deletion(deleting).await;

    for group in [group, deleting, Uuid::new_v4()] {
        assert!(!m.can_get_a_role(group).await.expect("an answer"));
    }
    let expected = super::sorted(vec![group, deleting]);
    assert_eq!(m.groups_of(user).await, expected);
}

pub async fn another_stored_mode_gives_no_answer_about_a_group(harness: Harness) {
    use StoredGrantMode::{Closing, Disabled as Off, Required};
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);

    let without_grants = m.restarted(Disabled).await;
    for (process, others) in [(&m, [Closing, Off]), (&without_grants, [Closing, Required])] {
        for stored in others {
            m.store_mode(stored).await;
            assert_no_answer(process.can_get_a_role(group).await);
            assert_no_answer(process.can_get_a_role(Uuid::new_v4()).await);
            assert_eq!(process.groups_of(user).await, [group], "{stored:?}");
        }
    }
    m.delete_mode().await;
    for process in [&m, &without_grants] {
        assert_no_answer(process.can_get_a_role(group).await);
        assert_eq!(process.groups_of(user).await, [group], "no mode");
    }
}

/// The proof that no group has an assignment relies on it: from the first
/// question to the guard on, no process of AM says yes.
pub async fn no_group_gets_a_role_during_the_switch(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    assert!(m.can_get_a_role(group).await.expect("an answer"));
    let (saw, seen) = oneshot::channel();
    let old = m.clone();
    m.authority.during_check(async move {
        let answer = old.can_get_a_role(group).await;
        saw.send(answer).expect("the test waits for it");
    });

    let started = start_beside(&m.authority, &m.harness.provider, Disabled).await;

    let new = Members {
        grants: started.expect("start"),
        ..m.clone()
    };
    assert_no_answer(seen.await.expect("the guard was asked"));
    assert_no_answer(m.can_get_a_role(group).await);
    assert!(!new.can_get_a_role(group).await.expect("an answer"));
}

pub async fn a_cancelled_switch_gives_the_answers_back(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    m.authority.during_check(async move {
        stop.cancel();
        std::future::pending::<()>().await;
    });

    let started = start_unless(&cancel, &m.authority, &m.harness.provider, Disabled).await;

    assert!(started.is_err());
    assert!(m.can_get_a_role(group).await.expect("an answer"));
}

/// A second connection for the same task can wait forever for the first one, so
/// the database layer gives none. The caller must not take that for an empty
/// set.
pub async fn a_read_inside_a_transaction_is_an_error(harness: Harness) {
    let m = Members::new(harness).await;
    let (reader, tenant, group) = (m.reader(), m.tenant, m.group().await);
    let inside = m.harness.provider.transaction(move |_| {
        Box::pin(async move {
            let groups = groups_of(&*reader, tenant, Uuid::new_v4()).await;
            let answer = can_get_a_role(&*reader, tenant, group).await;
            Ok((groups, answer))
        })
    });

    let (groups, answer) = inside.await.expect("the transaction");

    let groups = groups.expect_err("no empty set").status_code();
    let answer = answer.expect_err("no refusal").status_code();
    assert_eq!((groups, answer), (500, 500));
}

// ── A database that gives no answer ──────────────────────────────────

/// `without_tables` is a pool to an empty database. The driver reports a missing
/// table as it reports a connection that is lost during a statement.
pub async fn a_statement_without_an_answer_is_unavailable(
    harness: Harness,
    without_tables: Arc<AmDbProvider>,
) {
    let m = Members::new(harness).await;
    let reader = reader(&without_tables, &m.grants, NEVER_REACHED);
    let both = async {
        let groups = groups_of(&*reader, m.tenant, m.user()).await;
        (groups, can_get_a_role(&*reader, m.tenant, m.user()).await)
    };

    let ((groups, answer), log) = logged(both).await;

    for text in ["no such table", "does not exist"] {
        assert!(!format!("{groups:?} {answer:?}").contains(text));
        assert!(!log.contains(text), "{log:?}");
    }
    assert_no_answer(groups);
    assert_no_answer(answer);
}

// ── More than one pool, and a pool without a free connection ─────────

/// Another replica has confirmed a removal. `elsewhere` is its database pool.
pub async fn a_confirmed_removal_is_seen_through_another_pool(
    harness: Harness,
    elsewhere: Arc<AmDbProvider>,
) {
    let m = Members::new(harness).await;
    let reader = reader(&elsewhere, &m.grants, NEVER_REACHED);
    let (kept, removed, user) = (m.group().await, m.group().await, m.user());
    for group in [kept, removed] {
        assert_fresh(m.add(group, user).await);
    }
    let before = groups_of(&*reader, m.tenant, user).await;
    assert_eq!(before.expect("groups"), super::sorted(vec![kept, removed]));

    assert_fresh(m.remove(removed, user).await);

    let after = groups_of(&*reader, m.tenant, user).await;
    assert_eq!(after.expect("groups"), [kept]);
}

/// Take a connection of the pool until the returned sender is used or dropped.
async fn take_connection(provider: &Arc<AmDbProvider>) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let (taken, is_taken) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let provider = Arc::clone(provider);
    let holder = tokio::spawn(async move {
        let held = provider.transaction(move |_| {
            Box::pin(async move {
                taken.send(()).expect("somebody waits");
                released.await.ok();
                Ok(())
            })
        });
        held.await.expect("a transaction");
    });
    is_taken.await.expect("a connection");
    (release, holder)
}

/// `pool` is another pool to the database of `harness`, with these connections,
/// or the same one.
pub async fn a_read_without_a_free_connection_ends_in_time(
    harness: Harness,
    pool: Arc<AmDbProvider>,
    connections: usize,
) {
    const LIMIT: Duration = Duration::from_millis(200);
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let mut taken = Vec::new();
    for _ in 0..connections {
        taken.push(take_connection(&pool).await);
    }
    let quick = reader(&pool, &m.grants, LIMIT);

    let begin = Instant::now();
    assert_no_answer(groups_of(&*quick, m.tenant, user).await);
    assert_no_answer(can_get_a_role(&*quick, m.tenant, group).await);
    assert!(begin.elapsed() >= 2 * LIMIT);
    assert!(begin.elapsed() < Duration::from_secs(10), "not the pool's");

    // The caller goes away while the reader waits for a connection.
    let patient = reader(&pool, &m.grants, NEVER_REACHED);
    for _ in 0..connections {
        let waits = groups_of(&*patient, m.tenant, user);
        let gone = tokio::time::timeout(LIMIT / 4, waits).await;
        assert!(gone.is_err(), "it waits");
    }

    for (release, holder) in taken {
        release.send(()).expect("the holder waits");
        holder.await.expect("join");
    }
    // Every connection is free again, so as many reads as there are can run.
    let mut again = Vec::new();
    for _ in 0..connections {
        again.push(take_connection(&pool).await);
    }
    drop(again.pop());
    let groups = groups_of(&*patient, m.tenant, user).await;
    assert_eq!(groups.expect("the groups"), [group]);
}
