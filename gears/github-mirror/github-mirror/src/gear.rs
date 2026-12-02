use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use async_trait::async_trait;
use axum::Router;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::contracts::RunnableCapability;
use toolkit::{ClientHub, Gear, GearCtx, Healthcheck, HealthcheckResult, RestApiCapability};
use tracing::{info, warn};

use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use credstore_sdk::{CredStoreClientV1, SecretRef};
use github_mirror_sdk::GithubMirrorClientV1;
use toolkit_security::SecurityContext;
use toolkit_utils::SecretString;
use uuid::Uuid;

use crate::api::rest::routes;
use crate::config::GithubMirrorConfig;
use crate::domain::error::DomainError;
use crate::domain::local_client::LocalClient;
use crate::domain::ports::github::{GithubPort, GithubPortFactory, GithubTokenSecret};
use crate::domain::service::{ACTIVE_SYNC_TOUCH_EVERY, SWEEP_AGAIN_AFTER, Service, ServiceConfig};
use crate::domain::sync::SyncPoolRunner;
use crate::infra::github::cache::HttpCache;
use crate::infra::github::client::{GithubClient, TokenSource};
use crate::infra::storage::fs_cache::FilesystemHttpCache;
use crate::infra::storage::sea_orm_repo::{
    SeaOrmActiveSyncRepository, SeaOrmArtifactRepository, SeaOrmBranchRepository,
    SeaOrmCheckRunRepository, SeaOrmCommentRepository, SeaOrmCommitCommentRepository,
    SeaOrmCommitFileRepository, SeaOrmCommitRepository, SeaOrmCommitStatusRepository,
    SeaOrmContributorRepository, SeaOrmConversationRepository, SeaOrmDeploymentRepository,
    SeaOrmEntityFingerprintRepository, SeaOrmHttpCache, SeaOrmIssueEventRepository,
    SeaOrmIssueReactionRepository, SeaOrmIssueRepository, SeaOrmIssueTimelineRepository,
    SeaOrmLabelRepository, SeaOrmMilestoneRepository, SeaOrmPullRequestCommitRepository,
    SeaOrmPullRequestFileRepository, SeaOrmPullRequestRepository, SeaOrmReleaseRepository,
    SeaOrmRepoRepository, SeaOrmRepoSyncStatusRepository, SeaOrmReviewCommentRepository,
    SeaOrmReviewRepository, SeaOrmReviewThreadRepository, SeaOrmSyncSessionRepository,
    SeaOrmSyncWatermarkRepository, SeaOrmSyncWriter, SeaOrmTagRepository,
    SeaOrmWorkflowJobRepository, SeaOrmWorkflowRepository, SeaOrmWorkflowRunRepository,
};
use crate::infra::telemetry_sink::JsonlTelemetrySink;

type ConcreteService = Service;
type ClientsBySecret = HashMap<(Uuid, Uuid, String), Weak<GithubClient>>;

struct CredstoreToken {
    credstore: Arc<dyn CredStoreClientV1>,
    reader: SecurityContext,
    secret: GithubTokenSecret,
    key: SecretRef,
}

impl CredstoreToken {
    fn new(
        hub: &ClientHub,
        caller: &SecurityContext,
        secret: GithubTokenSecret,
    ) -> Result<Self, DomainError> {
        let credstore = hub.get::<dyn CredStoreClientV1>().map_err(|e| {
            DomainError::internal(format!("failed to get the credential store: {e}"))
        })?;
        let key = SecretRef::new(secret.key.clone())
            .map_err(|e| DomainError::internal(format!("invalid github_token_secret key: {e}")))?;
        let reader = caller_in_tenant(caller, secret.tenant_id)?;
        Ok(Self {
            credstore,
            reader,
            secret,
            key,
        })
    }
}

fn caller_in_tenant(
    caller: &SecurityContext,
    tenant_id: Uuid,
) -> Result<SecurityContext, DomainError> {
    if caller.subject_tenant_id() == tenant_id {
        return Ok(caller.clone());
    }
    let mut reader = SecurityContext::builder()
        .subject_id(caller.subject_id())
        .subject_tenant_id(tenant_id)
        .token_scopes(caller.token_scopes().to_vec());
    if let Some(subject_type) = caller.subject_type() {
        reader = reader.subject_type(subject_type);
    }
    if let Some(token) = caller.bearer_token() {
        reader = reader.bearer_token(token.clone());
    }
    reader.build().map_err(|e| {
        DomainError::internal(format!(
            "the caller cannot be placed in the secret's tenant: {e}"
        ))
    })
}

