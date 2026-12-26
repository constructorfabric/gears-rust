//! AM behind the Identity Resolver on `SQLite`. The scenarios are in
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

use account_management::domain::user_group::grants::GrantMode;
use account_management::infra::storage::entity::{user_group_memberships, user_groups};
use common::membership::Members;
use common::reader::{
    a_confirmed_removal_is_seen_through_another_pool,
    a_read_without_a_free_connection_ends_in_time, a_statement_without_an_answer_is_unavailable,
    the_plugin_passes_the_suite,
};
use common::resolver::groups_of;
use common::{Harness, allow_all, ctx_for, pool, setup_sqlite, setup_sqlite_file, sqlite_file};
use identity_resolver_sdk::{GetUsersRequest, IdentityDirectoryApi, TenantId, UserId};
use process::{Data, Process, Registry, ResolverGear, identity_plugins, status_of_the_resolver};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use toolkit::ClientHub;
use toolkit_db::secure::SecureUpdateExt;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};
use uuid::Uuid;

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

async fn an_empty_database(_number: usize) -> Harness {
    setup_sqlite().await.expect("setup_sqlite")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suite_of_the_contract_with_group_grants() {
    the_plugin_passes_the_suite(GrantMode::Required, an_empty_database).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suite_of_the_contract_without_group_grants() {
    the_plugin_passes_the_suite(GrantMode::Disabled, an_empty_database).await;
}

#[allow(clippy::unused_async, reason = "the setup for Postgres is async")]
async fn data() -> (Data, ()) {
    (Data::new(), ())
}

process_reader_scenarios!(data);

/// The id, the vendor and the priority of every published plugin of the resolver.
async fn published(hub: &ClientHub) -> Vec<(String, Value, Value)> {
    let registry = hub.get::<dyn PlatformTypesRegistryApi>().expect("registry");
    let mut published = Vec::new();
    for (_, type_id) in identity_plugins() {
        let of_this_type = GtsIdPattern::try_new(type_id).expect("a pattern");
        let request = ListEntitiesRequest::matching(of_this_type);
        let ctx = PlatformSecurityContext::outbound_marker();
        let instances = registry.list_instances(&ctx, request).await;
        published.extend(
            instances
                .expect("the instances")
                .into_iter()
                .map(|instance| {
                    let document = instance.content.expect("a document");
                    let (vendor, priority) = (&document["vendor"], &document["priority"]);
                    let id = instance.id.as_ref().to_owned();
                    (id, vendor.clone(), priority.clone())
                }),
        );
    }
    published
}

/// What the resolver says about a user of a tenant that does not exist, as an HTTP
/// status. A provider refuses the question.
async fn status_of_the_directory(hub: &ClientHub) -> u16 {
    let resolver = hub.get::<dyn IdentityDirectoryApi>().expect("the resolver");
    let nobody = GetUsersRequest::new(TenantId(Uuid::new_v4()), [UserId(Uuid::new_v4())]);
    let answer = resolver.get_users(ctx_for(Uuid::new_v4()), nobody).await;
    answer.map_or_else(|err| err.status_code(), |_| 200)
}

/// Without the switch nothing is published, and the resolver has no provider. It
/// selects the vendor `constructorfabric` here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn am_is_a_provider_only_when_it_is_switched_on() {
    let both = |vendor: &str, priority: i16| {
        let plugins = identity_plugins().map(|(id, _)| id.as_ref().to_owned());
        plugins
            .map(|id| (id, json!(vendor), json!(priority)))
            .to_vec()
    };
    for (section, instances, facts, directory) in [
        (json!({}), vec![], 503, 503),
        (json!({ "vendor": "constructorfabric" }), vec![], 503, 503),
        (
            json!({ "enabled": true }),
            both("constructorfabric", 50),
            200,
            403,
        ),
        (
            json!({ "enabled": true, "vendor": "acme", "priority": 7 }),
            both("acme", 7),
            503,
            503,
        ),
    ] {
        let process = Process {
            identity_plugin: section.clone(),
            ..Process::without_authority("disabled")
        };
        let ask = async |hub: &ClientHub| {
            let facts = status_of_the_resolver(hub).await;
            (
                published(hub).await,
                facts,
                status_of_the_directory(hub).await,
            )
        };

        let seen = Data::new().run_while(&process, ask).await.expect("start");

        assert_eq!(seen, (instances, facts, directory), "{section}");
    }
}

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

    let err = groups_of(&*m.resolver().await, m.tenant, user).await;

    assert_eq!(err.expect_err("no answer").status_code(), 500);
}

/// AM never asks for the gear of the resolver. It needs only the GTS types of its
/// plugins in the types registry, and waits for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn am_starts_when_the_types_registry_has_the_types_of_its_plugins() {
    use Registry::{Elsewhere, InThisProcess};
    use ResolverGear::{Missing, Runs};
    let start = async |resolver: ResolverGear, registry: Registry, limit: &str| {
        let process = Process {
            gts_publication: json!({
                "timeout": limit,
                "retry_backoff": "50ms",
                "retry_backoff_max": "100ms",
            }),
            resolver,
            registry,
            ..Process::without_authority("disabled")
        };
        Data::new().run(&process).await
    };

    let alone = start(Missing, InThisProcess, "60s").await;
    alone.expect("the registry in this process has the types");
    let later = start(Runs, Elsewhere, "60s").await;
    later.expect("the gear of the resolver brings the types");
    let never = start(Missing, Elsewhere, "1s").await;

    let err = never.expect_err("nobody brings the types");
    for (plugin, _) in identity_plugins() {
        assert!(err.contains(plugin.as_ref()), "{err}");
    }
}
