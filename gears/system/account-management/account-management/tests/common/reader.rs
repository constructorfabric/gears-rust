//! Complete facts about user groups for authorization: the scenarios that run on
//! `SQLite` and on Postgres, with [`Members`] as the deployment. Every question
//! goes through the real Identity Resolver to the plugin of AM.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use account_management::domain::user_group::grants::GrantMode::{self, Disabled};
use account_management::domain::user_group::grants::StoredGrantMode;
use account_management::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use account_management::domain::user_group::model::UserGroupState as StoredState;
use account_management::infra::storage::repo_impl::AmDbProvider;
use identity_resolver_sdk::UserGroupState::{self, Absent, Active, Deleting};
use identity_resolver_sdk::testing::TestGroup;
use identity_resolver_sdk::testing::conformance::{self, Source};
use identity_resolver_sdk::{IdentityResolverApi, IdentityResolverPluginBackend};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::DbError;
use uuid::Uuid;

use super::driver_log::logged;
use super::grant_authority::{TestGrantAuthority, start_beside, start_unless};
use super::groups::{StoredGroup, insert_groups, insert_stored_groups};
use super::membership::{Members, Settings, assert_fresh};
use super::resolver::{facts_plugin, groups_of, resolver, state_of};
use super::{Harness, seed_active_child, seed_root};

/// Long enough for every read that ends at all.
const NEVER_REACHED: Duration = Duration::from_secs(30);

// ── The questions ────────────────────────────────────────────────────

#[track_caller]
fn assert_no_answer<T: std::fmt::Debug>(answer: Result<T, CanonicalError>) {
    let err = answer.expect_err("no answer");
    assert_eq!(err.status_code(), 503, "{err:?}");
}

impl Members {
    /// The Identity Resolver in this process.
    pub async fn resolver(&self) -> Arc<dyn IdentityResolverApi> {
        resolver(&self.harness.provider, &self.grants, NEVER_REACHED).await
    }

    /// The groups of a user of the root tenant.
    async fn groups_of(&self, user: Uuid) -> Vec<Uuid> {
        let groups = groups_of(&*self.resolver().await, self.tenant, user).await;
        groups.expect("the groups")
    }

    /// The state of a group of the root tenant, and whether it is
    /// `role_assignable`.
    async fn facts_of(&self, group: Uuid) -> Result<(UserGroupState, bool), CanonicalError> {
        state_of(&*self.resolver().await, self.tenant, group).await
    }
}

// ── The suite of the contract ────────────────────────────────────────

/// The suite for a deployment with this grant mode. `database` gives an empty
/// database each time. The mark of AM is the grant mode, so it is the same for
/// every group and does not come from the groups of the suite.
pub async fn the_plugin_passes_the_suite<F>(mode: GrantMode, database: F)
where
    F: AsyncFn(usize) -> Harness,
{
    let source = Source::new().with_visible_deletion();
    let source = match mode {
        GrantMode::Required => source.with_role_mark_for_every_group(),
        GrantMode::Disabled => source,
    };
    let databases = AtomicUsize::new(0);
    conformance::run(source, |groups| async {
        let harness = database(databases.fetch_add(1, Ordering::SeqCst)).await;
        plugin_with(&harness, mode, groups).await
    })
    .await;
}

/// The plugin of a process whose database has exactly these groups.
async fn plugin_with(
    harness: &Harness,
    mode: GrantMode,
    groups: Vec<TestGroup>,
) -> Arc<dyn IdentityResolverPluginBackend> {
    // Before there are groups. Later a start would ask the authority about them.
    let authority = TestGrantAuthority::without_am();
    let grants = start_beside(&authority, &harness.provider, mode).await;
    let mut tenants: Vec<_> = groups.iter().map(|group| group.tenant_id.0).collect();
    tenants.sort_unstable();
    tenants.dedup();
    if let Some((root, children)) = tenants.split_first() {
        seed_root(harness, *root).await;
        for child in children {
            seed_active_child(harness, *child, *root, &child.to_string(), 1).await;
        }
    }
    let groups = groups.into_iter().map(|group| StoredGroup {
        tenant_id: group.tenant_id.0,
        id: group.group_id.0,
        name: group.group_id.0.to_string(),
        state: if group.deleting {
            StoredState::Deleting
        } else {
            StoredState::Active
        },
        members: group.members.into_iter().map(|user| user.0).collect(),
    });
    insert_stored_groups(&harness.provider, groups.collect()).await;
    facts_plugin(&harness.provider, &grants.expect("start"), NEVER_REACHED)
}