struct CredstoreGithubPorts {
    hub: Arc<ClientHub>,
    api_base_url: String,
    http_cache: Arc<dyn HttpCache>,
    request_permits: Arc<Semaphore>,
    max_concurrent_requests: NonZeroUsize,
    clients: Mutex<ClientsBySecret>,
}

impl GithubPortFactory for CredstoreGithubPorts {
    fn with_token_secret(
        &self,
        ctx: &SecurityContext,
        secret: &GithubTokenSecret,
    ) -> Result<Arc<dyn GithubPort>, DomainError> {
        let key = (ctx.subject_id(), secret.tenant_id, secret.key.clone());
        if let Some(client) = lock(&self.clients).get(&key).and_then(Weak::upgrade) {
            return Ok(client);
        }
        let client = GithubClient::with_cache(
            self.api_base_url.clone(),
            None,
            Arc::clone(&self.http_cache),
        )?
        .with_shared_request_permits(
            Arc::clone(&self.request_permits),
            self.max_concurrent_requests,
        );
        client.set_token_source(Arc::new(CredstoreToken::new(
            &self.hub,
            ctx,
            secret.clone(),
        )?))?;
        let client = Arc::new(client);
        let mut clients = lock(&self.clients);
        clients.retain(|_, client| client.strong_count() > 0);
        if let Some(existing) = clients.get(&key).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        clients.insert(key, Arc::downgrade(&client));
        Ok(client)
    }
}

#[async_trait]
impl TokenSource for CredstoreToken {
    async fn token(&self) -> Result<Option<SecretString>, DomainError> {
        github_token(
            self.credstore.as_ref(),
            &self.reader,
            &self.secret,
            &self.key,
        )
        .await
        .map_err(|e| DomainError::internal(e.to_string()))
    }
}

async fn github_token(
    credstore: &dyn CredStoreClientV1,
    reader: &SecurityContext,
    secret: &GithubTokenSecret,
    key: &SecretRef,
) -> anyhow::Result<Option<SecretString>> {
    let found = credstore
        .get(reader, key)
        .await
        .map_err(|e| {
            anyhow::anyhow!("failed to read the GitHub token from the credential store: {e}")
        })?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the credential store has no secret `{}` for tenant {}",
                secret.key,
                secret.tenant_id
            )
        })?;
    let token = std::str::from_utf8(found.value.as_bytes())
        .map_err(|e| anyhow::anyhow!("the GitHub token secret is not UTF-8: {e}"))?;
    Ok((!token.is_empty()).then(|| SecretString::new(token)))
}

// This attribute is the one place the gear's name is written:
// `service::GEAR_NAME` aliases the `MODULE_NAME` const it generates.
#[toolkit::gear(
    name = "github-mirror",
    deps = [authz_resolver, credstore],
    capabilities = [rest, db, stateful]
)]
#[derive(Default)]
pub struct GithubMirrorGear {
    service: OnceLock<Arc<ConcreteService>>,
    sync_cancel_token: Mutex<Option<CancellationToken>>,
    sync_handle: Mutex<Option<JoinHandle<()>>>,
}

impl toolkit::contracts::DatabaseCapability for GithubMirrorGear {
    fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
        use sea_orm_migration::MigratorTrait;
        crate::infra::storage::migrations::Migrator::migrations()
    }
}

