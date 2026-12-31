//! The reports gear: loads its configuration at `init` and runs in the role
//! it names.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authn_resolver_sdk::AuthNResolverApi;
use authz_resolver_sdk::PolicyEnforcer;
use axum::Router;
use event_broker_sdk::rest::{RestBroker, RestTls};
use event_broker_sdk::{EventBrokerApi, GtsInstanceId, gts_id};
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::contracts::DatabaseCapability;
use toolkit::{Gear, GearCtx, Healthcheck, RestApiCapability};
use toolkit_db::legacy::DBProvider;

use crate::api;
use crate::config::{Config, ConfigFile, Role, WorkerTenant};
use crate::domain::{PERSISTED_WITHIN, ReportReads, ReportSubmissions};
use crate::migrations::Migrator;
use crate::worker::{
    ReplicaId, StartAttempts, StartState, WorkerIdentity, WorkerReadiness, WorkerSignIn,
    WorkerStart,
};

/// The variable a worker pod reads its replica id from; without it, the pod
/// is named by its host name.
const REPLICA_ID_VARIABLE: &str = "REPLICA_ID";

/// The reports service. `init` loads and validates `gears.reports.config`, so
/// a configuration the gear cannot run with stops start-up there. Both roles
/// serve the process's probes; the api role also serves the report routes, and
/// the worker role turns each tenant's report requests into reports and their
/// result events.
///
/// In the api role, `POST /reports/v1/reports` takes a user's travel and meal
/// amounts and publishes them as a report request that user owns, under the
/// user's own context: the broker client forwards the user's bearer, so the
/// broker authenticates the user again and its policy decides as the user
/// ([`ReportSubmissions`]). It answers 202 with the new report's id once the
/// broker answered; the api role writes nothing to the database. The client
/// asks the broker to hold its answer until the request is stored, for up to
/// 5 s, and gives up 5 s after that, so a broker that never answers is
/// answered 503 within about 10 s, inside the 30 s request deadline of the
/// committed configuration (`oop_http.request_limits`).
///
/// Also in the api role, `GET /reports/v1/reports/{report_id}` answers the
/// caller's own report from the reports database the worker writes
/// ([`ReportReads`]): the remote PDP is asked first, at the caller's tenant,
/// and its scope bounds the query; another user's report is answered as a
/// missing one. `GET /reports/v1/reports` lists the caller's own reports from
/// the same database, newest first, at most 20 a page, asked of the PDP the
/// same way ([`ReportReads`]). `GET /reports/v1/tenant-activity` answers how
/// many reports were completed in the caller's tenant, every user's counted,
/// from the same database, asked of the PDP the same way and bounded to the
/// caller's tenant ([`ReportReads`]).
///
/// Also in the api role, `GET /reports/v1/feed?since=<as_of>` streams the caller's browser feed as
/// server-sent events: her ready reports and her tenant's completions stored from `since` less 5 s
/// on, `since` being the `as_of` of the list the page read first, or, given a `Last-Event-ID`
/// frame `id`, from that frame on; where the broker refuses that
/// position, from the earliest event it holds, after a `cursor_reset` frame. Each feed creates two
/// consumer groups at the broker and runs two consumers in them under the caller's own context,
/// through the same broker client as the submit route; when the response ends (its lifetime ran
/// out, the page closed it, or the connection broke), both consumers are stopped and both groups
/// deleted. Each feed ends `feed_max_lifetime_secs` of the configuration after it opened, 240 s by
/// default, with no error frame, so its broker calls stay inside the life of the token it opened
/// with, as long as the lifetime is at most the token's lifespan less 30 s and the page opened the
/// feed with a fresh token; the page opens it again with a fresh token and a `Last-Event-ID`
/// frame `id`. An api serves at most 32 feeds at once: an open past that answers 429 naming the
/// cap and creates nothing at the broker. The route has no request deadline.
///
/// Also in the api role, `GET /reports/v1/sign-in` answers the settings the
/// page signs users in with, `sign_in` of the configuration: the identity
/// provider's base URL as written, the realm and the page's public client.
/// The route is anonymous, as the page reads it before any user signed in,
/// and none of the settings is a secret.
///
/// In the worker role, `init` also reads the pod's replica id from
/// `REPLICA_ID`, else the host name, and refuses one that is empty or longer
/// than 64 bytes, naming where it came from. `post_init` reads the CA files of
/// the worker's token issuer, and an unreadable one stops start-up, naming its
/// path. `serve` then starts the worker ([`StartAttempts`]): it signs each
/// configured tenant's client in, in configuration order, and once every tenant
/// signed in, starts the tenants' consumer groups and producers, then one
/// supervised consumer per tenant ([`WorkerStart`]), each as its tenant's
/// identity. A tenant whose client does not sign in is logged as one warn line
/// with the tenant, the client id and the kind of failure, never the secret,
/// and the next tenant is still attempted. A failed attempt is logged with the
/// wait before the next, 1 s doubling up to 30 s; a tenant that signed in stays
/// signed in, and attempts go on until the start-up runs or the runtime
/// cancels, so `serve` returns no error for a failed start-up and the runtime
/// logs no `lifecycle task error`. A consumer that does not join its group
/// within 20 s, or that joined and then fails 8 re-join attempts in a row (the
/// broker down for about 9 to 18 s while it refuses connections), is stopped and
/// started again, and the worker is Unhealthy until it joined again; a consumer
/// start that fails is tried again after a wait of 1 s, doubling up to 30 s.
/// `serve` keeps the started worker until the runtime cancels; it then stops
/// the consumers and the outbox and shuts each identity down. The cancel ends a
/// sign-in and every wait between attempts at once; a wiring start under way is
/// given 10 s to finish and is dropped then, and a cancel during the start-up
/// shuts down the identities signed in so far. A stop during a sign-in or
/// between attempts ends within seconds; while the broker answers or refuses
/// connections, the whole stop ends within the gear's stop timeout, 30 s
/// (`libs/toolkit/src/lifecycle.rs:430-446`). A stop against a broker that
/// accepts connections and never answers, of a consumer with a broker request
/// in flight, can last until the runtime aborts the task at that timeout: each
/// broker request waits up to the broker client's 35 s request timeout
/// (`gears/system/event-broker/event-broker-sdk/src/rest/client.rs:54-56`,
/// `:139`), and a consumer whose stop was cut short keeps running until the
/// process exits.
///
/// The worker role's healthcheck ([`WorkerReadiness`]) is Unhealthy until every
/// tenant consumer joined its group, so also while a consumer that never
/// joined, or that cannot re-join, is started again: until then `/readyz`
/// answers 503 and the Directory lists the instance as `registered`, then 200
/// and `healthy`.
///
/// After client wiring, `post_init` uses the local or remote `AuthNResolverApi`
/// to supply the api listener's bearer authenticator or the worker's first-token
/// check. The remote PDP is reached at its configured endpoint or through the Directory.
///
/// The example's contract, the topic and the three event types the events
/// crate declares, is published to the platform registry before `init`; a
/// refused publication stops start-up.
///
/// The reports database, when the configuration names one, is migrated before
/// `init`; both roles migrate the same set of migrations.
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
#[toolkit::gear(
    name = "reports",
    capabilities = [db, rest, stateful],
    gts_publication(crates = [reports_sdk]),
    lifecycle(entry = "serve", stop_timeout = "30s")
)]
#[derive(Debug, Default)]
pub struct ReportsGear {
    config: OnceLock<Config>,
    /// Set by `init` in the api role only; the submit route's state.
    submissions: OnceLock<Arc<ReportSubmissions>>,
    /// Set by `init` in the api role only; the read route's state.
    reads: OnceLock<Arc<ReportReads>>,
    /// Set by `init` in the api role only; the broker client the submit and
    /// the feed routes share.
    broker: OnceLock<ApiBroker>,
    /// Bound after `AuthN` proxy wiring in the worker role only.
    sign_in: OnceLock<WorkerSignIn>,
    /// Set by `init` in the worker role only.
    worker: OnceLock<WorkerStart>,
    /// Set by `init` in the worker role only; the worker role's healthcheck.
    readiness: OnceLock<Arc<WorkerReadiness>>,
    /// Test-only: keeps tests independent of the host name.
    #[cfg(test)]
    replica_id_override: Option<ReplicaId>,
}

