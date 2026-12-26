//! A replica of AM with the database of one profile, and the reads it answers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use account_management::domain::user_group::grants::GrantMode;
use account_management::infra::storage::repo_impl::{AmDbProvider, GrantModeRepoImpl};
use account_management::infra::user_group::guard::PublishedGrantGuard;
use anyhow::{Context, Result, anyhow, ensure};
use futures::future::try_join_all;
use identity_resolver_sdk::{PlatformUserGroupReadApi, TenantId, UserGroupId, UserId, UserRef};
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use super::load::{Call, offer};
use super::population::{Shape, TestUser};
use super::report::Profile;
use super::seed;
use super::server::{Server, connect};
use super::statements::{Statements, counted};
use crate::common::grant_authority::reader;
use crate::common::pool;

/// The default number of connections that a gear has.
pub const POOL: u32 = 10;
/// The default of `user_groups.read_timeout_ms`.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Replica {
    pub profile: Profile,
    /// The name of the database.
    pub name: String,
    /// The pool that the reader shares with all other work of the replica.
    pub db: Arc<AmDbProvider>,
    reader: Arc<dyn PlatformUserGroupReadApi>,
}

/// A read that has ended. Its answer was right, or it was an error.
pub struct Read {
    pub error: Option<String>,
    pub sent: Statements,
}

impl Replica {
    /// Create the database, fill it and start the reader as the gear does.
    pub async fn new(server: &Server, shape: &Shape, links: u64) -> Result<Self> {
        let begin = Instant::now();
        let name = format!("links_{links}");
        let dsn = server.database(&name).await;
        let db = pool(&dsn, POOL).await;
        seed::migrate(&db.db()).await?;
        // Before there are groups. Later it would ask a guard about them.
        let grants = PublishedGrantGuard::new(GrantMode::Disabled, READ_TIMEOUT, Vec::new());
        let modes = GrantModeRepoImpl::new(Arc::clone(&db));
        let cancel = CancellationToken::new();
        grants.start(&ClientHub::new(), &modes, &cancel).await?;
        let admin = connect(&dsn).await?;
        let size = seed::fill(&admin, shape, links).await?;
        let seconds_to_load = begin.elapsed().as_secs_f64();

        let reader = reader(&db, &Arc::new(grants), READ_TIMEOUT);
        admin.close().await?;
        Ok(Self {
            profile: Profile {
                links,
                size,
                seconds_to_load,
            },
            name,
            db,
            reader,
        })
    }

    /// Every user gets exactly the groups of the seed, with one statement.
    pub async fn verify(&self, users: &[TestUser]) -> Result<()> {
        for user in users {
            let (answer, sent) = counted(ask(&*self.reader, user)).await;
            compare(user, answer.map_err(|err| anyhow!("{err:?}"))?)?;
            ensure!(sent.count == 1, "{} statements for one read", sent.count);
        }
        Ok(())
    }

    /// Offer reads of the users in turn. Every answer is compared with the seed,
    /// after the last one has come, so that the comparison takes no time from the
    /// reads. A wrong answer is an error.
    pub async fn offer_reads(
        &self,
        users: &Arc<[TestUser]>,
        rate: u32,
        window: Duration,
    ) -> Result<Vec<Call<Read>>> {
        let (reader, asked) = (Arc::clone(&self.reader), Arc::clone(users));
        let calls = offer(rate, window, move |number| {
            let (reader, asked) = (Arc::clone(&reader), Arc::clone(&asked));
            async move { counted(ask(&*reader, &asked[number % asked.len()])).await }
        });
        let calls = calls.await?.into_iter().enumerate();
        let compared = calls.map(|(number, call)| {
            call.try_map(|(answer, sent)| {
                let error = match answer {
                    Ok(groups) => {
                        compare(&users[number % users.len()], groups)?;
                        None
                    }
                    Err(err) => Some(format!("{err:?}")),
                };
                Ok(Read { error, sent })
            })
        });
        compared.collect()
    }

    /// The pool opens a connection when it needs one. That must not happen
    /// during a measurement.
    pub async fn open_every_connection(&self) -> Result<()> {
        let together = Arc::new(Barrier::new(POOL as usize));
        let open = (0..POOL).map(|_| {
            let together = Arc::clone(&together);
            hold_a_connection(&self.db, async move {
                together.wait().await;
            })
        });
        let opened = try_join_all(open).await;
        opened.context("open every connection of the pool")?;
        Ok(())
    }
}

/// Keep a connection of the pool until `work` is done. AM's own error says only
/// "service unavailable" when there is none, because its clients may not know
/// more. Here the error of the driver comes out as it is.
pub async fn hold_a_connection(
    db: &AmDbProvider,
    work: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let db = db.db();
    let held = db.transaction_ref_mapped(|_| {
        Box::pin(async {
            work.await;
            Ok::<_, anyhow::Error>(())
        })
    });
    held.await
}

async fn ask(
    reader: &dyn PlatformUserGroupReadApi,
    user: &TestUser,
) -> Result<Vec<UserGroupId>, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    let subject = UserRef::new(TenantId(user.tenant), UserId(user.id));
    reader.get_direct_group_ids(&ctx, subject).await
}

/// Fail if the answer is not the seed: the numbers would be worth nothing. The
/// contract promises no order, but each group only once.
pub fn compare(user: &TestUser, answer: Vec<UserGroupId>) -> Result<()> {
    let mut answer: Vec<_> = answer.into_iter().map(|group| group.0).collect();
    answer.sort_unstable();
    if answer != user.groups {
        let right = |group| user.groups.binary_search(group).is_ok();
        let found = answer.iter().filter(|group| right(group)).count();
        anyhow::bail!(
            "wrong answer for a user with {} groups: {found} of them and {} others",
            user.groups.len(),
            answer.len() - found
        );
    }
    Ok(())
}