#[async_trait]
impl Gear for GithubMirrorGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: GithubMirrorConfig = ctx.config_or_default()?;
        // Fails startup on a malformed or non-HTTP base URL rather than
        // letting every later fetch build garbage requests from it.
        cfg.resolved_api_base_url()
            .map_err(|e| anyhow::anyhow!("invalid github-mirror config: {e}"))?;
        // Same reason for the default scope: a deployment that collects nothing
        // should fail to start, not fail the first sync someone asks for.
        cfg.scope
            .validate()
            .map_err(|e| anyhow::anyhow!("invalid github-mirror config: {e}"))?;
        info!(gear = Self::MODULE_NAME, api_base_url = %cfg.api_base_url, "Initializing gear");

        let db = Arc::new(ctx.db_required()?);
        let repo = Arc::new(SeaOrmRepoRepository::new(Arc::clone(&db)));
        let issues = Arc::new(SeaOrmIssueRepository::new(Arc::clone(&db)));
        let pull_requests = Arc::new(SeaOrmPullRequestRepository::new(Arc::clone(&db)));
        let commits = Arc::new(SeaOrmCommitRepository::new(Arc::clone(&db)));
        let comments = Arc::new(SeaOrmCommentRepository::new(Arc::clone(&db)));
        let review_comments = Arc::new(SeaOrmReviewCommentRepository::new(Arc::clone(&db)));
        let reviews = Arc::new(SeaOrmReviewRepository::new(Arc::clone(&db)));
        let labels = Arc::new(SeaOrmLabelRepository::new(Arc::clone(&db)));
        let milestones = Arc::new(SeaOrmMilestoneRepository::new(Arc::clone(&db)));
        let releases = Arc::new(SeaOrmReleaseRepository::new(Arc::clone(&db)));
        let branches = Arc::new(SeaOrmBranchRepository::new(Arc::clone(&db)));
        let contributors = Arc::new(SeaOrmContributorRepository::new(Arc::clone(&db)));
        let workflow_runs = Arc::new(SeaOrmWorkflowRunRepository::new(Arc::clone(&db)));
        let pull_request_files = Arc::new(SeaOrmPullRequestFileRepository::new(Arc::clone(&db)));
        let tags = Arc::new(SeaOrmTagRepository::new(Arc::clone(&db)));
        let commit_files = Arc::new(SeaOrmCommitFileRepository::new(Arc::clone(&db)));
        let review_threads = Arc::new(SeaOrmReviewThreadRepository::new(Arc::clone(&db)));
        let conversations = Arc::new(SeaOrmConversationRepository::new(Arc::clone(&db)));
        let commit_comments = Arc::new(SeaOrmCommitCommentRepository::new(Arc::clone(&db)));
        let issue_events = Arc::new(SeaOrmIssueEventRepository::new(Arc::clone(&db)));
        let deployments = Arc::new(SeaOrmDeploymentRepository::new(Arc::clone(&db)));
        let artifacts = Arc::new(SeaOrmArtifactRepository::new(Arc::clone(&db)));
        let workflows = Arc::new(SeaOrmWorkflowRepository::new(Arc::clone(&db)));
        let pull_request_commits =
            Arc::new(SeaOrmPullRequestCommitRepository::new(Arc::clone(&db)));
        let commit_statuses = Arc::new(SeaOrmCommitStatusRepository::new(Arc::clone(&db)));
        let workflow_jobs = Arc::new(SeaOrmWorkflowJobRepository::new(Arc::clone(&db)));
        let issue_reactions = Arc::new(SeaOrmIssueReactionRepository::new(Arc::clone(&db)));
        let check_runs = Arc::new(SeaOrmCheckRunRepository::new(Arc::clone(&db)));
        let issue_timeline = Arc::new(SeaOrmIssueTimelineRepository::new(Arc::clone(&db)));
        let sync_sessions = Arc::new(SeaOrmSyncSessionRepository::new(Arc::clone(&db)));
        let repo_sync_status = Arc::new(SeaOrmRepoSyncStatusRepository::new(Arc::clone(&db)));
        // Conditional requests: a stored ETag replayed as If-None-Match turns a
        // repeat sync into 304s, which GitHub does not charge against the rate
        // limit (#4630).
        let http_cache: Arc<dyn HttpCache> = match cfg.cache_dir {
            Some(dir) => Arc::new(FilesystemHttpCache::new(dir, cfg.cache_compression)),
            None => Arc::new(SeaOrmHttpCache::new(Arc::clone(&db), cfg.cache_compression)),
        };
        let request_permits = Arc::new(Semaphore::new(cfg.max_concurrent_requests.get()));
        let github: Arc<dyn GithubPort> = Arc::new(
            GithubClient::with_cache(cfg.api_base_url.clone(), None, Arc::clone(&http_cache))?
                .with_shared_request_permits(
                    Arc::clone(&request_permits),
                    cfg.max_concurrent_requests,
                ),
        );
        let github_factory: Arc<dyn GithubPortFactory> = Arc::new(CredstoreGithubPorts {
            hub: ctx.client_hub(),
            api_base_url: cfg.api_base_url.clone(),
            http_cache,
            request_permits,
            max_concurrent_requests: cfg.max_concurrent_requests,
            clients: Mutex::new(HashMap::new()),
        });

        let authz = ctx
            .client_hub()
            .get::<dyn AuthZResolverApi>()
            .map_err(|e| anyhow::anyhow!("failed to get AuthZ resolver: {e}"))?;
        let policy_enforcer = PolicyEnforcer::new(authz);

        let service = Service::new(
            Arc::clone(&db),
            repo,
            issues,
            pull_requests,
            commits,
            comments,
            review_comments,
            reviews,
            labels,
            milestones,
            releases,
            branches,
            contributors,
            workflow_runs,
            pull_request_files,
            tags,
            commit_files,
            review_threads,
            conversations,
            commit_comments,
            issue_events,
            deployments,
            artifacts,
            workflows,
            pull_request_commits,
            commit_statuses,
            workflow_jobs,
            issue_reactions,
            check_runs,
            issue_timeline,
            sync_sessions,
            repo_sync_status,
            Arc::new(SeaOrmActiveSyncRepository::new(Arc::clone(&db))),
            Arc::new(SeaOrmSyncWriter::new(Arc::clone(&db))),
            Arc::new(SeaOrmEntityFingerprintRepository::new(Arc::clone(&db))),
            Arc::new(SeaOrmSyncWatermarkRepository::new(Arc::clone(&db))),
            github,
            policy_enforcer,
            ServiceConfig {
                api_base_url: cfg.api_base_url,
                scope: cfg.scope,
                max_concurrent_syncs: cfg.max_concurrent_syncs,
                max_concurrent_tasks: cfg.max_concurrent_tasks,
                sync_deadline: std::time::Duration::from_secs(
                    cfg.sync_deadline_minutes.get().saturating_mul(60),
                ),
                telemetry_dir: cfg.telemetry_dir,
                cache_max_age_days: cfg.cache_max_age_days,
                tenant_cache_max_age_days: cfg
                    .tenants
                    .into_iter()
                    .filter_map(|(tenant_id, tenant)| {
                        tenant.cache_max_age_days.map(|days| (tenant_id, days))
                    })
                    .collect(),
            },
            Arc::new(JsonlTelemetrySink::start()?),
        );
        let service = Arc::new(service.with_github_factory(github_factory));

        self.service
            .set(service.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        ctx.client_hub()
            .register::<ConcreteService>(Arc::clone(&service));
        let client: Arc<dyn GithubMirrorClientV1> = Arc::new(LocalClient::new(service));
        ctx.client_hub()
            .register::<dyn GithubMirrorClientV1>(client);

        Ok(())
    }
}

