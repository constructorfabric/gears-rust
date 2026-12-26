//! A database with a [`Shape`] and a number of links.

use account_management::Migrator;
use account_management::domain::user_group::model::UserGroupState;
use anyhow::{Context, Result, ensure};
use sea_orm::{ConnectionTrait, DatabaseConnection, FromQueryResult};
use sea_orm_migration::MigratorTrait;
use serde::Serialize;
use toolkit_db::migration_runner::run_migrations_for_testing;
use uuid::Uuid;

use super::population::{Shape, tenant_id};
use super::server::one;

/// The bytes of one link on disk, with both indexes and the temporary files of the
/// index builds. Measured, and rounded up.
const BYTES_PER_LINK: u64 = 320;
/// Everything that does not grow.
const BYTES_OF_THE_REST: u64 = 200 << 20;

/// The disk that a profile with this many links needs.
pub fn expected_bytes(links: u64) -> u64 {
    BYTES_OF_THE_REST + links * BYTES_PER_LINK
}

/// The database after the load.
#[derive(Debug, Serialize, FromQueryResult)]
pub struct Size {
    pub links: i64,
    pub tenants: i64,
    pub groups: i64,
    pub table_mib: i64,
    /// The primary key and the index for a user.
    pub indexes_mib: i64,
}

/// The tables of AM in an empty database.
pub async fn migrate(db: &toolkit_db::Db) -> Result<()> {
    run_migrations_for_testing(db, Migrator::migrations())
        .await
        .map_err(|err| anyhow::anyhow!("migrations: {err}"))?;
    Ok(())
}

/// Fill a migrated database with `shape`, `links` unrelated links and the links
/// of the test users.
///
/// Every user of a busy tenant is in the same number of its groups, so only that
/// number differs between two profiles.
pub async fn fill(db: &DatabaseConnection, shape: &Shape, links: u64) -> Result<Size> {
    let groups_per_user = groups_per_user(shape, links)?;
    insert_tenants(db, shape).await?;
    insert_groups(db, shape).await?;
    let indexes = take_indexes_away(db).await?;
    insert_links(db, shape, groups_per_user).await?;
    for bring_back in indexes {
        db.execute_unprepared(&bring_back).await?;
    }
    db.execute_unprepared("DROP TABLE bench_groups, bench_users")
        .await?;
    // Without it the read has to look into the table for every link, because
    // nobody knows yet that all of them are visible.
    db.execute_unprepared("VACUUM ANALYZE").await?;
    db.execute_unprepared("CHECKPOINT").await?;
    one(
        db,
        "SELECT (SELECT count(*) FROM user_group_memberships) AS links,
                (SELECT count(*) FROM tenants) AS tenants,
                (SELECT count(*) FROM user_groups) AS groups,
                pg_table_size('user_group_memberships') >> 20 AS table_mib,
                pg_indexes_size('user_group_memberships') >> 20 AS indexes_mib",
    )
    .await
}

pub fn groups_per_user(shape: &Shape, links: u64) -> Result<u64> {
    let users = (shape.busy_tenants * shape.users_per_tenant) as u64;
    let groups = links.checked_div(users).unwrap_or(0);
    ensure!(
        groups * users == links && (1..=shape.groups_per_tenant as u64).contains(&groups),
        "the number of links must be a multiple of the {users} users, at most {} times as many: \
         {links}",
        shape.groups_per_tenant
    );
    Ok(groups)
}

async fn insert_tenants(db: &DatabaseConnection, shape: &Shape) -> Result<()> {
    let children = array((1..shape.tenants).map(tenant_id));
    let root = tenant_id(0);
    let nil = Uuid::nil();
    db.execute_unprepared(&format!(
        "INSERT INTO tenants (id, parent_id, name, status, tenant_type_uuid, depth)
         VALUES ('{root}', NULL, 'root', 1, '{nil}', 0);
         INSERT INTO tenants (id, parent_id, name, status, tenant_type_uuid, depth)
         SELECT id, '{root}', 'tenant ' || n, 1, '{nil}', 1
           FROM unnest({children}::uuid[]) WITH ORDINALITY AS child (id, n)"
    ))
    .await
    .context("tenants")?;
    Ok(())
}

