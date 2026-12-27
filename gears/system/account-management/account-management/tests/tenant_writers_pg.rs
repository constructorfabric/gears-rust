//! What is left in Postgres of a change that was given up: AM has answered, and
//! the server has its own idea of when the work is over.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test tenant_writers_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use account_management::domain::error::{DomainError, UnfinishedChange};
use account_management::domain::user_group::model::NewUserGroup;
use account_management::infra::storage::repo_impl::AmDbProvider;
use account_management_sdk::UserGroup;
use sea_orm::ConnectionTrait;
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::groups::{UnkeyedGroups, group_name};
use common::pg::{PgHarness, bring_up_postgres};
use common::*;

/// Production has a minute.
const LONGEST_WRITE: Duration = Duration::from_secs(3);

struct Setup {
    postgres: PgHarness,
    /// Gives a write up after [`LONGEST_WRITE`].
    groups: UnkeyedGroups,
    slow: Uuid,
    other: Uuid,
}

/// Two tenants, and a process whose pool has so many connections. On `table` a
/// trigger with this `timing` keeps every insert of the tenant `slow` for so long.
async fn setup(connections: u32, triggers: &[(&str, &str, f32)]) -> Setup {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    let (slow, other) = (Uuid::new_v4(), Uuid::new_v4());
    for (tenant, parent) in [(slow, None), (other, Some(slow))] {
        let depth = parent.map_or(0, |_| 1);
        insert_tenant(
            &postgres.provider,
            tenant,
            parent,
            "t",
            ACTIVE,
            false,
            depth,
        )
        .await
        .expect("seed tenant");
        insert_closure(&postgres.provider, tenant, tenant, 0, ACTIVE)
            .await
            .expect("seed closure");
    }
    for (number, (table, timing, secs)) in triggers.iter().enumerate() {
        let sql = format!(
            "CREATE FUNCTION slow_{number}() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_sleep({secs}); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER slow_{number} AFTER INSERT OR UPDATE ON {table}
             {timing} FOR EACH ROW WHEN (NEW.tenant_id = '{slow}')
             EXECUTE FUNCTION slow_{number}()"
        );
        let created = postgres.ddl_conn.execute_unprepared(&sql).await;
        created.expect("create the trigger");
    }
    let pool = postgres.another_pool(connections).await;
    let provider = Arc::new(AmDbProvider::new(pool.db()).with_longest_write(LONGEST_WRITE));
    let groups = UnkeyedGroups::new(&provider, &postgres.outbox);
    Setup {
        postgres,
        groups,
        slow,
        other,
    }
}

impl Setup {
    /// Create a group. The time is that until the answer.
    async fn create(&self, tenant_id: Uuid) -> (Result<UserGroup, DomainError>, Duration) {
        let group = NewUserGroup {
            tenant_id,
            id: Uuid::new_v4(),
            name: group_name(&format!("group {}", Uuid::new_v4())),
        };
        let begin = Instant::now();
        let scope = AccessScope::for_tenant(tenant_id);
        let created = self.groups.create(&scope, &group).await;
        (created, begin.elapsed())
    }

    async fn drop_trigger(&self, number: usize) {
        let sql = format!("DROP FUNCTION slow_{number} CASCADE");
        let dropped = self.postgres.ddl_conn.execute_unprepared(&sql).await;
        dropped.expect("drop the trigger");
    }

    async fn groups_of(&self, tenant_id: Uuid) -> i64 {
        let sql = format!("SELECT count(*) AS n FROM user_groups WHERE tenant_id = '{tenant_id}'");
        self.postgres.count(&sql).await
    }

    /// The sessions of the server that work for this process.
    async fn at_work(&self) -> i64 {
        let sql = "SELECT count(*) AS n FROM pg_stat_activity \
                   WHERE wait_event = 'PgSleep' OR state LIKE 'idle in transaction%'";
        self.postgres.count(sql).await
    }
}

#[track_caller]
fn unfinished(created: Result<UserGroup, DomainError>) -> Option<UnfinishedChange> {
    let err = created.expect_err("no answer in time");
    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    err.unfinished_change()
}

/// The server ends the statement first. So the only connection of the pool, the
/// write row of the tenant and the turn are free when the caller has its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_statement_without_an_end_gives_everything_back() {
    let s = setup(1, &[("user_groups", "NOT DEFERRABLE", 60.0)]).await;

    let (created, after) = s.create(s.slow).await;

    assert_eq!(unfinished(created), Some(UnfinishedChange::TimeIsUp));
    assert!(after < LONGEST_WRITE, "the server was the first: {after:?}");
    assert_eq!(s.at_work().await, 0);
    s.drop_trigger(0).await;
    let (created, after) = s.create(s.slow).await;
    created.expect("nothing is in the way");
    assert!(after < LONGEST_WRITE / 3, "without a wait: {after:?}");
    assert_eq!(s.groups_of(s.slow).await, 1);
}

/// Each of the statements is short enough for the server, and all together take too
/// long. The caller hears that nothing was changed, and that stays true.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_that_was_given_up_is_rolled_back() {
    let slow = 2.0;
    let s = setup(
        1,
        &[
            ("user_group_write_state", "NOT DEFERRABLE", slow),
            ("user_groups", "NOT DEFERRABLE", slow),
        ],
    )
    .await;

    let (created, after) = s.create(s.slow).await;

    assert_eq!(unfinished(created), Some(UnfinishedChange::TimeIsUp));
    assert!(after >= LONGEST_WRITE, "{after:?}");
    // It gets the only connection when the transaction is over.
    let (other, _) = s.create(s.other).await;
    other.expect("another tenant has no trigger");
    assert_eq!(s.at_work().await, 0);
    assert_eq!(s.groups_of(s.slow).await, 0, "nothing was changed");
}

/// The server has no limit for the work of a COMMIT. The caller gets its answer,
/// but the connection is not back, and nobody may take another one in its place:
/// the rest of the pool belongs to the reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_without_an_end_keeps_its_place_in_the_pool() {
    let commit = LONGEST_WRITE + Duration::from_secs(3);
    // One place for writers, and four connections for others.
    let deferred = "DEFERRABLE INITIALLY DEFERRED";
    let s = setup(5, &[("user_groups", deferred, commit.as_secs_f32())]).await;

    let (created, after) = s.create(s.slow).await;

    assert_eq!(unfinished(created), Some(UnfinishedChange::OutcomeUnknown));
    assert!(after < commit, "the caller does not wait: {after:?}");
    assert_eq!(s.at_work().await, 1, "the COMMIT goes on");
    let (other, _) = s.create(s.other).await;
    other.expect("its turn comes");
    assert_eq!(s.at_work().await, 0, "after the COMMIT, not beside it");
    assert_eq!(
        s.groups_of(s.slow).await,
        1,
        "the change was made after all"
    );
}
