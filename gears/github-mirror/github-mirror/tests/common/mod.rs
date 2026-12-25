#![allow(dead_code, clippy::too_many_lines)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::{
    AuthZResolverApi, PolicyEnforcer,
    constraints::{Constraint, InPredicate, Predicate},
    models::{EvaluationRequest, EvaluationResponse, EvaluationResponseContext},
};
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    CommitListing, DeclaredCounts, FetchOptions, FetchedRepository, GithubPort, IssueListing,
    Listing, ListingCompleteness, ListingState, PullBatchEntry, PullListing, RepoRef,
};
use github_mirror::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommentRecord, CommitCommentRecord,
    CommitFileRecord, CommitRecord, CommitStatusRecord, ContributorRecord, DeploymentRecord,
    IssueEventRecord, IssueReactionRecord, IssueRecord, IssueTimelineEventRecord, LabelRecord,
    MilestoneRecord, PullRequestCommitRecord, PullRequestFileRecord, PullRequestRecord,
    ReleaseRecord, RepoRecord, ReviewCommentRecord, ReviewRecord, ReviewThreadRecord, TagRecord,
    WorkflowJobRecord, WorkflowRecord, WorkflowRunRecord,
};
use github_mirror::domain::service::{Service, ServiceConfig, SyncJob};
use github_mirror::infra::storage::migrations::Migrator;
use github_mirror::infra::storage::sea_orm_repo::{
    SeaOrmActiveSyncRepository, SeaOrmArtifactRepository, SeaOrmBranchRepository,
    SeaOrmCheckRunRepository, SeaOrmCommentRepository, SeaOrmCommitCommentRepository,
    SeaOrmCommitFileRepository, SeaOrmCommitRepository, SeaOrmCommitStatusRepository,
    SeaOrmContributorRepository, SeaOrmConversationRepository, SeaOrmDeploymentRepository,
    SeaOrmEntityFingerprintRepository, SeaOrmIssueEventRepository, SeaOrmIssueReactionRepository,
    SeaOrmIssueRepository, SeaOrmIssueTimelineRepository, SeaOrmLabelRepository,
    SeaOrmMilestoneRepository, SeaOrmPullRequestCommitRepository, SeaOrmPullRequestFileRepository,
    SeaOrmPullRequestRepository, SeaOrmReleaseRepository, SeaOrmRepoRepository,
    SeaOrmReviewCommentRepository, SeaOrmReviewRepository, SeaOrmReviewThreadRepository,
    SeaOrmSyncSessionRepository, SeaOrmSyncWatermarkRepository, SeaOrmSyncWriter,
    SeaOrmTagRepository, SeaOrmWorkflowJobRepository, SeaOrmWorkflowRepository,
    SeaOrmWorkflowRunRepository,
};
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit::{ClientHub, ConfigProvider, GearCtx};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, DBProvider, Db, connect_db};
use toolkit_security::{AccessScope, PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

pub type ConcreteService = Service;

/// PDP fake: allows everything, constrained to the caller's tenant.
pub struct MockAuthZResolver;

#[async_trait]
impl AuthZResolverApi for MockAuthZResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let root_id = request
            .context
            .tenant_context
            .as_ref()
            .and_then(|tc| tc.root_id)
            .or_else(|| {
                request
                    .subject
                    .properties
                    .get("tenant_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .ok_or_else(|| CanonicalError::internal("tenant context is required").create())?;

        let predicates = vec![Predicate::In(InPredicate::new(
            pep_properties::OWNER_TENANT_ID,
            [root_id],
        ))];

        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint { predicates }],
                ..Default::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// PDP fake that denies everything: for exercising the deny path.
pub struct DenyAllAuthZResolver;

#[async_trait]
impl AuthZResolverApi for DenyAllAuthZResolver {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        _request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: false,
            context: EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// GitHub fake: serves a pre-baked repository, sliced per port call, or
/// `NotFound` when empty.
pub struct FakeGithub {
    pub result: Option<FetchedRepository>,
}

impl FakeGithub {
    fn fixture(&self) -> Result<&FetchedRepository, DomainError> {
        self.result.as_ref().ok_or(DomainError::NotFound)
    }
}

/// What GitHub's `?since=` does to a listing: keep an entity when its stamp
/// is at or after the bound. No stamp, or no bound, keeps it.
fn not_before(stamp: Option<&str>, since: Option<chrono::DateTime<chrono::Utc>>) -> bool {
    let (Some(stamp), Some(since)) = (stamp, since) else {
        return true;
    };
    chrono::DateTime::parse_from_rfc3339(stamp)
        .is_ok_and(|at| at.with_timezone(&chrono::Utc) >= since)
}

/// The fixture's completeness narrowed to the listings one port method
/// actually walked, the way the real client reports only its own families.
fn only(complete: &ListingCompleteness, listings: &[Listing]) -> ListingCompleteness {
    let mut narrowed = ListingCompleteness::none();
    for listing in listings {
        narrowed.set(*listing, complete.is_complete(*listing));
    }
    narrowed
}

#[async_trait]
impl GithubPort for FakeGithub {
    async fn get_issues_page(
        &self,
        _repo: RepoRef<'_>,
        state: ListingState,
        since: Option<chrono::DateTime<chrono::Utc>>,
        _next_url: Option<&str>,
        _options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let f = self.fixture()?;
        Ok(IssueListing {
            complete: if since.is_some() || state != ListingState::All {
                ListingCompleteness::none()
            } else {
                only(&f.complete, &[Listing::Issues])
            },
            issues: f
                .issues
                .iter()
                .filter(|i| state == ListingState::All || i.state == "open")
                .filter(|i| not_before(Some(&i.updated_at), since))
                .cloned()
                .collect(),
            contributors: if state == ListingState::All {
                f.contributors.clone()
            } else {
                Vec::new()
            },
            swept_to_end: true,
            ..IssueListing::default()
        })
    }

    async fn get_issue_comments_page(
        &self,
        _repo: RepoRef<'_>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        page: u32,
        _options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let f = self.fixture()?;
        if page > 1 {
            return Ok(IssueListing {
                swept_to_end: true,
                ..IssueListing::default()
            });
        }
        Ok(IssueListing {
            complete: if since.is_some() {
                ListingCompleteness::none()
            } else {
                only(&f.complete, &[Listing::Comments])
            },
            comments: f
                .comments
                .iter()
                .filter(|c| not_before(Some(&c.updated_at), since))
                .cloned()
                .collect(),
            swept_to_end: true,
            ..IssueListing::default()
        })
    }

    async fn get_issue_events_page(
        &self,
        _repo: RepoRef<'_>,
        page: u32,
        _options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let f = self.fixture()?;
        if page > 1 {
            return Ok(IssueListing {
                swept_to_end: true,
                ..IssueListing::default()
            });
        }
        Ok(IssueListing {
            issue_events: f.issue_events.clone(),
            swept_to_end: true,
            ..IssueListing::default()
        })
    }

    async fn get_pull_requests_page(
        &self,
        _repo: RepoRef<'_>,
        state: ListingState,
        page: u32,
        _options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        let f = self.fixture()?;
        if page > 1 {
            return Ok(PullListing {
                swept_to_end: true,
                ..PullListing::default()
            });
        }
        Ok(PullListing {
            complete: if state == ListingState::All {
                only(&f.complete, &[Listing::PullRequests])
            } else {
                ListingCompleteness::none()
            },
            pull_requests: f
                .pull_requests
                .iter()
                .filter(|p| state == ListingState::All || p.state == "open")
                .cloned()
                .collect(),
            swept_to_end: true,
            ..PullListing::default()
        })
    }

    async fn get_pull_request_comments_page(
        &self,
        _repo: RepoRef<'_>,
        _since: Option<chrono::DateTime<chrono::Utc>>,
        page: u32,
        _options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        let f = self.fixture()?;
        if page > 1 {
            return Ok(PullListing {
                swept_to_end: true,
                ..PullListing::default()
            });
        }
        Ok(PullListing {
            complete: only(&f.complete, &[Listing::ReviewComments]),
            review_comments: f.review_comments.clone(),
            swept_to_end: true,
            ..PullListing::default()
        })
    }

    async fn get_commits_page(
        &self,
        _repo: RepoRef<'_>,
        page: u32,
        _options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        let f = self.fixture()?;
        if page > 1 {
            return Ok(CommitListing {
                swept_to_end: true,
                ..CommitListing::default()
            });
        }
        Ok(CommitListing {
            complete: only(&f.complete, &[Listing::Commits]),
            commits: f.commits.clone(),
            swept_to_end: true,
            ..CommitListing::default()
        })
    }

    async fn get_commit_comments_page(
        &self,
        _repo: RepoRef<'_>,
        page: u32,
        _options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        let f = self.fixture()?;
        if page > 1 {
            return Ok(CommitListing {
                swept_to_end: true,
                ..CommitListing::default()
            });
        }
        Ok(CommitListing {
            commit_comments: f.commit_comments.clone(),
            swept_to_end: true,
            ..CommitListing::default()
        })
    }

    async fn get_comparison_page(
        &self,
        _repo: RepoRef<'_>,
        _base: &str,
        _head: &str,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<Option<CommitListing>, DomainError> {
        Ok(None)
    }

    async fn get_labels(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<LabelRecord>, DomainError> {
        Ok(self.fixture()?.labels.clone())
    }

    async fn get_milestones(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<MilestoneRecord>, DomainError> {
        Ok(self.fixture()?.milestones.clone())
    }

    async fn get_releases(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<ReleaseRecord>, DomainError> {
        Ok(self.fixture()?.releases.clone())
    }

    async fn get_branches(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<BranchRecord>, DomainError> {
        Ok(self.fixture()?.branches.clone())
    }

    async fn get_tags(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<TagRecord>, DomainError> {
        Ok(self.fixture()?.tags.clone())
    }

    async fn get_workflows(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<WorkflowRecord>, DomainError> {
        self.fixture()?;
        Ok(Vec::new())
    }

    async fn get_newest_workflow_runs(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<WorkflowRunRecord>, DomainError> {
        Ok(self.fixture()?.workflow_runs.clone())
    }

    async fn get_deployments(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<DeploymentRecord>, DomainError> {
        Ok(self.fixture()?.deployments.clone())
    }

    async fn get_newest_artifacts(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<ArtifactRecord>, DomainError> {
        self.fixture()?;
        Ok(Vec::new())
    }

    async fn get_issue_reactions(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<IssueReactionRecord>, DomainError> {
        Ok(self
            .fixture()?
            .issue_reactions
            .iter()
            .filter(|r| r.issue_number == number)
            .cloned()
            .collect())
    }

    async fn get_issue_timeline(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<IssueTimelineEventRecord>, DomainError> {
        Ok(self
            .fixture()?
            .issue_timeline
            .iter()
            .filter(|e| e.issue_number == number)
            .cloned()
            .collect())
    }

    async fn get_pull_request(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<(PullRequestRecord, DeclaredCounts), DomainError> {
        let pull_request = self
            .fixture()?
            .pull_requests
            .iter()
            .find(|p| p.number == number)
            .cloned()
            .ok_or(DomainError::NotFound)?;
        Ok((pull_request, DeclaredCounts::default()))
    }

    async fn get_pull_request_batch(
        &self,
        _repo: RepoRef<'_>,
        _numbers: &[i64],
        _options: &FetchOptions,
    ) -> Result<HashMap<i64, PullBatchEntry>, DomainError> {
        Ok(HashMap::new())
    }

    async fn get_pull_request_reviews(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<(Vec<ReviewRecord>, Vec<ContributorRecord>), DomainError> {
        let reviews = self
            .fixture()?
            .reviews
            .iter()
            .filter(|r| r.pull_number == number)
            .cloned()
            .collect();
        Ok((reviews, Vec::new()))
    }

    async fn get_pull_request_files(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<PullRequestFileRecord>, DomainError> {
        Ok(self
            .fixture()?
            .pull_request_files
            .iter()
            .filter(|f| f.pull_number == number)
            .cloned()
            .collect())
    }

    async fn get_pull_request_commits(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<PullRequestCommitRecord>, DomainError> {
        Ok(self
            .fixture()?
            .pull_request_commits
            .iter()
            .filter(|c| c.pull_number == number)
            .cloned()
            .collect())
    }

    async fn get_review_threads(
        &self,
        _repo: RepoRef<'_>,
        number: i64,
        _options: &FetchOptions,
    ) -> Result<(Vec<ReviewThreadRecord>, bool), DomainError> {
        let threads = self
            .fixture()?
            .review_threads
            .iter()
            .filter(|t| t.pull_number == number)
            .cloned()
            .collect();
        Ok((threads, true))
    }

    async fn get_commit(
        &self,
        _repo: RepoRef<'_>,
        sha: &str,
        _options: &FetchOptions,
    ) -> Result<(CommitRecord, Vec<CommitFileRecord>), DomainError> {
        let f = self.fixture()?;
        let commit = f
            .commits
            .iter()
            .find(|c| c.sha == sha)
            .cloned()
            .ok_or(DomainError::NotFound)?;
        let files = f
            .commit_files
            .iter()
            .filter(|r| r.commit_sha == sha)
            .cloned()
            .collect();
        Ok((commit, files))
    }

    async fn get_commit_statuses(
        &self,
        _repo: RepoRef<'_>,
        sha: &str,
        _options: &FetchOptions,
    ) -> Result<Vec<CommitStatusRecord>, DomainError> {
        Ok(self
            .fixture()?
            .commit_statuses
            .iter()
            .filter(|r| r.commit_sha == sha)
            .cloned()
            .collect())
    }

    async fn get_commit_check_runs(
        &self,
        _repo: RepoRef<'_>,
        sha: &str,
        _options: &FetchOptions,
    ) -> Result<Vec<CheckRunRecord>, DomainError> {
        Ok(self
            .fixture()?
            .check_runs
            .iter()
            .filter(|r| r.head_sha == sha)
            .cloned()
            .collect())
    }

    async fn get_workflow_run_jobs(
        &self,
        _repo: RepoRef<'_>,
        run_id: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<WorkflowJobRecord>, DomainError> {
        Ok(self
            .fixture()?
            .workflow_jobs
            .iter()
            .filter(|j| j.run_id == run_id)
            .cloned()
            .collect())
    }

    async fn get_repository(
        &self,
        _owner: &str,
        _name: &str,
        _options: &FetchOptions,
    ) -> Result<RepoRecord, DomainError> {
        Ok(self.fixture()?.repository.clone())
    }

    async fn clear_cache(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _owner: &str,
        _name: Option<&str>,
        _repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    async fn expire_cache(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _fetched_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    async fn cache_size(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _owner: &str,
        _name: &str,
        _repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    async fn rate_limit(
        &self,
    ) -> Result<Vec<github_mirror::domain::ports::github::RateLimitQuota>, DomainError> {
        Ok(Vec::new())
    }
}

pub async fn inmem_db() -> Db {
    use sea_orm_migration::MigratorTrait;

    let opts = ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..Default::default()
    };
    #[cfg(feature = "integration")]
    let url = match std::env::var("GM_TEST_DATABASE_URL") {
        Ok(server) => fresh_database_on(&server).await,
        Err(_) => SQLITE_MEMORY.to_owned(),
    };
    #[cfg(not(feature = "integration"))]
    let url = SQLITE_MEMORY.to_owned();
    let db = connect_db(&url, opts)
        .await
        .unwrap_or_else(|e| panic!("the test database must connect: {e}"));

    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .unwrap_or_else(|e| panic!("migrations must apply: {e}"));

    db
}

const SQLITE_MEMORY: &str = "sqlite::memory:";

#[cfg(feature = "integration")]
async fn fresh_database_on(server: &str) -> String {
    use sea_orm::ConnectionTrait;

    let name = format!("gm_test_{}", uuid::Uuid::new_v4().simple());
    let admin = sea_orm::Database::connect(server)
        .await
        .unwrap_or_else(|e| panic!("GM_TEST_DATABASE_URL must connect: {e}"));
    admin
        .execute_unprepared(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap_or_else(|e| panic!("the test database {name} must be created: {e}"));
    admin
        .close()
        .await
        .unwrap_or_else(|e| panic!("the server connection must close: {e}"));

    let mut url = url::Url::parse(server)
        .unwrap_or_else(|e| panic!("GM_TEST_DATABASE_URL is not a URL: {e}"));
    url.set_path(&format!("/{name}"));
    url.to_string()
}

pub fn enforcer() -> PolicyEnforcer {
    let authz: Arc<dyn AuthZResolverApi> = Arc::new(MockAuthZResolver);
    PolicyEnforcer::new(authz)
}

pub fn deny_enforcer() -> PolicyEnforcer {
    let authz: Arc<dyn AuthZResolverApi> = Arc::new(DenyAllAuthZResolver);
    PolicyEnforcer::new(authz)
}

pub fn service_with_github(
    db: Db,
    api_base_url: &str,
    github: Arc<dyn GithubPort>,
) -> Arc<ConcreteService> {
    service_with_enforcer(db, api_base_url, github, enforcer())
}

pub fn service_with_enforcer(
    db: Db,
    api_base_url: &str,
    github: Arc<dyn GithubPort>,
    policy_enforcer: PolicyEnforcer,
) -> Arc<ConcreteService> {
    service_with_deadline(
        db,
        api_base_url,
        github,
        policy_enforcer,
        std::time::Duration::from_mins(5),
    )
}

/// The same service with a deadline a test can drive past.
pub fn service_with_deadline(
    db: Db,
    api_base_url: &str,
    github: Arc<dyn GithubPort>,
    policy_enforcer: PolicyEnforcer,
    sync_deadline: std::time::Duration,
) -> Arc<ConcreteService> {
    Arc::new(build_service(
        db,
        api_base_url,
        github,
        policy_enforcer,
        sync_deadline,
    ))
}

/// The service before it is shared, for a test that adds to it.
pub fn build_service(
    db: Db,
    api_base_url: &str,
    github: Arc<dyn GithubPort>,
    policy_enforcer: PolicyEnforcer,
    sync_deadline: std::time::Duration,
) -> Service {
    build_service_scoped(
        db,
        api_base_url,
        github,
        policy_enforcer,
        sync_deadline,
        github_mirror::domain::scope::ScopeConfig::default(),
    )
}

/// The service with `scope` as the gear's configured scope, so a sync on
/// that scope moves the watermarks.
pub fn build_service_scoped(
    db: Db,
    api_base_url: &str,
    github: Arc<dyn GithubPort>,
    policy_enforcer: PolicyEnforcer,
    sync_deadline: std::time::Duration,
    scope: github_mirror::domain::scope::ScopeConfig,
) -> Service {
    let db = Arc::new(DBProvider::new(db));
    Service::new(
        Arc::clone(&db),
        Arc::new(SeaOrmRepoRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmIssueRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmPullRequestRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmCommitRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmCommentRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmReviewCommentRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmReviewRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmLabelRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmMilestoneRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmReleaseRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmBranchRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmContributorRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmWorkflowRunRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmPullRequestFileRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmTagRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmCommitFileRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmReviewThreadRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmConversationRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmCommitCommentRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmIssueEventRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmDeploymentRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmArtifactRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmWorkflowRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmPullRequestCommitRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmCommitStatusRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmWorkflowJobRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmIssueReactionRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmCheckRunRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmIssueTimelineRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmSyncSessionRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmActiveSyncRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmSyncWriter::new(Arc::clone(&db))),
        Arc::new(SeaOrmEntityFingerprintRepository::new(Arc::clone(&db))),
        Arc::new(SeaOrmSyncWatermarkRepository::new(Arc::clone(&db))),
        github,
        policy_enforcer,
        ServiceConfig {
            api_base_url: api_base_url.to_owned(),
            scope,
            max_concurrent_syncs: std::num::NonZeroUsize::MIN,
            max_concurrent_tasks: std::num::NonZeroUsize::MIN,
            sync_deadline,
            telemetry_dir: None,
            cache_max_age_days: None,
            tenant_cache_max_age_days: HashMap::new(),
        },
        std::sync::Arc::new(
            github_mirror::infra::telemetry_sink::JsonlTelemetrySink::start()
                .expect("telemetry writer starts"),
        ),
    )
}

pub fn service_over(db: Db, api_base_url: &str) -> Arc<ConcreteService> {
    service_with_github(db, api_base_url, Arc::new(FakeGithub { result: None }))
}

pub async fn service(api_base_url: &str) -> Arc<ConcreteService> {
    service_over(inmem_db().await, api_base_url)
}

pub struct StaticConfig {
    pub section: Option<serde_json::Value>,
}

impl ConfigProvider for StaticConfig {
    fn get_gear_config(&self, gear_name: &str) -> Option<&serde_json::Value> {
        if gear_name == "github-mirror" {
            self.section.as_ref()
        } else {
            None
        }
    }
}

/// A `GearCtx` good enough for `Gear::init`: config + hub with a fake PDP + an
/// in-memory database with migrations applied.
pub async fn gear_ctx(hub: Arc<ClientHub>, section: Option<serde_json::Value>) -> GearCtx {
    let authz: Arc<dyn AuthZResolverApi> = Arc::new(MockAuthZResolver);
    hub.register::<dyn AuthZResolverApi>(authz);

    GearCtx::new(
        "github-mirror",
        Uuid::new_v4(),
        Arc::new(StaticConfig { section }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db(DBProvider::new(inmem_db().await))
}

/// Stands in for the gear's background sync worker.
///
/// `POST /sync` only queues work now, so a test that wants the sync to have
/// happened takes the pump once and drains it after each request — the same
/// `run_sync_job` call the real worker makes, minus the task and the select
/// loop.
pub struct SyncPump {
    rx: tokio::sync::mpsc::Receiver<SyncJob>,
}

impl SyncPump {
    /// Claim the job stream. Panics if something already took it.
    pub async fn take(service: &ConcreteService) -> Self {
        Self {
            rx: service
                .take_sync_receiver()
                .await
                .expect("the job receiver must still be available"),
        }
    }

    /// Run every job queued so far, in order, and report how many there were.
    pub async fn drain(&mut self, service: &ConcreteService) -> usize {
        let mut ran = 0;
        while let Ok(job) = self.rx.try_recv() {
            service
                .run_sync_job(&job, &tokio_util::sync::CancellationToken::new())
                .await
                .expect("the session outcome must be recorded");
            ran += 1;
        }
        ran
    }

    /// Drop every queued job before it starts, as the pool does at shutdown.
    pub async fn interrupt(&mut self, service: &ConcreteService) -> usize {
        let mut dropped = 0;
        while let Ok(job) = self.rx.try_recv() {
            service.interrupt_unstarted_job(job).await;
            dropped += 1;
        }
        dropped
    }

    /// Run every queued job under `cancel`, so a test can interrupt a sync.
    pub async fn drain_under(
        &mut self,
        service: &ConcreteService,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> usize {
        let mut ran = 0;
        while let Ok(job) = self.rx.try_recv() {
            service
                .run_sync_job(&job, cancel)
                .await
                .expect("the session outcome must be recorded");
            ran += 1;
        }
        ran
    }
}

pub fn caller_in(tenant_id: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant_id)
        .build()
        .unwrap_or_else(|e| panic!("test caller context must build: {e}"))
}

pub fn caller() -> SecurityContext {
    caller_in(Uuid::new_v4())
}

/// An RFC3339 literal as the instant the mirror stores.
pub fn instant(raw: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .expect("test timestamps must be valid RFC3339")
        .with_timezone(&chrono::Utc)
}

pub fn fetched_repository() -> FetchedRepository {
    FetchedRepository {
        complete: ListingCompleteness::all_complete(),
        repository: RepoRecord {
            node_id: None,
            id: 42,
            owner: "rust-lang".to_owned(),
            name: "rust".to_owned(),
            full_name: "rust-lang/rust".to_owned(),
            default_branch: "master".to_owned(),
            private: false,
            pushed_at: Some("2026-08-20T00:00:00Z".to_owned()),
            stars: 100_000,
            forks: 13_000,
            description: Some("the compiler".to_owned()),
            clone_url: None,
        },
        issues: vec![IssueRecord {
            author_login: Some("alice".to_owned()),
            author_json: None,
            assignees_json: None,
            labels_json: None,
            comments_count: None,
            locked: None,
            node_id: None,
            id: 1,
            repo_id: 42,
            number: 11,
            title: "an issue".to_owned(),
            body: None,
            state: "open".to_owned(),
            is_pull_request: false,
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            closed_at: None,
            html_url: None,
        }],
        pull_requests: vec![PullRequestRecord {
            author_login: Some("alice".to_owned()),
            author_json: None,
            assignees_json: None,
            labels_json: None,
            comments_count: None,
            locked: None,
            requested_reviewers_json: None,
            node_id: None,
            id: 2,
            repo_id: 42,
            number: 12,
            title: "a pr".to_owned(),
            body: None,
            state: "open".to_owned(),
            draft: false,
            merged: false,
            head_sha: Some("h1".to_owned()),
            base_sha: Some("b1".to_owned()),
            lines_added: 0,
            lines_removed: 0,
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            closed_at: None,
            merged_at: None,
            html_url: Some("https://github.com/rust-lang/rust/pull/12".to_owned()),
            head_ref: Some("feature".to_owned()),
            base_ref: Some("master".to_owned()),
        }],
        commits: vec![
            CommitRecord {
                repo_id: 42,
                sha: "c1".to_owned(),
                message: "first".to_owned(),
                author_login: None,
                committer_login: None,
                authored_at: None,
                committed_at: Some("2026-08-19T00:00:00Z".to_owned()),
                additions: 0,
                deletions: 0,
                html_url: None,
            },
            CommitRecord {
                repo_id: 42,
                sha: "c2".to_owned(),
                message: "second".to_owned(),
                author_login: None,
                committer_login: None,
                authored_at: None,
                committed_at: Some("2026-08-20T00:00:00Z".to_owned()),
                additions: 0,
                deletions: 0,
                html_url: None,
            },
        ],
        comments: vec![CommentRecord {
            id: 9,
            repo_id: 42,
            issue_number: 11,
            author_login: Some("carol".to_owned()),
            body: Some("looks good".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            html_url: None,
        }],
        review_comments: vec![ReviewCommentRecord {
            id: 21,
            repo_id: 42,
            pull_number: 12,
            author_login: Some("dave".to_owned()),
            body: Some("rename this".to_owned()),
            path: Some("src/lib.rs".to_owned()),
            diff_hunk: None,
            in_reply_to_id: None,
            commit_id: Some("h1".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            html_url: None,
            position: Some(7),
            original_position: Some(4),
            pull_request_review_id: Some(31),
            line: Some(12),
            original_line: Some(12),
            start_line: None,
            original_start_line: None,
            side: Some("RIGHT".to_owned()),
            start_side: None,
            subject_type: Some("line".to_owned()),
            snippet_before: None,
            snippet_after: None,
        }],
        reviews: vec![ReviewRecord {
            id: 31,
            repo_id: 42,
            pull_number: 12,
            author_login: Some("erin".to_owned()),
            state: "APPROVED".to_owned(),
            body: Some("ship it".to_owned()),
            commit_id: Some("h1".to_owned()),
            submitted_at: Some("2026-08-20T00:00:00Z".to_owned()),
            html_url: None,
        }],
        labels: vec![LabelRecord {
            id: 41,
            repo_id: 42,
            name: "bug".to_owned(),
            color: "d73a4a".to_owned(),
            is_default: true,
            description: Some("Something is not working".to_owned()),
        }],
        milestones: vec![MilestoneRecord {
            id: 51,
            repo_id: 42,
            number: 1,
            title: "v1.0".to_owned(),
            state: "open".to_owned(),
            description: Some("first stable".to_owned()),
            open_issues: 3,
            closed_issues: 7,
            due_on: Some("2026-09-30T00:00:00Z".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            closed_at: None,
            html_url: None,
        }],
        releases: vec![ReleaseRecord {
            id: 61,
            repo_id: 42,
            tag_name: "v1.0.0".to_owned(),
            name: Some("First stable".to_owned()),
            draft: false,
            prerelease: false,
            body: Some("changelog".to_owned()),
            author_login: Some("erin".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            published_at: Some("2026-08-20T00:00:00Z".to_owned()),
            html_url: None,
            assets_json: None,
        }],
        branches: vec![BranchRecord {
            repo_id: 42,
            name: "master".to_owned(),
            commit_sha: "c2".to_owned(),
            protected: true,
        }],
        contributors: vec![ContributorRecord {
            repo_id: 42,
            user_id: 71,
            login: Some("alice".to_owned()),
            account_type: "User".to_owned(),
            avatar_url: None,
            html_url: None,
            roles: vec!["author".to_owned()],
            first_seen_at: Some(instant("2026-08-18T00:00:00Z")),
            last_seen_at: Some(instant("2026-08-20T00:00:00Z")),
        }],
        workflow_runs: vec![WorkflowRunRecord {
            id: 81,
            repo_id: 42,
            workflow_id: 8,
            run_number: 300,
            run_attempt: 1,
            name: Some("CI".to_owned()),
            event: "push".to_owned(),
            status: Some("completed".to_owned()),
            conclusion: Some("success".to_owned()),
            head_branch: Some("master".to_owned()),
            head_sha: "c2".to_owned(),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            html_url: None,
            actor_login: Some("alice".to_owned()),
        }],
        pull_request_files: vec![PullRequestFileRecord {
            patch: None,
            repo_id: 42,
            pull_number: 12,
            filename: "src/lib.rs".to_owned(),
            status: "modified".to_owned(),
            additions: 10,
            deletions: 2,
            changes: 12,
            previous_filename: None,
            sha: Some("blob1".to_owned()),
        }],
        tags: vec![TagRecord {
            repo_id: 42,
            name: "v1.0.0".to_owned(),
            commit_sha: "c1".to_owned(),
        }],
        commit_files: vec![CommitFileRecord {
            repo_id: 42,
            commit_sha: "c1".to_owned(),
            filename: "src/lib.rs".to_owned(),
            status: "modified".to_owned(),
            additions: 4,
            deletions: 1,
            changes: 5,
            previous_filename: None,
            sha: Some("blob9".to_owned()),
        }],
        review_threads: vec![ReviewThreadRecord {
            id: "PRRT_thread1".to_owned(),
            repo_id: 42,
            pull_number: 12,
            is_resolved: true,
            is_outdated: false,
            path: Some("src/lib.rs".to_owned()),
            line: Some(10),
            resolved_by: Some("erin".to_owned()),
            comments_count: 3,
        }],
        commit_comments: vec![CommitCommentRecord {
            id: 91,
            repo_id: 42,
            commit_sha: "c1".to_owned(),
            path: None,
            position: None,
            author_login: Some("frank".to_owned()),
            body: Some("nice commit".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
            html_url: None,
        }],
        issue_events: vec![IssueEventRecord {
            id: 101,
            repo_id: 42,
            issue_number: 11,
            event: "labeled".to_owned(),
            actor_login: Some("grace".to_owned()),
            label_name: Some("bug".to_owned()),
            assignee_login: None,
            milestone_title: None,
            commit_id: None,
            created_at: "2026-08-20T00:00:00Z".to_owned(),
        }],
        deployments: vec![DeploymentRecord {
            id: 111,
            repo_id: 42,
            git_ref: "master".to_owned(),
            sha: "c2".to_owned(),
            environment: "production".to_owned(),
            task: "deploy".to_owned(),
            description: Some("ship".to_owned()),
            creator_login: Some("heidi".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
        }],
        pull_request_commits: vec![PullRequestCommitRecord {
            repo_id: 42,
            pull_number: 12,
            sha: "pc1".to_owned(),
            message: "pr commit".to_owned(),
            author_login: Some("ivan".to_owned()),
            committer_login: Some("ivan".to_owned()),
            authored_at: Some("2026-08-20T00:00:00Z".to_owned()),
            committed_at: Some("2026-08-20T00:00:00Z".to_owned()),
            html_url: None,
        }],
        commit_statuses: vec![CommitStatusRecord {
            id: 121,
            repo_id: 42,
            commit_sha: "c1".to_owned(),
            state: "success".to_owned(),
            context: "ci/build".to_owned(),
            description: Some("build passed".to_owned()),
            target_url: None,
            creator_login: Some("judy".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
            updated_at: "2026-08-20T00:00:00Z".to_owned(),
        }],
        workflow_jobs: vec![WorkflowJobRecord {
            id: 910,
            repo_id: 42,
            run_id: 81,
            run_attempt: 1,
            name: "build".to_owned(),
            status: Some("completed".to_owned()),
            conclusion: Some("success".to_owned()),
            head_sha: "c1".to_owned(),
            runner_name: Some("ubuntu-latest".to_owned()),
            started_at: Some("2026-08-20T00:00:00Z".to_owned()),
            completed_at: Some("2026-08-20T00:05:00Z".to_owned()),
            html_url: None,
            steps_json: Some(r#"[{"name":"Checkout","number":1}]"#.to_owned()),
        }],
        issue_reactions: vec![IssueReactionRecord {
            id: 555,
            repo_id: 42,
            issue_number: 11,
            content: "heart".to_owned(),
            user_login: Some("kate".to_owned()),
            created_at: "2026-08-20T00:00:00Z".to_owned(),
        }],
        check_runs: vec![CheckRunRecord {
            id: 771,
            repo_id: 42,
            head_sha: "c1".to_owned(),
            name: "clippy".to_owned(),
            status: Some("completed".to_owned()),
            conclusion: Some("success".to_owned()),
            started_at: Some("2026-08-20T00:00:00Z".to_owned()),
            completed_at: Some("2026-08-20T00:03:00Z".to_owned()),
            html_url: None,
            details_url: None,
            check_suite_id: Some(900),
            app_slug: Some("github-actions".to_owned()),
            app_name: Some("GitHub Actions".to_owned()),
            output_title: Some("no warnings".to_owned()),
            output_summary: None,
            annotations_count: 0,
        }],
        issue_timeline: vec![IssueTimelineEventRecord {
            repo_id: 42,
            issue_number: 11,
            position: 0,
            event: "labeled".to_owned(),
            created_at: Some("2026-08-20T00:00:00Z".to_owned()),
            actor_login: Some("kate".to_owned()),
            payload_json: r#"{"event":"labeled","label":{"name":"bug"}}"#.to_owned(),
        }],
    }
}
