//! The reports gear: loads its configuration at `init` and runs in the role
//! it names.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use authn_resolver_sdk::AuthNResolverClient;
use axum::Router;
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::contracts::DatabaseCapability;
use toolkit::{Gear, GearCtx, RestApiCapability};

use crate::config::{Config, ConfigFile, Role, WorkerTenant};
use crate::migrations::Migrator;
use crate::worker::{
    ReplicaId, SignInFailure, WorkerIdentity, WorkerIdentityError, WorkerSignIn, WorkerStart,
    WorkerWiringError,
};

/// How long one tenant's sign-in may take before it counts as unreachable.
/// The token endpoint client retries a transport error, a timeout or a 429 up
/// to three times (`libs/toolkit-http/src/config.rs:951-960`), and each
/// request waits up to 5 s for the identity provider
/// (`examples/event-broker-expense-reports/service/src/worker/identity.rs:65-68`),
/// so one attempt can run well past 5 s; each attempt is capped at 20 s.
const SIGN_IN_ATTEMPT_BOUND: Duration = Duration::from_secs(20);

/// The variable a worker pod reads its replica id from; without it, the pod
/// is named by its host name.
const REPLICA_ID_VARIABLE: &str = "REPLICA_ID";

/// The reports service. `init` loads and validates `gears.reports.config`, so
/// a configuration the gear cannot run with stops start-up there. Both roles
/// serve the process's probes; the worker role also turns each tenant's
/// report requests into reports and their result events.
///
/// In the worker role, `init` also reads the pod's replica id from
/// `REPLICA_ID`, else the host name, and refuses one that is empty or longer
/// than 64 bytes, naming where it came from; it reads the CA files of the
/// worker's token issuer, and an unreadable one stops start-up, naming its
/// path. `serve` then signs each configured tenant's client in, in
/// configuration order, each attempt bounded by [`SIGN_IN_ATTEMPT_BOUND`]. A
/// tenant whose client does not sign in is logged as one warn line with the
/// tenant, the client id and the kind of failure, never the secret, and the
/// next tenant is still attempted. Once every tenant signed in, `serve`
/// starts the tenants' consumer groups, producers and consumers
/// ([`WorkerStart`]), each as its tenant's identity, and keeps them until the
/// runtime cancels; it then stops the consumers and the outbox and shuts each
/// identity down. When a sign-in or the start fails, it shuts down what
/// started and returns an error naming what failed. The runtime logs that
/// error once as `lifecycle task error` and marks the task stopped
/// (`libs/toolkit/src/lifecycle.rs:376-387`); the process keeps running, and
/// `/readyz` still answers 200, as it does not read the task's status
/// (`libs/toolkit/src/runtime/readiness.rs:378-398`).
///
/// `authn_resolver` is a dependency so its `AuthNResolverClient` is in the
/// `ClientHub` when this gear initializes, and its bearer bridge, the
/// listener's tenant authenticator, is registered. The PDP is remote: the
/// `consumes` wiring reaches authz-resolver at the endpoint the configuration
/// names, or through the Directory.
///
/// The example's contract, the topic and the three event types the events
/// crate declares, is published to the platform registry before `init`; a
/// refused publication stops start-up.
///
/// The reports database, when the configuration names one, is migrated before
/// `init`; both roles migrate the same set of migrations.
#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
#[toolkit::gear(
    name = "reports",
    capabilities = [db, rest, stateful],
    deps = [authn_resolver],
    gts_publication(crates = [event_broker_expense_reports_events]),
    lifecycle(entry = "serve", stop_timeout = "30s")
)]
#[derive(Debug, Default)]
pub struct ReportsGear {
    config: OnceLock<Config>,
    /// Set by `init` in the worker role only.
    sign_in: OnceLock<WorkerSignIn>,
    /// Set by `init` in the worker role only.
    worker: OnceLock<WorkerStart>,
}