/// Take a lock, keeping the data even if a previous holder panicked.
///
/// Both mutexes guard a single `Option` that only `start` and `stop` touch,
/// so a poisoned one holds nothing half-written and refusing to start over it
/// would be worse than carrying on.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn sweep_interrupted_sessions(service: &ConcreteService) {
    match service
        .sweep_interrupted_sessions(&toolkit_security::AccessScope::allow_all())
        .await
    {
        Ok(0) => {}
        Ok(swept) => info!(sessions = swept, "closed out interrupted sync sessions"),
        Err(e) => warn!(error = %e, "could not sweep interrupted sync sessions"),
    }
}

#[async_trait]
impl RunnableCapability for GithubMirrorGear {
    /// Start the sync worker pool: up to `max_concurrent_syncs` repositories
    /// sync at once, drawn from the service's job queue a tenant at a time.
    ///
    /// Before it starts, sessions left `queued` or `running` by a previous
    /// process are closed out as `interrupted` — the queue lives in memory, so
    /// nothing will ever pick them up again. The sweep happens here rather
    /// than in [`Self::stop`] because a killed process never reaches `stop`,
    /// and only after this call has claimed the job receiver: that proves no
    /// pool is running, so a duplicate `start` fails without touching live
    /// sessions or their locks.
    async fn start(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        let service = self
            .service
            .get()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} service not initialized - init() must run before start()",
                    Self::MODULE_NAME
                )
            })?
            .clone();

        let Some(jobs) = service.take_sync_receiver().await else {
            anyhow::bail!("{} sync worker already started", Self::MODULE_NAME);
        };

        sweep_interrupted_sessions(&service).await;

        let new_cancel_token = cancel.child_token();
        service.bind_shutdown(new_cancel_token.clone());
        let max_concurrent = service.max_concurrent_syncs();
        let late_sweep = Arc::clone(&service);
        let late_cancel = new_cancel_token.clone();
        let toucher = Arc::clone(&service);
        let touch_cancel = new_cancel_token.clone();
        let runner = SyncPoolRunner::new(service, jobs, max_concurrent, new_cancel_token.clone());
        let handle = tokio::spawn(runner.run());

        // Claiming the token and rejecting a second `start` happen under one
        // lock, so two callers cannot both believe they are first.
        let mut cancel_token = lock(&self.sync_cancel_token);
        if cancel_token.is_some() {
            handle.abort();
            anyhow::bail!("{} sync worker already started", Self::MODULE_NAME);
        }
        *cancel_token = Some(new_cancel_token);

        let mut sync_handle = lock(&self.sync_handle);
        *sync_handle = Some(handle);

        tokio::spawn(async move {
            tokio::select! {
                () = late_cancel.cancelled() => {}
                () = tokio::time::sleep(SWEEP_AGAIN_AFTER) => {
                    sweep_interrupted_sessions(&late_sweep).await;
                }
            }
        });

        tokio::spawn(async move {
            let mut every = tokio::time::interval(ACTIVE_SYNC_TOUCH_EVERY);
            loop {
                tokio::select! {
                    () = touch_cancel.cancelled() => break,
                    _ = every.tick() => {
                        if let Err(e) = toucher.touch_active_syncs().await {
                            warn!(error = %e, "could not refresh this process's active sync rows");
                        }
                    }
                }
            }
        });

        info!("github-mirror sync worker started");
        Ok(())
    }

    /// Stop the pool. It takes no more jobs and finishes the syncs already
    /// running; jobs still waiting are dropped.
    ///
    /// When the framework's hard-stop deadline fires first the pool is
    /// aborted rather than left running, as `RunnableCapability` requires. A
    /// sync cut short that way leaves its session row `in_progress` until the
    /// next start-up sweep marks it `interrupted`, and the repository stays
    /// the `in_progress` that `POST /sync/resume` looks for, so the work
    /// carries on from the watermarks and fingerprints already stored.
    async fn stop(&self, deadline_token: CancellationToken) -> anyhow::Result<()> {
        if let Some(token) = lock(&self.sync_cancel_token).take() {
            token.cancel();
        }

        let handle = lock(&self.sync_handle).take();
        if let Some(mut handle) = handle {
            tokio::select! {
                result = &mut handle => {
                    if let Err(e) = result
                        && !e.is_cancelled()
                    {
                        warn!(error = ?e, "github-mirror sync worker task failed");
                    }
                }
                () = deadline_token.cancelled() => {
                    handle.abort();
                    info!("github-mirror sync worker aborted by the framework's stop deadline");
                }
            }
        }

        if let Some(service) = self.service.get() {
            tokio::select! {
                () = service.wait_for_in_process_syncs() => {}
                () = deadline_token.cancelled() => {
                    info!("github-mirror in-process syncs still running at the framework's stop deadline");
                }
            }
        }
        Ok(())
    }
}

