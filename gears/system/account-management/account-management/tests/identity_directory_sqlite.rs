//! What a viewer sees of users and groups, on `SQLite`. The scenarios are in
//! `common/directory.rs` and run on Postgres too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/process.rs"]
mod process;

use std::sync::Arc;

use account_management::infra::storage::entity::user_groups;
use common::directory::{
    a_database_that_is_gone_is_an_outage,
    a_read_of_groups_without_their_table_is_an_internal_error, plugin_with,
    the_plugin_passes_the_suite,
};
use common::groups::insert_groups;
use common::membership::TestIdp;
use common::{
    Harness, allow_all, ctx_for, pool, seed_root, setup_sqlite, setup_sqlite_file, sqlite_file,
};
use identity_resolver_sdk::testing::directory_conformance::{FailingSource, failing_source};
use identity_resolver_sdk::testing::{TestDirectory, TestViewer};
use identity_resolver_sdk::{
    GetGroupsRequest, GetUsersRequest, GroupInfo, IdentityDirectoryApi, IsUserInTenantRequest,
    TenantId, UserGroupId, UserId, UserInfo, UserRef,
};
use process::{Data, Process};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use toolkit::ClientHub;
use toolkit_db::secure::SecureUpdateExt;
use uuid::Uuid;

async fn database() -> (Harness, ()) {
    (setup_sqlite().await.expect("setup_sqlite"), ())
}

directory_scenarios!(database);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suite_of_the_contract() {
    the_plugin_passes_the_suite(async |_| database().await.0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_database_is_an_outage() {
    let dir = tempfile::tempdir().expect("temp dir");
    let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
    let gone = pool(&sqlite_file(&dir), 1).await;
    a_database_that_is_gone_is_an_outage(harness, gone).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_table_is_an_internal_error() {
    let (harness, ()) = database().await;
    let without_tables = pool("sqlite::memory:", 1).await;
    a_read_of_groups_without_their_table_is_an_internal_error(harness, without_tables).await;
}

/// The suite of the contract for a source that can read one record and not the other.
/// `SQLite` keeps any text in the column of a time, and Postgres does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_record_that_cannot_be_read_is_not_left_out() {
    let (harness, ()) = database().await;
    let tenant = TenantId(Uuid::new_v4());
    let users = [(); 2].map(|()| UserId(Uuid::new_v4()));
    let groups = [(); 2].map(|()| UserGroupId(Uuid::new_v4()));
    let viewer = TestViewer::new(Uuid::new_v4(), tenant).with_verification();
    let directory = TestDirectory::new()
        .with_users(users.map(|user| UserInfo::new(user, tenant).with_username("user")))
        .with_groups(groups.map(|group| GroupInfo::new(group, tenant, "group")))
        .with_viewers([viewer]);
    let idp = Arc::new(TestIdp::default());
    let plugin = plugin_with(&harness, &idp, directory).await;
    idp.break_record(users[1].0, "unreadable");
    let conn = harness.provider.conn().expect("conn");
    let broken = user_groups::Entity::update_many()
        .col_expr(user_groups::Column::CreatedAt, Expr::value("no time"))
        .filter(user_groups::Column::Id.eq(groups[1].0))
        .secure()
        .scope_with(&allow_all());
    broken.exec(&conn).await.expect("break the group");

    let source = FailingSource::new(viewer.context(), tenant, users, groups);
    failing_source(&plugin, &source).await;
}

/// The whole way: a gear of the process asks the Identity Resolver, and it finds the
/// plugin that AM has published and bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gear_gets_names_through_the_resolver() {
    let idp = Arc::new(TestIdp::default());
    let process = Process {
        idp: Some(Arc::clone(&idp) as _),
        ..Process::without_authority("disabled")
    };
    let data = Data::new();
    data.run(&process).await.expect("start");
    let tenant = Uuid::new_v4();
    let user = idp.user(tenant);
    let seed = async |am: &Harness| {
        seed_root(am, tenant).await;
        insert_groups(&am.provider, tenant, 1, &[]).await[0]
    };
    let group = data.in_am(seed).await;

    let ask = async |hub: &ClientHub| {
        let resolver = hub.get::<dyn IdentityDirectoryApi>().expect("the resolver");
        let (viewer, home) = (|| ctx_for(tenant), TenantId(tenant));
        let users = GetUsersRequest::new(home, [UserId(user), UserId(Uuid::new_v4())]);
        let groups = GetGroupsRequest::new(home, [UserGroupId(group)]);
        let verify = IsUserInTenantRequest::new(UserRef::new(home, UserId(user)));
        let unknown = GetUsersRequest::new(TenantId(Uuid::new_v4()), [UserId(user)]);
        (
            resolver.get_users(viewer(), users).await.expect("users"),
            resolver.get_groups(viewer(), groups).await.expect("groups"),
            resolver.is_user_in_tenant(viewer(), verify).await,
            resolver.get_users(viewer(), unknown).await,
        )
    };
    let (users, groups, in_tenant, refused) = data.run_while(&process, ask).await.expect("start");

    let home = TenantId(tenant);
    let expected = UserInfo::new(UserId(user), home).with_username("user");
    assert_eq!(users.users, [expected]);
    let expected = GroupInfo::new(UserGroupId(group), home, group.to_string());
    assert_eq!(groups.groups, [expected]);
    assert!(in_tenant.expect("an answer").in_tenant);
    assert_eq!(refused.expect_err("no such tenant").status_code(), 403);
}