// ── The scenarios ────────────────────────────────────────────────────

/// One test per scenario, as [`membership_scenarios`].
macro_rules! reader_scenarios {
    ($setup:path) => {
        reader_scenarios! { $setup =>
            any_number_of_groups_takes_one_statement
            one_group_above_the_ceiling_is_an_error
            a_group_that_is_being_deleted_still_counts
            the_same_user_id_in_another_tenant_is_another_user
            without_group_grants_the_links_still_count
            another_stored_mode_gives_no_answer_about_a_group
            nobody_learns_the_state_of_a_group_during_the_switch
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
    let resolver = m.resolver().await;
    let most = usize::try_from(MAX_GROUPS_PER_USER).expect("a small number");
    for groups in [0, 3, 25, 26, 100, most] {
        let (user, other) = (Uuid::new_v4(), Uuid::new_v4());
        let provider = &m.harness.provider;
        let expected = insert_groups(provider, m.tenant, groups, &[user, other]).await;
        m.link(m.tenant, m.group().await, other).await;

        let (read, log) = logged(groups_of(&*resolver, m.tenant, user)).await;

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

    let resolver = m.resolver().await;
    let (read, log) = logged(groups_of(&*resolver, m.tenant, user)).await;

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

pub async fn a_group_that_is_being_deleted_still_counts(harness: Harness) {
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let resolver = m.resolver().await;
    let (answer, log) = logged(state_of(&*resolver, m.tenant, group)).await;
    assert_eq!(answer.expect("an answer"), (Active, true));
    assert_eq!(log.statements().len(), 1, "{log:?}");

    m.begin_deletion(group).await;

    assert_eq!(
        m.facts_of(group).await.expect("an answer"),
        (Deleting, true)
    );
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
    let resolver = m.resolver().await;

    for (tenant, own, other) in [(m.tenant, group, foreign), (m.child, foreign, group)] {
        let groups = groups_of(&*resolver, tenant, user).await;
        assert_eq!(groups.expect("the groups"), [own]);
        for (asked, expected) in [
            (own, (Active, true)),
            (other, (Absent, false)),
            (Uuid::new_v4(), (Absent, false)),
        ] {
            let answer = state_of(&*resolver, tenant, asked).await;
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
    m.begin_deletion(deleting).await;

    for (group, state) in [
        (group, Active),
        (deleting, Deleting),
        (Uuid::new_v4(), Absent),
    ] {
        let answer = m.facts_of(group).await;
        assert_eq!(answer.expect("an answer"), (state, false));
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
            assert_no_answer(process.facts_of(group).await);
            assert_no_answer(process.facts_of(Uuid::new_v4()).await);
            assert_eq!(process.groups_of(user).await, [group], "{stored:?}");
        }
    }
    m.delete_mode().await;
    for process in [&m, &without_grants] {
        assert_no_answer(process.facts_of(group).await);
        assert_eq!(process.groups_of(user).await, [group], "no mode");
    }
}

/// The proof that no group has an assignment relies on it: from the first
/// question to the guard on, no process of AM says that a group is active.
pub async fn nobody_learns_the_state_of_a_group_during_the_switch(harness: Harness) {
    let m = Members::new(harness).await;
    let group = m.group().await;
    assert_eq!(m.facts_of(group).await.expect("an answer"), (Active, true));
    let (saw, seen) = oneshot::channel();
    let old = m.clone();
    m.authority.during_check(async move {
        let answer = old.facts_of(group).await;
        saw.send(answer).expect("the test waits for it");
    });

    let started = start_beside(&m.authority, &m.harness.provider, Disabled).await;

    let new = Members {
        grants: started.expect("start"),
        ..m.clone()
    };
    assert_no_answer(seen.await.expect("the guard was asked"));
    assert_no_answer(m.facts_of(group).await);
    let answer = new.facts_of(group).await;
    assert_eq!(answer.expect("an answer"), (Active, false));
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
    assert_eq!(m.facts_of(group).await.expect("an answer"), (Active, true));
}

/// A second connection for the same task can wait forever for the first one, so
/// the database layer gives none. The caller must not take that for an empty
/// set, and the operator learns the reason from the log.
pub async fn a_read_inside_a_transaction_is_an_error(harness: Harness) {
    let m = Members::new(harness).await;
    let (resolver, tenant, group) = (m.resolver().await, m.tenant, m.group().await);
    let db = m.harness.provider.db();
    let inside = db.transaction_ref_mapped::<_, _, DbError>(move |_| {
        Box::pin(async move {
            let groups = groups_of(&*resolver, tenant, Uuid::new_v4()).await;
            let answer = state_of(&*resolver, tenant, group).await;
            Ok((groups, answer))
        })
    });

    let (ended, log) = logged(inside).await;

    let (groups, answer) = ended.expect("the transaction");
    let groups = groups.expect_err("no empty set").status_code();
    let answer = answer.expect_err("not absent").status_code();
    assert_eq!((groups, answer), (500, 500));
    let lines = log.errors();
    let questions = ["get_direct_group_ids", "get_group_state"];
    assert_eq!(lines.len(), questions.len(), "{log:?}");
    for (line, question) in lines.into_iter().zip(questions) {
        for named in [question, "inside active transaction", &tenant.to_string()] {
            assert!(line.contains(named), "{named}: {line}");
        }
    }
}

// ── A database that gives no answer ──────────────────────────────────

/// `without_tables` is a pool to an empty database. Asking again does not help,
/// so the answer is no outage, and the log says for each question what is wrong.
pub async fn a_missing_table_is_inconsistent(harness: Harness, without_tables: Arc<AmDbProvider>) {
    let m = Members::new(harness).await;
    let resolver = resolver(&without_tables, &m.grants, NEVER_REACHED).await;
    let both = async {
        let groups = groups_of(&*resolver, m.tenant, m.user()).await;
        (groups, state_of(&*resolver, m.tenant, m.user()).await)
    };

    let ((groups, answer), log) = logged(both).await;

    for text in ["no such table", "does not exist"] {
        assert!(!format!("{groups:?} {answer:?}").contains(text));
        assert!(!log.contains(text), "{log:?}");
    }
    let groups = groups.expect_err("no empty set").status_code();
    let answer = answer.expect_err("not absent").status_code();
    assert_eq!((groups, answer), (500, 500));
    let lines = log.errors();
    let questions = ["get_direct_group_ids", "get_group_state"];
    assert_eq!(lines.len(), questions.len(), "{log:?}");
    for (line, question) in lines.into_iter().zip(questions) {
        for named in [question, "unclassified database error: database (code "] {
            assert!(line.contains(named), "{named}: {line}");
        }
    }
}

// ── More than one pool, and a pool without a free connection ─────────

/// Another replica has confirmed a removal. `elsewhere` is its database pool.
pub async fn a_confirmed_removal_is_seen_through_another_pool(
    harness: Harness,
    elsewhere: Arc<AmDbProvider>,
) {
    let m = Members::new(harness).await;
    let resolver = resolver(&elsewhere, &m.grants, NEVER_REACHED).await;
    let (kept, removed, user) = (m.group().await, m.group().await, m.user());
    for group in [kept, removed] {
        assert_fresh(m.add(group, user).await);
    }
    let before = groups_of(&*resolver, m.tenant, user).await;
    assert_eq!(before.expect("groups"), super::sorted(vec![kept, removed]));

    assert_fresh(m.remove(removed, user).await);

    let after = groups_of(&*resolver, m.tenant, user).await;
    assert_eq!(after.expect("groups"), [kept]);
}

/// Take a connection of the pool until the returned sender is used or dropped.
async fn take_connection(provider: &Arc<AmDbProvider>) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let (taken, is_taken) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let provider = Arc::clone(provider);
    let holder = tokio::spawn(async move {
        let db = provider.db();
        let held = db.transaction_ref_mapped::<_, _, DbError>(move |_| {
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

/// Take this many connections of the pool.
async fn take_connections(
    provider: &Arc<AmDbProvider>,
    connections: usize,
) -> Vec<(oneshot::Sender<()>, JoinHandle<()>)> {
    let mut taken = Vec::new();
    for _ in 0..connections {
        taken.push(take_connection(provider).await);
    }
    taken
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
    let taken = take_connections(&pool, connections).await;
    let quick = resolver(&pool, &m.grants, LIMIT).await;

    let begin = Instant::now();
    assert_no_answer(groups_of(&*quick, m.tenant, user).await);
    assert_no_answer(state_of(&*quick, m.tenant, group).await);
    assert!(begin.elapsed() >= 2 * LIMIT);
    assert!(begin.elapsed() < Duration::from_secs(10), "not the pool's");

    // The caller goes away while the reader waits for a connection.
    let patient = resolver(&pool, &m.grants, NEVER_REACHED).await;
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
    let mut again = take_connections(&pool, connections).await;
    drop(again.pop());
    let groups = groups_of(&*patient, m.tenant, user).await;
    assert_eq!(groups.expect("the groups"), [group]);
}