/// Store the groups, and the numbers of the groups and users for
/// [`insert_links`].
async fn insert_groups(db: &DatabaseConnection, shape: &Shape) -> Result<()> {
    let groups: Vec<_> = shape.groups().collect();
    let users: Vec<_> = shape.users().collect();
    for (table, rows) in [("bench_groups", groups), ("bench_users", users)] {
        let tenants = array(rows.iter().map(|(tenant, _, _)| tenant));
        let numbers = array(rows.iter().map(|(_, number, _)| number));
        let tenant_ids = array(rows.iter().map(|(tenant, _, _)| tenant_id(*tenant)));
        let ids = array(rows.iter().map(|(_, _, id)| id));
        db.execute_unprepared(&format!(
            "CREATE UNLOGGED TABLE {table} AS
             SELECT * FROM unnest({tenants}::int[], {numbers}::int[], {tenant_ids}::uuid[],
                                  {ids}::uuid[]) AS row (tenant, number, tenant_id, id);
             ANALYZE {table}"
        ))
        .await
        .context(table)?;
    }
    let active = UserGroupState::Active.as_smallint();
    db.execute_unprepared(&format!(
        "INSERT INTO user_groups
             (tenant_id, id, name, name_key, state, version, membership_revision)
         SELECT tenant_id, id, 'group ' || number, 'group ' || number, {active}, 1, 0
           FROM bench_groups"
    ))
    .await
    .context("groups")?;
    Ok(())
}

async fn insert_links(db: &DatabaseConnection, shape: &Shape, groups_per_user: u64) -> Result<()> {
    let of_test_users = shape.test_links();
    let tenants = array(of_test_users.iter().map(|link| link.tenant));
    let groups = array(of_test_users.iter().map(|link| link.group));
    let users = array(of_test_users.iter().map(|link| link.user));
    let groups_per_tenant = shape.groups_per_tenant;
    // All in one transaction, see `wal_level` of the server.
    db.execute_unprepared(&format!(
        "TRUNCATE user_group_memberships;
         INSERT INTO user_group_memberships (tenant_id, group_id, user_id)
         SELECT * FROM unnest({tenants}::uuid[], {groups}::uuid[], {users}::uuid[]);
         INSERT INTO user_group_memberships (tenant_id, group_id, user_id)
         SELECT member.tenant_id, joined.id, member.id
           FROM bench_users member
          CROSS JOIN generate_series(1, {groups_per_user}) step
           JOIN bench_groups joined
             ON joined.tenant = member.tenant
            AND joined.number = (member.number + step) % {groups_per_tenant}"
    ))
    .await
    .context("links")?;
    Ok(())
}

/// Drop every constraint and index of the links, and return the statements that
/// bring them back. The database gives their text, so they are exactly those of
/// the migrations.
async fn take_indexes_away(db: &DatabaseConnection) -> Result<Vec<String>> {
    #[derive(FromQueryResult)]
    struct Definition {
        take: String,
        bring_back: String,
    }
    let constraints = "SELECT format('ALTER TABLE %s DROP CONSTRAINT %I', conrelid::regclass, conname)
                                  AS take,
                              format('ALTER TABLE %s ADD CONSTRAINT %I %s', conrelid::regclass, conname,
                                     pg_get_constraintdef(oid)) AS bring_back
                         FROM pg_constraint
                        WHERE conrelid = 'user_group_memberships'::regclass
                          AND contype IN ('p', 'u', 'f')
                        ORDER BY contype DESC";
    let indexes = "SELECT format('DROP INDEX %s', indexrelid::regclass) AS take,
                          pg_get_indexdef(indexrelid) AS bring_back
                     FROM pg_index
                    WHERE indrelid = 'user_group_memberships'::regclass";
    let mut all = Vec::new();
    for query in [constraints, indexes] {
        // The indexes of the constraints are gone when the others are read.
        let statement = sea_orm::Statement::from_string(sea_orm::DbBackend::Postgres, query);
        for row in db.query_all_raw(statement).await? {
            let Definition { take, bring_back } = Definition::from_query_result(&row, "")?;
            db.execute_unprepared(&take).await?;
            all.push(bring_back);
        }
    }
    Ok(all)
}

/// An array literal of SQL. The type must follow.
fn array<T: std::fmt::Display>(values: impl Iterator<Item = T>) -> String {
    let values: Vec<_> = values.map(|value| value.to_string()).collect();
    format!("'{{{}}}'", values.join(","))
}
