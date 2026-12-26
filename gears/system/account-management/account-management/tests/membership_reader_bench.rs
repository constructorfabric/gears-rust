//! Whether the numbers of `benches/membership_reader.rs` can be trusted: the
//! unit tests of its parts, which a benchmark target cannot run itself, and a
//! small run of the whole.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test membership_reader_bench`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::float_cmp)]

#[macro_use]
mod common;
#[path = "../benches/membership_reader/mod.rs"]
mod membership_reader;

/// Each one tests the module of the same name in `benches/membership_reader`.
#[path = "membership_reader_bench"]
mod parts {
    mod load;
    mod population;
    mod replica;
    mod report;
    mod seed;
    mod settings;
    mod stats;
}

use std::time::Duration;

use account_management::infra::storage::entity::user_group_memberships;
use account_management::infra::storage::repo_impl::AmDbProvider;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::json;
use toolkit_db::secure::SecureDeleteExt;
use uuid::Uuid;

use common::allow_all;
use common::groups::insert_membership;
use membership_reader::population::Shape;
use membership_reader::settings::Settings;
use membership_reader::{Bench, Scenario};

/// Small, but with every kind of user.
const SMALL: Shape = Shape {
    tenants: 50,
    busy_tenants: 10,
    groups_per_tenant: 200,
    users_per_tenant: 100,
    test_users_per_size: 2,
    ceiling: 10_000,
    users_at_the_ceiling: 1,
};

async fn remove_link(db: &AmDbProvider, group: Uuid, user: Uuid) {
    let conn = db.conn().expect("conn");
    let removed = user_group_memberships::Entity::delete_many()
        .filter(user_group_memberships::Column::GroupId.eq(group))
        .filter(user_group_memberships::Column::UserId.eq(user))
        .secure()
        .scope_with(&allow_all())
        .exec(&conn)
        .await
        .expect("remove a link");
    assert_eq!(removed.rows_affected, 1);
}

#[track_caller]
fn assert_wrong(verified: anyhow::Result<()>) {
    let err = format!("{:#}", verified.expect_err("a wrong answer"));
    assert!(
        err.contains("links_10000: wrong answer for a user with 3 groups"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_run_measures_every_scenario_and_notices_a_wrong_answer() {
    let settings = Settings {
        links: vec![1_000, 10_000],
        repetitions: 2,
        rate: 100,
        window: Duration::from_secs(1),
    };
    let bench = Bench::prepare(SMALL, &settings.links).await.unwrap();

    bench.verify().await.expect("the seed is right");
    // One link less for a user with three groups, then the seed again, then one
    // more.
    let users = SMALL.test_users();
    let (user, with_all_groups) = (&users[1], &users[11]);
    assert_eq!(
        (user.groups.len(), user.tenant),
        (3, with_all_groups.tenant)
    );
    let missing = user.groups[0];
    let mut others = with_all_groups.groups.iter();
    let added = *others.find(|group| !user.groups.contains(group)).unwrap();
    let db = &bench.replicas[1].db;
    remove_link(db, missing, user.id).await;
    assert_wrong(bench.verify().await);
    insert_membership(db, user.tenant, missing, user.id).await;
    bench.verify().await.expect("the seed is back");
    insert_membership(db, user.tenant, added, user.id).await;
    assert_wrong(bench.verify().await);
    remove_link(db, added, user.id).await;
    bench.verify().await.expect("the seed is back");

    let report = bench.measure(&settings).await.unwrap();

    let sizes: Vec<_> = report
        .profiles
        .iter()
        .map(|p| (p.links, p.size.links))
        .collect();
    // 354 groups and 2 foreign ones for each of the 2 users of a size, and one
    // user at the ceiling.
    let of_test_users = 2 * 354 + 2 * 12 + 10_000;
    assert_eq!(
        sizes,
        [
            (1_000, 1_000 + of_test_users),
            (10_000, 10_000 + of_test_users)
        ]
    );
    assert_eq!(report.runs.len(), 2 * 2 * Scenario::ALL.len());
    for run in &report.runs {
        let calls = if run.scenario == Scenario::Ceiling {
            4
        } else {
            100
        };
        assert_eq!((run.calls, run.errors), (calls, 0), "{run:?}");
        assert_eq!(run.statements_per_call, 1.0, "{run:?}");
        assert!(run.hits_per_call > 0.0 && run.cpus > 0.0, "{run:?}");
        // A median can be below a mean, but no call was faster than the server.
        assert!(run.latency.max > run.server_ms, "{run:?}");
    }
    // Each read has to queue for a connection.
    let wait = |scenario| {
        let runs = report.runs.iter().filter(|run| run.scenario == scenario);
        runs.map(|run| run.connection_wait.p50)
            .fold(f64::MAX, f64::min)
    };
    assert!(wait(Scenario::BusyPool) > wait(Scenario::Reads));
    let json = serde_json::to_value(&report).expect("JSON");
    assert_eq!(
        (&json["threshold"], &json["verdict"]),
        (&json!(0.1), &json!("undecided"))
    );
    let table = report.to_string();
    for name in ["reads.latency.p95.10000", "growth.0.p95.median", "verdict"] {
        assert!(table.lines().any(|line| line.starts_with(name)), "{table}");
    }
}
