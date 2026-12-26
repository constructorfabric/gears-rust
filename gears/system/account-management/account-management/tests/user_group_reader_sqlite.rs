//! The reader of user groups for authorization on `SQLite`. The scenarios are in
//! `common/reader.rs` and `common/process_reader.rs`, and they run on Postgres
//! too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/process.rs"]
mod process;
#[macro_use]
#[path = "common/process_reader.rs"]
mod process_reader;

use std::sync::Arc;

use account_management::infra::storage::entity::{user_group_memberships, user_groups};
use common::membership::Members;
use common::reader::{
    a_confirmed_removal_is_seen_through_another_pool,
    a_read_without_a_free_connection_ends_in_time, a_statement_without_an_answer_is_unavailable,
    groups_of,
};
use common::{Harness, allow_all, pool, setup_sqlite, setup_sqlite_file, sqlite_file};
use process::Data;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use toolkit_db::secure::SecureUpdateExt;

mod with_one_connection {
    use super::{Harness, setup_sqlite};

    async fn database() -> (Harness, ()) {
        (setup_sqlite().await.expect("setup_sqlite"), ())
    }

    reader_scenarios!(database);
}

mod with_many_connections {
    use super::{Harness, setup_sqlite_file};

    async fn database() -> (Harness, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
        (harness, dir)
    }

    reader_scenarios!(database);
}

#[allow(clippy::unused_async, reason = "the setup for Postgres is async")]
async fn data() -> (Data, ()) {
    (Data::new(), ())
}

process_reader_scenarios!(data);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_is_seen_through_another_pool() {
    let dir = tempfile::tempdir().expect("temp dir");
    let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
    let elsewhere = pool(&sqlite_file(&dir), 2).await;
    a_confirmed_removal_is_seen_through_another_pool(harness, elsewhere).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_ends_in_time_when_the_only_connection_is_taken() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let same = Arc::clone(&harness.provider);
    a_read_without_a_free_connection_ends_in_time(harness, same, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_table_is_unavailable() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let without_tables = pool("sqlite::memory:", 1).await;
    a_statement_without_an_answer_is_unavailable(harness, without_tables).await;
}

/// Asking again gives the same bytes, so it is not an outage. `SQLite` keeps any
/// text in the column of an id, and Postgres does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_id_that_cannot_be_decoded_is_inconsistent() {
    let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
    let (group, broken, user) = (m.group().await, m.group().await, m.user());
    m.link(m.tenant, group, user).await;
    let conn = m.harness.provider.conn().expect("conn");
    // A link needs a group with the same id.
    let groups = user_groups::Entity::update_many()
        .col_expr(user_groups::Column::Id, Expr::value("no id"))
        .filter(user_groups::Column::Id.eq(broken))
        .secure()
        .scope_with(&allow_all());
    groups.exec(&conn).await.expect("break the group");
    let links = user_group_memberships::Entity::update_many()
        .col_expr(
            user_group_memberships::Column::GroupId,
            Expr::value("no id"),
        )
        .secure()
        .scope_with(&allow_all());
    links.exec(&conn).await.expect("break the link");

    let err = groups_of(&*m.reader(), m.tenant, user).await;

    assert_eq!(err.expect_err("no answer").status_code(), 500);
}