impl RestApiCapability for GithubMirrorGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let service = self
            .service
            .get()
            .ok_or_else(|| anyhow::anyhow!("Service not initialized"))?
            .clone();

        let router = routes::register_routes(router, openapi, service);
        info!(gear = Self::MODULE_NAME, "REST routes registered");
        Ok(router)
    }

    /// Reports through the platform's aggregated `/readyz`/`/health` rather
    /// than only the gear's own always-200 `GET /health` endpoint. `None`
    /// before `init()` runs mirrors `register_rest`'s own defensive check —
    /// in practice this method is only ever called afterward.
    fn healthcheck(&self, _ctx: &GearCtx) -> Option<Arc<dyn Healthcheck>> {
        let service = self.service.get()?.clone();
        Some(Arc::new(GithubMirrorHealthcheck { service }))
    }
}

struct GithubMirrorHealthcheck {
    service: Arc<ConcreteService>,
}

#[async_trait]
impl Healthcheck for GithubMirrorHealthcheck {
    fn name(&self) -> &'static str {
        GithubMirrorGear::MODULE_NAME
    }

    /// A pooled-connection acquisition, no query — enough to catch the DB
    /// being unreachable without adding load for every readiness probe.
    async fn check(&self) -> HealthcheckResult {
        if self.service.db_reachable() {
            HealthcheckResult::healthy()
        } else {
            HealthcheckResult::unhealthy("database unreachable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_gear_has_no_service_until_init() {
        let gear = GithubMirrorGear::default();
        assert!(gear.service.get().is_none());
    }

    #[test]
    fn gear_provides_all_migrations() {
        use toolkit::contracts::DatabaseCapability;
        let gear = GithubMirrorGear::default();
        assert_eq!(gear.migrations().len(), 3);
    }
}
