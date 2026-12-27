//! The deletion of a user, with the sweep and its report of links without a
//! user, against a real Postgres: the scenarios of `common/user_retirement.rs`
//! and `common/orphans.rs`, and the plan of the report.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test user_retirement_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use account_management::domain::user_group::orphans::{LinkedUser, LinkedUserRepo};
use sea_orm::ConnectionTrait;
use uuid::Uuid;

use common::Harness;
use common::driver_log::logged;
use common::membership::Members;
use common::pg::{PgHarness, bring_up_postgres};

async fn database() -> (Harness, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (postgres.harness(), postgres)
}

user_retirement_scenarios!(database);
orphan_scenarios!(database);

/// The report runs once a minute on every deployment. Among 300,000 links of
/// 10,000 users it reads the few that it asks about along the index of the
/// users, in both halves of the walk and also with a plan for any values.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_linked_users_are_read_from_the_index_and_not_from_the_whole_table() {
    const INDEX: &str = "Index Only Scan using idx_user_group_memberships_user";
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let ddl = &postgres.ddl_conn;
    let tenant = m.tenant;
    for fill in [
        format!(
            "INSERT INTO user_groups (tenant_id, id, name, name_key, state, version, \
             membership_revision) \
             SELECT '{tenant}', md5('group ' || n)::uuid, n::text, n::text, 0, 1, 0 \
             FROM generate_series(0, 2999) AS n"
        ),
        // Each user is in 30 groups.
        format!(
            "INSERT INTO user_group_memberships (tenant_id, group_id, user_id) \
             SELECT '{tenant}', md5('group ' || n % 3000)::uuid, \
             md5('user ' || n / 30)::uuid FROM generate_series(0, 299999) AS n"
        ),
        format!(
            "INSERT INTO pending_user_deprovisions (tenant_id, user_id, state) \
             SELECT '{tenant}', md5('user ' || n)::uuid, 0 FROM generate_series(0, 999) AS n"
        ),
        "VACUUM ANALYZE user_group_memberships".to_owned(),
        "ANALYZE pending_user_deprovisions".to_owned(),
    ] {
        ddl.execute_unprepared(&fill).await.expect("fill");
    }
    let links = "SELECT count(*) AS n FROM user_group_memberships";
    assert_eq!(postgres.count(links).await, 300_000);
    let users = m.linked_users();

    // From the last id on there are no 20 users left, so both halves are read.
    let last = LinkedUser {
        tenant_id: Uuid::max(),
        user_id: Uuid::max(),
    };
    let (read, log) = logged(users.linked_users(last, 20)).await;

    let read = read.expect("the users");
    assert_eq!(read.len(), 20);
    assert!(read.is_sorted_by(|a, b| a.user_id < b.user_id), "{read:?}");
    let statements = log.statements();
    assert_eq!(statements.len(), 2, "{log:?}");
    let start = Uuid::from_u128(1 << 127);
    for sql in statements {
        let values = format!("'{start}', '{tenant}', 20");
        for plan in [
            postgres.plan(sql, &values).await,
            postgres.generic_plan(sql, &values).await,
        ] {
            assert!(plan.contains(INDEX), "{sql}\n{plan}");
            let condition = plan.lines().find(|line| line.contains("Index Cond"));
            assert!(
                condition.expect("a condition").contains("user_id"),
                "{plan}"
            );
            assert!(
                !plan.contains("Seq Scan on user_group_memberships"),
                "{plan}"
            );
            // What stands above the index gets the links from it. A sort or a hash
            // table there would take all of them before it gives the first one.
            let above = plan.split(INDEX).next().expect("a part");
            for everything in ["Sort", "HashAggregate"] {
                assert!(!above.contains(everything), "{plan}");
            }
        }
    }
}
