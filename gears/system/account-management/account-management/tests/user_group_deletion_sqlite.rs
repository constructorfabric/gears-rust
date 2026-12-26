//! The deletion of a user group, with the sweep, on `SQLite`. The scenarios are
//! in `common/group_deletion.rs` and run on Postgres too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/process.rs"]
mod process;

use std::sync::Arc;
use std::time::Duration;

use account_management::domain::user_group::deletion::model::IDLE_AFTER;
use account_management_sdk::{
    AccountManagementClient, UserGroupDeletionOutcome, UserGroupWriteOptions,
};
use serde_json::json;
use toolkit::ClientHub;
use uuid::Uuid;

use common::grant_authority::{Behavior, TestGrantAuthority};
use common::group_deletion::age_group_deletions;
use common::groups::insert_groups;
use common::{ctx_for, seed_root};
use process::{Data, Process};

/// With one connection a deletion can only succeed if it holds none while it
/// asks the grant authority.
mod with_one_connection {
    use crate::common::{Harness, setup_sqlite};

    async fn database() -> (Harness, ()) {
        (setup_sqlite().await.expect("setup_sqlite"), ())
    }

    group_deletion_scenarios!(database);
}

/// With many connections the writers meet in the database.
mod with_many_connections {
    use crate::common::{Harness, setup_sqlite_file};

    async fn database() -> (Harness, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
        (harness, dir)
    }

    group_deletion_scenarios!(database);
}

/// The gears as they are wired: the time limit of the configuration ends the
/// request, and the background task of the next process ends the deletion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_process_ends_what_the_last_one_has_left() {
    let authority = TestGrantAuthority::without_am();
    let process = || Process {
        user_groups: json!({ "grants": { "mode": "required", "guard_timeout_ms": 100 } }),
        ..Process::with_authority("required", Some(&authority))
    };
    let data = Data::new();
    data.run(&process()).await.expect("start");
    let (tenant, member) = (Uuid::new_v4(), Uuid::new_v4());
    let seed = async |am: &common::Harness| {
        seed_root(am, tenant).await;
        insert_groups(&am.provider, tenant, 1, &[member]).await[0]
    };
    let group = data.in_am(seed).await;
    let client = |hub: &ClientHub| -> Arc<dyn AccountManagementClient> {
        hub.get::<dyn AccountManagementClient>().expect("AM")
    };

    authority.behave(Behavior::Hang);
    let delete = async |hub: &ClientHub| {
        let no_key = UserGroupWriteOptions::default();
        let (am, ctx) = (client(hub), ctx_for(tenant));
        am.delete_user_group(&ctx, tenant, group, 1, no_key).await
    };
    let begun = data.run_while(&process(), delete).await.expect("start");
    let begun = begun.expect("it goes on");
    assert_eq!(begun.outcome, UserGroupDeletionOutcome::Pending);
    data.in_am(async |am| age_group_deletions(am, IDLE_AFTER).await)
        .await;

    authority.behave(Behavior::Answer);
    let follow = async |hub: &ClientHub| {
        let (am, ctx) = (client(hub), ctx_for(tenant));
        loop {
            let read = am.get_user_group_deletion(&ctx, tenant, begun.operation_id);
            let deletion = read.await.expect("the deletion");
            if deletion.outcome != UserGroupDeletionOutcome::Pending {
                let read = am.get_user_group(&ctx, tenant, group).await;
                return (deletion.outcome, read.map_err(|err| err.status_code()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let follow = async |hub: &ClientHub| {
        let ended = tokio::time::timeout(Duration::from_secs(20), follow(hub)).await;
        ended.expect("the first pass comes at once")
    };
    let ended = data.run_while(&process(), follow).await.expect("start");
    assert_eq!(ended, (UserGroupDeletionOutcome::Deleted, Err(404)));
}
