//! What else goes on while the reads are measured. It is the same for every
//! profile.

use std::sync::Arc;
use std::time::Duration;

use account_management::infra::storage::repo_impl::AmDbProvider;
use anyhow::Result;
use sea_orm::{ConnectionTrait, DatabaseConnection};
use sea_orm_migration::MigratorTrait;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, connect_db};

use super::server::{Server, connect};

/// How long one piece of other work keeps a connection of the pool.
const CONNECTION_IS_BUSY: Duration = Duration::from_millis(20);
/// The links in Resource Group.
const RG_LINKS: u32 = 300_000;
const RG_GROUPS: u32 = 3_000;
/// Between two lookups in Resource Group, 500 per second.
const RG_LOOKUP_EVERY: Duration = Duration::from_millis(2);
/// Between two links that are added to Resource Group and removed again, 100 per
/// second.
const RG_CHANGE_EVERY: Duration = Duration::from_millis(10);

/// Work that goes on until it is stopped.
pub struct Background {
    stop: CancellationToken,
    tasks: Vec<JoinHandle<Result<()>>>,
}

impl Background {
    pub fn none() -> Self {
        Self {
            stop: CancellationToken::new(),
            tasks: Vec::new(),
        }
    }

    /// As many tasks as the pool has connections take one connection after the
    /// other. So a read always finds the pool empty and has to wait in the queue
    /// with them.
    pub fn busy_pool(db: &Arc<AmDbProvider>, connections: u32) -> Self {
        let mut background = Self::none();
        for _ in 0..connections {
            let db = Arc::clone(db);
            background.repeat(None, move |_| {
                let db = Arc::clone(&db);
                async move {
                    let work = db.transaction(|_| {
                        Box::pin(async {
                            tokio::time::sleep(CONNECTION_IS_BUSY).await;
                            Ok(())
                        })
                    });
                    Ok(work.await?)
                }
            });
        }
        background
    }

    /// Lookups and changes at a fixed rate.
    pub fn resource_group(rg: &ResourceGroup) -> Self {
        let mut background = Self::none();
        let db = rg.db.clone();
        background.repeat(Some(RG_LOOKUP_EVERY), move |number| {
            execute(db.clone(), lookup(number))
        });
        let db = rg.db.clone();
        background.repeat(Some(RG_CHANGE_EVERY), move |number| {
            execute(db.clone(), change(number))
        });
        background
    }

    /// `work` gets the number of the repetition.
    fn repeat<F>(&mut self, every: Option<Duration>, work: impl Fn(u32) -> F + Send + 'static)
    where
        F: Future<Output = Result<()>> + Send,
    {
        let stop = self.stop.clone();
        self.tasks.push(tokio::spawn(async move {
            let mut tick = every.map(tokio::time::interval);
            for number in 0.. {
                if stop.is_cancelled() {
                    break;
                }
                if let Some(tick) = &mut tick {
                    tick.tick().await;
                }
                work(number).await?;
            }
            Ok(())
        }));
    }

    /// Fails if a piece of the work has failed: then the measurement had less to
    /// compete with.
    pub async fn stop(self) -> Result<()> {
        self.stop.cancel();
        for task in self.tasks {
            task.await??;
        }
        Ok(())
    }
}

async fn execute(db: DatabaseConnection, statement: String) -> Result<()> {
    db.execute_unprepared(&statement).await?;
    Ok(())
}

/// The groups of a user, as the listing of Resource Group reads them.
fn lookup(number: u32) -> String {
    let resource = number % RG_LINKS;
    format!(
        "SELECT * FROM resource_group_membership
          WHERE resource_id = md5('resource {resource}')::uuid::text
          ORDER BY group_id DESC LIMIT 26"
    )
}

fn change(number: u32) -> String {
    let group = format!("md5('group {}')::uuid", number % RG_GROUPS);
    format!(
        "INSERT INTO resource_group_membership (group_id, gts_type_id, resource_id)
         SELECT id, gts_type_id, 'new' FROM resource_group WHERE id = {group};
         DELETE FROM resource_group_membership WHERE group_id = {group} AND resource_id = 'new'"
    )
}

/// The tables of Resource Group in a database of their own on the same server.
pub struct ResourceGroup {
    db: DatabaseConnection,
}

impl ResourceGroup {
    pub async fn new(server: &Server) -> Result<Self> {
        let dsn = server.database("resource_group").await;
        let migrated = connect_db(&dsn, ConnectOpts::default()).await?;
        let migrations = resource_group::infra::storage::migrations::Migrator::migrations();
        run_migrations_for_testing(&migrated, migrations)
            .await
            .map_err(|err| anyhow::anyhow!("migrations of Resource Group: {err}"))?;
        let db = connect(&dsn).await?;
        db.execute_unprepared(&format!(
            "INSERT INTO gts_type (schema_id) VALUES ('benchmark');
             INSERT INTO resource_group (id, gts_type_id, name, tenant_id)
             SELECT md5('group ' || n)::uuid, gts_type.id, 'group ' || n, md5('tenant')::uuid
               FROM gts_type, generate_series(0, {RG_GROUPS} - 1) n
              WHERE schema_id = 'benchmark';
             INSERT INTO resource_group_membership (group_id, gts_type_id, resource_id)
             SELECT md5('group ' || n % {RG_GROUPS})::uuid, gts_type.id,
                    md5('resource ' || n)::uuid::text
               FROM gts_type, generate_series(0, {RG_LINKS} - 1) n
              WHERE schema_id = 'benchmark'"
        ))
        .await?;
        db.execute_unprepared("VACUUM ANALYZE").await?;
        Ok(Self { db })
    }
}