/// Picks the replica id: the environment value when it is set, else the host
/// name, which is read only then. The error names where the value came from
/// and never quotes it.
fn resolve_replica_id(
    env: Result<String, std::env::VarError>,
    host_name: impl FnOnce() -> std::io::Result<std::ffi::OsString>,
) -> anyhow::Result<ReplicaId> {
    let (source, id) = match env {
        Ok(id) => (REPLICA_ID_VARIABLE, id),
        Err(std::env::VarError::NotPresent) => {
            let host_name = host_name()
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

/// The api role's broker client, which the submit and the feed routes share;
/// its `Debug` names no more, since the client has none.
struct ApiBroker(Arc<dyn EventBrokerApi>);

impl std::fmt::Debug for ApiBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiBroker").finish_non_exhaustive()
    }
}

impl ReportsGear {
    /// Runs until the runtime cancels. The worker role runs its start-up in
    /// place as a taskward worker ([`StartAttempts`]): one attempt per pass,
    /// and after a failed one the backoff as the worker's sleep, until an
    /// attempt started the worker; the worker then idles until the cancel,
    /// which ends a sign-in or a wait at once and gives a wiring start 10 s.
    /// Once cancelled, it stops the worker if it started
    /// ([`crate::worker::RunningWorker::stop`], which states the stop's
    /// arithmetic) and shuts each signed-in identity down. How long a stop
    /// takes in each case is in the gear's doc ([`ReportsGear`]).
    pub(crate) async fn serve(self: Arc<Self>, cancel: CancellationToken) -> anyhow::Result<()> {
        let config = self.config.get().ok_or_else(Self::not_initialized)?;
        if config.role() == Role::Api {
            cancel.cancelled().await;
            return Ok(());
        }
        let sign_in = self.sign_in.get().ok_or_else(Self::not_initialized)?;
        let worker = self.worker.get().ok_or_else(Self::not_initialized)?;
        let readiness = self.readiness.get().ok_or_else(Self::not_initialized)?;
        let mut state = StartState::default();
        StartAttempts::new(
            sign_in,
            worker,
            readiness,
            config.worker_tenants(),
            &mut state,
        )
        .into_worker(cancel)
        .run()
        .await;
        if let Some(running) = state.running.take() {
            running.stop().await;
        }
        Self::shut_down(&state.identities).await;
        Ok(())
    }

    /// Stops the token provider of each signed-in identity.
    async fn shut_down(identities: &[Arc<WorkerIdentity>]) {
        for identity in identities {
            identity.shutdown().await;
        }
    }

    /// This pod's replica id: `REPLICA_ID` when it is set, else the host name.
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn replica_id(&self) -> anyhow::Result<ReplicaId> {
        #[cfg(test)]
        if let Some(id) = &self.replica_id_override {
            return Ok(id.clone());
        }
        resolve_replica_id(std::env::var(REPLICA_ID_VARIABLE), hostname::get)
    }

    /// The example's topic, which the browser feed consumes.
    fn topic() -> GtsInstanceId {
        GtsInstanceId::new(
            gts_id!("cf.core.events.topic.v1~"),
            "fabrikam.finance.reports.events.v1",
        )
    }

    /// The process's inter-process TLS settings (`tls.*`), under which both
    /// roles reach the broker: a `broker_url` they refuse stops start-up, in
    /// `init` for the api role and in `post_init` for the worker role.
    fn broker_tls(ctx: &GearCtx) -> RestTls {
        ctx.client_tls()
            .map_or_else(RestTls::default, RestTls::process)
    }

    fn not_initialized() -> anyhow::Error {
        anyhow::anyhow!("{} gear is not initialized", Self::MODULE_NAME)
    }
}

#[async_trait]
impl Gear for ReportsGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let file: ConfigFile = ctx.config_expanded()?;
        let config = Config::try_from(file)?;
        if config.role() == Role::Api {
            // No token provider: each call carries its caller's own bearer.
            let broker: Arc<dyn EventBrokerApi> = Arc::new(
                RestBroker::new(config.broker_url().as_str())?
                    .with_tls(Self::broker_tls(ctx))?
                    .with_sync_wait(PERSISTED_WITHIN)?,
            );
            self.submissions
                .set(Arc::new(ReportSubmissions::new(Arc::clone(&broker))))
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
            self.broker
                .set(ApiBroker(broker))
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
            // The PDP client is wired after `init`, so the enforcer finds it
            // in the hub at each call.
            let enforcer = PolicyEnforcer::from_hub(ctx.client_hub());
            let db = DBProvider::new(ctx.db_required()?.db());
            self.reads
                .set(Arc::new(ReportReads::new(enforcer, db)))
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        }
        if config.role() == Role::Worker {
            let replica = self.replica_id()?;
            let tenants = config
                .worker_tenants()
                .iter()
                .map(WorkerTenant::tenant_id)
                .collect();
            let readiness = Arc::new(WorkerReadiness::new(replica.clone(), tenants));
            let worker = WorkerStart::new(ctx.db_required()?.db(), replica, Arc::clone(&readiness));
            self.worker
                .set(worker)
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
            self.readiness
                .set(readiness)
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        }
        self.config
            .set(config)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }

    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let config = self.config.get().ok_or_else(Self::not_initialized)?;
        let hub = ctx.client_hub();
        match config.role() {
            Role::Api => {
                // Keep an explicit authenticator or the one a local resolver installed.
                authn_resolver_sdk::publish_bearer_authenticator(&hub)?;
            }
            Role::Worker => {
                let authn = hub.get::<dyn AuthNResolverApi>()?;
                let sign_in =
                    WorkerSignIn::new(config.worker_token_issuer(), config.broker_url(), authn)?
                        .with_broker_tls(Self::broker_tls(ctx))?;
                self.sign_in
                    .set(sign_in)
                    .map_err(|_| anyhow::anyhow!("{} sign-in already bound", Self::MODULE_NAME))?;
            }
        }
        Ok(())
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
    /// The report routes, the feed route and the sign-in settings route in
    /// the api role; none in the worker role, whose listener serves only the
    /// probes.
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let config = self.config.get().ok_or_else(Self::not_initialized)?;
        match config.role() {
            Role::Api => {
                let submissions = self.submissions.get().ok_or_else(Self::not_initialized)?;
                let reads = self.reads.get().ok_or_else(Self::not_initialized)?;
                let broker = self.broker.get().ok_or_else(Self::not_initialized)?;
                Ok(api::register_routes(
                    router,
                    openapi,
                    Arc::clone(submissions),
                    Arc::clone(reads),
                    config,
                    Arc::clone(&broker.0),
                    Self::topic(),
                ))
            }
            Role::Worker => Ok(router),
        }
    }

    /// The worker role's [`WorkerReadiness`]; none in the api role, whose
    /// listener's own readiness suffices.
    fn healthcheck(&self, _ctx: &GearCtx) -> Option<Arc<dyn Healthcheck>> {
        self.readiness
            .get()
            .map(|readiness| Arc::clone(readiness) as Arc<dyn Healthcheck>)
    }
}

#[cfg(test)]
#[path = "gear_tests.rs"]
mod gear_tests;