impl ReportsGear {
    /// Runs until the runtime cancels. The worker role first signs each
    /// tenant's client in, and when any did not, returns an error once every
    /// tenant was attempted; then it starts the tenants' consumers and
    /// producers, and returns the error of a start that failed.
    pub(crate) async fn serve(self: Arc<Self>, cancel: CancellationToken) -> anyhow::Result<()> {
        let config = self.config.get().ok_or_else(Self::not_initialized)?;
        if config.role() == Role::Api {
            cancel.cancelled().await;
            return Ok(());
        }
        let sign_in = self.sign_in.get().ok_or_else(Self::not_initialized)?;
        let worker = self.worker.get().ok_or_else(Self::not_initialized)?;
        let mut identities = Vec::new();
        let mut failures = Vec::new();
        for tenant in config.worker_tenants() {
            match Self::sign_in_once(sign_in, tenant).await {
                Ok(identity) => identities.push(identity),
                Err(error) => {
                    tracing::warn!(
                        tenant = %error.tenant_id,
                        client_id = %error.client_id,
                        kind = %error.kind,
                        "worker service token refused by the identity provider"
                    );
                    failures.push(error);
                }
            }
        }
        if !failures.is_empty() {
            Self::shut_down(&identities).await;
            return Err(WorkerStartError { failures }.into());
        }
        let started = Self::run_until_cancelled(worker, &identities, &cancel).await;
        Self::shut_down(&identities).await;
        started.map_err(anyhow::Error::from)
    }

    /// Starts the consumers and producers of the signed-in `identities` and
    /// keeps them until `cancel`, then stops them.
    async fn run_until_cancelled(
        worker: &WorkerStart,
        identities: &[WorkerIdentity],
        cancel: &CancellationToken,
    ) -> Result<(), WorkerWiringError> {
        let running = worker.start(identities).await?;
        cancel.cancelled().await;
        running.stop().await;
        Ok(())
    }

    /// One sign-in attempt for `tenant`, bounded by [`SIGN_IN_ATTEMPT_BOUND`];
    /// an elapsed bound is [`SignInFailure::Unreachable`]. Dropping the
    /// attempt drops its token provider, which cancels the provider's task.
    async fn sign_in_once(
        sign_in: &WorkerSignIn,
        tenant: &WorkerTenant,
    ) -> Result<WorkerIdentity, WorkerIdentityError> {
        tokio::time::timeout(SIGN_IN_ATTEMPT_BOUND, sign_in.sign_in(tenant))
            .await
            .unwrap_or_else(|_| {
                Err(WorkerIdentityError {
                    tenant_id: tenant.tenant_id(),
                    client_id: tenant.client_id().to_owned(),
                    kind: SignInFailure::Unreachable,
                })
            })
    }

    /// Stops the token provider of each signed-in identity.
    async fn shut_down(identities: &[WorkerIdentity]) {
        for identity in identities {
            identity.shutdown().await;
        }
    }

    /// This pod's replica id: `REPLICA_ID` when it is set, else the host name.
    /// The error names where the value came from and never quotes it.
    fn replica_id() -> anyhow::Result<ReplicaId> {
        let (source, id) = match std::env::var(REPLICA_ID_VARIABLE) {
            Ok(id) => (REPLICA_ID_VARIABLE, id),
            Err(std::env::VarError::NotPresent) => {
                let host_name = hostname::get()
                    .map_err(|error| anyhow::anyhow!("the host name cannot be read: {error}"))?
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("the host name is not UTF-8"))?;
                ("the host name", host_name)
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                anyhow::bail!("{REPLICA_ID_VARIABLE} is not UTF-8")
            }
        };
        ReplicaId::try_new(id).map_err(|error| anyhow::anyhow!("{source} {error}"))
    }

    fn not_initialized() -> anyhow::Error {
        anyhow::anyhow!("{} gear is not initialized", Self::MODULE_NAME)
    }
}

/// The tenants whose clients did not sign in when the worker role started,
/// each failure in configuration order, joined by `; `.
#[derive(Debug, thiserror::Error)]
#[error(
    "the worker role stopped: {}",
    .failures.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
)]
struct WorkerStartError {
    failures: Vec<WorkerIdentityError>,
}

#[async_trait]
impl Gear for ReportsGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let file: ConfigFile = ctx.config_expanded()?;
        let config = Config::try_from(file)?;
        if config.role() == Role::Worker {
            let replica = Self::replica_id()?;
            let authn = ctx.client_hub().get::<dyn AuthNResolverClient>()?;
            let sign_in =
                WorkerSignIn::new(config.worker_token_issuer(), config.broker_url(), authn)?;
            let worker = WorkerStart::new(ctx.db_required()?.db(), replica);
            self.sign_in
                .set(sign_in)
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
            self.worker
                .set(worker)
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        }
        self.config
            .set(config)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }
}

impl DatabaseCapability for ReportsGear {
    fn migrations(&self) -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations = Migrator::migrations();
        migrations.extend(toolkit_db::outbox::outbox_migrations());
        migrations.extend(event_broker_sdk::producer_registration_migrations());
        migrations
    }
}

impl RestApiCapability for ReportsGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        Ok(router)
    }
}
