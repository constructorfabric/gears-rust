use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use strum::IntoEnumIterator;

use crate::domain::ports::github::{
    ActionsListing, CommitDetail, CommitListing, IssueDetail, IssueListing, Listing,
    ListingCompleteness, MetadataListing, PullDetail, PullListing,
};
use crate::domain::repo::{PageWindow, SyncWriter};
use crate::domain::service::DbProvider;
use crate::infra::storage::odata_mapper::{
    CommitFileField, CommitFileODataMapper, RepoField, RepoODataMapper, ReviewThreadField,
    ReviewThreadODataMapper,
};
use chrono::SubsecRound as _;
use github_mirror_sdk::{
    Artifact, Branch, CheckRun, Comment, Commit, CommitComment, CommitFile, CommitStatus,
    Contributor, Deployment, Issue, IssueEvent, IssueReaction, IssueTimelineEvent, Label,
    Milestone, PullRequest, PullRequestCommit, PullRequestFile, Release, Repo, Review,
    ReviewComment, ReviewThread, Tag, Workflow, WorkflowJob, WorkflowRun,
};
use sea_orm::prelude::DateTimeUtc;
use sea_orm::sea_query::{Alias, Expr, Func, LikeExpr, WindowStatement};
use sea_orm::{ActiveValue, ColumnTrait, EntityTrait, Order, QuerySelect};
use toolkit_db::odata::sea_orm_filter::{LimitCfg, paginate_odata};
use toolkit_db::secure::{
    DBRunner, ScopeError, SecureDeleteExt, SecureEntityExt, SecureInsertExt, SecureInsertManyExt,
    SecureOnConflict, SecureUpdateExt, validate_tenant_in_scope,
};
use toolkit_db::{DBProvider, DbError};
use toolkit_odata::{ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::repo::{
    ActiveSyncRecord, ActiveSyncRepository, EntityFingerprintRecord, EntityFingerprintRepository,
    SessionStatus, SyncSessionRecord, SyncSessionRepository, SyncWatermarkRecord,
    SyncWatermarkRepository,
};
use crate::domain::repo::{
    ArtifactRecord, ArtifactRepository, BranchRecord, BranchRepository, CheckRunRecord,
    CheckRunRepository, CommentRecord, CommentRepository, CommitCommentRecord,
    CommitCommentRepository, CommitFileRecord, CommitFileRepository, CommitRecord,
    CommitRepository, CommitStatusRecord, CommitStatusRepository, ContributorRecord,
    ContributorRepository, DeploymentRecord, DeploymentRepository, IssueEventRecord,
    IssueEventRepository, IssueReactionRecord, IssueReactionRepository, IssueRecord,
    IssueRepository, IssueTimelineEventRecord, IssueTimelineRepository, LabelRecord,
    LabelRepository, ListingDirection, ListingFilter, ListingSort, MilestoneRecord,
    MilestoneRepository, PullRequestCommitRecord, PullRequestCommitRepository,
    PullRequestFileRecord, PullRequestFileRepository, PullRequestRecord, PullRequestRepository,
    ReleaseRecord, ReleaseRepository, RepoRecord, RepoRepository, ReviewCommentRecord,
    ReviewCommentRepository, ReviewRecord, ReviewRepository, ReviewThreadRecord,
    ReviewThreadRepository, TagRecord, TagRepository, WorkflowJobRecord, WorkflowJobRepository,
    WorkflowRecord, WorkflowRepository, WorkflowRunRecord, WorkflowRunRepository,
};
use crate::domain::repo::{
    CommentForGrouping, ConversationRepository, LogicalConversation, ReviewCommentForGrouping,
    ReviewThreadForGrouping,
};
use crate::domain::scope::ScopeConfig;
use crate::infra::github::cache::{CacheKey, CachedResponse, HttpCache};
use crate::infra::github::compression::{Compression, content_hash};

use super::mapper::{
    StoredActor, StoredAsset, StoredLabel, StoredRow, StoredStep, decode, decode_list,
    timeline_payload,
};

use super::entity::active_syncs::{self, Entity as ActiveSyncEntity};
use super::entity::artifacts::{self, Entity as ArtifactEntity};
use super::entity::branches::{self, Entity as BranchEntity};
use super::entity::check_runs::{self, Entity as CheckRunEntity};
use super::entity::comments::{self, Entity as CommentEntity};
use super::entity::commit_comments::{self, Entity as CommitCommentEntity};
use super::entity::commit_files::{self, Entity as CommitFileEntity};
use super::entity::commit_statuses::{self, Entity as CommitStatusEntity};
use super::entity::commits::{self, Entity as CommitEntity};
use super::entity::contributors::{self, Entity as ContributorEntity};
use super::entity::deployments::{self, Entity as DeploymentEntity};
use super::entity::entity_fingerprints::{self, Entity as EntityFingerprintEntity};
use super::entity::http_cache::{self, Entity as HttpCacheEntity};
use super::entity::issue_events::{self, Entity as IssueEventEntity};
use super::entity::issue_reactions::{self, Entity as IssueReactionEntity};
use super::entity::issue_timeline::{self, Entity as IssueTimelineEntity};
use super::entity::issues::{self, Entity as IssueEntity};
use super::entity::labels::{self, Entity as LabelEntity};
use super::entity::logical_conversations::{self, Entity as LogicalConversationEntity};
use super::entity::milestones::{self, Entity as MilestoneEntity};
use super::entity::pull_request_commits::{self, Entity as PullRequestCommitEntity};
use super::entity::pull_request_files::{self, Entity as PullRequestFileEntity};
use super::entity::pull_requests::{self, Entity as PullRequestEntity};
use super::entity::releases::{self, Entity as ReleaseEntity};
use super::entity::repositories::{self, Entity as RepoEntity};
use super::entity::review_comments::{self, Entity as ReviewCommentEntity};
use super::entity::review_threads::{self, Entity as ReviewThreadEntity};
use super::entity::reviews::{self, Entity as ReviewEntity};
use super::entity::sync_sessions::{self, Entity as SyncSessionEntity};
use super::entity::sync_watermarks::{self, Entity as SyncWatermarkEntity};
use super::entity::tags::{self, Entity as TagEntity};
use super::entity::workflow_jobs::{self, Entity as WorkflowJobEntity};
use super::entity::workflow_runs::{self, Entity as WorkflowRunEntity};
use super::entity::workflows::{self, Entity as WorkflowEntity};

fn extracted_since<C: ColumnTrait>(column: C, since: Option<DateTimeUtc>) -> sea_orm::Condition {
    let mut condition = sea_orm::Condition::all();
    if let Some(since) = since {
        condition = condition.add(column.gte(since));
    }
    condition
}

fn window_cutoffs<C: ColumnTrait>(
    extracted_at: C,
    updated_at: Option<C>,
    window: PageWindow,
) -> sea_orm::Condition {
    let mut condition = extracted_since(extracted_at, window.extracted_since());
    if let (Some(column), Some(since)) = (updated_at, window.updated_since()) {
        condition = condition.add(column.gte(github_instant(since)));
    }
    condition
}

pub struct SeaOrmRepoRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmRepoRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

/// The current instant as RFC3339 text, for the tables that still store their
/// timestamps as text (the HTTP cache); typed columns use `Utc::now()`.
fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// An instant in the exact shape GitHub writes into the stored `updated_at`
/// text, so the comparison against that TEXT column is a like-for-like one.
///
/// GitHub's own stamps carry no fractional seconds, so a `since` that does
/// carry them is rounded up to the next whole second: `00:00:00.500Z` becomes
/// `00:00:01Z`, and a row stamped `00:00:00Z` is correctly left out. Truncating
/// instead would admit rows from up to a second before the asked-for instant.
fn github_instant(at: chrono::DateTime<chrono::Utc>) -> String {
    let at = if at.timestamp_subsec_nanos() == 0 {
        at
    } else {
        at.trunc_subsecs(0)
            .checked_add_signed(chrono::Duration::seconds(1))
            // Within a second of the largest representable instant, where
            // adding one would overflow. That instant is already past every
            // stored stamp, so it is the right bound to compare against.
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
    };
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Page-size bounds for the `OData` listings: the platform default, capped so a
/// caller cannot ask for the whole table in one request.
const LIST_LIMITS: LimitCfg = LimitCfg {
    default: 50,
    max: 200,
};

fn map_odata_error(e: &toolkit_odata::Error) -> DomainError {
    use toolkit_odata::Error as E;
    let field = match e {
        E::Db(_) | E::ParsingUnavailable(_) => return DomainError::internal(e.to_string()),
        E::InvalidFilter(_) => "$filter",
        E::InvalidOrderByField(_) => "$orderby",
        E::InvalidLimit => "limit",
        _ => "cursor",
    };
    DomainError::Validation {
        field: field.to_owned(),
        message: e.to_string(),
    }
}

fn map_scope_error(e: ScopeError) -> DomainError {
    match e {
        ScopeError::Denied(msg) => DomainError::forbidden(msg),
        ScopeError::Invalid(msg) => DomainError::internal(format!("scope invalid: {msg}")),
        ScopeError::Db(e) => DomainError::Database(e.into()),
        ScopeError::TenantNotInScope { tenant_id } => {
            DomainError::forbidden(format!("tenant {tenant_id} not in scope"))
        }
        // `ScopeError` is `#[non_exhaustive]`: variants this gear has no
        // specific answer for (today the graph-query refusals, which it can
        // never trigger) map to an internal error, like `Invalid`.
        other => DomainError::internal(format!("scope invalid: {other}")),
    }
}

fn active_model(tenant_id: Uuid, r: &RepoRecord) -> repositories::ActiveModel {
    repositories::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        node_id: ActiveValue::Set(r.node_id.clone()),
        owner: ActiveValue::Set(r.owner.clone()),
        name: ActiveValue::Set(r.name.clone()),
        full_name: ActiveValue::Set(r.full_name.clone()),
        default_branch: ActiveValue::Set(r.default_branch.clone()),
        private: ActiveValue::Set(r.private),
        pushed_at: ActiveValue::Set(r.pushed_at.clone()),
        stars: ActiveValue::Set(r.stars),
        forks: ActiveValue::Set(r.forks),
        description: ActiveValue::Set(r.description.clone()),
        clone_url: ActiveValue::Set(r.clone_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl RepoRepository for SeaOrmRepoRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: RepoRecord,
    ) -> Result<Repo, DomainError> {
        let conn = self.db.conn()?;
        repo_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list(
        &self,
        scope: &AccessScope,
        query: &ODataQuery,
    ) -> Result<Page<Repo>, DomainError> {
        let conn = self.db.conn()?;
        repo_list_in(&conn, scope, query).await
    }

    async fn list_window(
        &self,
        scope: &AccessScope,
        window: PageWindow,
    ) -> Result<Vec<Repo>, DomainError> {
        let conn = self.db.conn()?;
        repo_list_window_in(&conn, scope, window).await
    }

    async fn find_by_full_name(
        &self,
        scope: &AccessScope,
        full_name: &str,
    ) -> Result<Option<Repo>, DomainError> {
        let conn = self.db.conn()?;
        repo_find_by_full_name_in(&conn, scope, full_name).await
    }

    async fn ids_by_owner(
        &self,
        scope: &AccessScope,
        owner: &str,
    ) -> Result<Vec<i64>, DomainError> {
        #[derive(sea_orm::FromQueryResult)]
        struct RepoId {
            id: i64,
        }

        let conn = self.db.conn()?;
        // Only the column the caller wants: a repository row carries its
        // description and URLs, and an owner-wide cache clear reads every row
        // the owner has.
        let rows: Vec<RepoId> = RepoEntity::find()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(repositories::Column::Owner.eq(owner)))
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column(repositories::Column::Id)
                    .into_model::<RepoId>()
            })
            .await
            .map_err(map_scope_error)?;

        Ok(rows.into_iter().map(|row| row.id).collect())
    }
}

pub struct SeaOrmIssueRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmIssueRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn issue_active_model(tenant_id: Uuid, r: &IssueRecord) -> issues::ActiveModel {
    issues::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        node_id: ActiveValue::Set(r.node_id.clone()),
        repo_id: ActiveValue::Set(r.repo_id),
        number: ActiveValue::Set(r.number),
        title: ActiveValue::Set(r.title.clone()),
        body: ActiveValue::Set(r.body.clone()),
        state: ActiveValue::Set(r.state.clone()),
        is_pull_request: ActiveValue::Set(r.is_pull_request),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        closed_at: ActiveValue::Set(r.closed_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
        author_login: ActiveValue::Set(r.author_login.clone()),
        author_json: ActiveValue::Set(r.author_json.clone()),
        assignees_json: ActiveValue::Set(r.assignees_json.clone()),
        labels_json: ActiveValue::Set(r.labels_json.clone()),
        comments_count: ActiveValue::Set(r.comments_count),
        locked: ActiveValue::Set(r.locked),
    }
}

#[async_trait]
impl IssueRepository for SeaOrmIssueRepository {
    async fn page_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        filter: ListingFilter,
    ) -> Result<(Vec<Issue>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items = issue_list_by_repo_in(tx, &scope, repo_id, window, filter).await?;
                    let total = issue_count_by_repo_in(tx, &scope, repo_id, filter).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        issue_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: IssueRecord,
    ) -> Result<Issue, DomainError> {
        let conn = self.db.conn()?;
        issue_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        filter: ListingFilter,
    ) -> Result<Vec<Issue>, DomainError> {
        let conn = self.db.conn()?;
        issue_list_by_repo_in(&conn, scope, repo_id, window, filter).await
    }
    async fn find_by_number(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        number: i64,
    ) -> Result<Option<Issue>, DomainError> {
        let conn = self.db.conn()?;
        issue_find_by_number_in(&conn, scope, repo_id, number).await
    }
}

pub struct SeaOrmPullRequestRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmPullRequestRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn pull_request_active_model(tenant_id: Uuid, r: &PullRequestRecord) -> pull_requests::ActiveModel {
    pull_requests::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        node_id: ActiveValue::Set(r.node_id.clone()),
        repo_id: ActiveValue::Set(r.repo_id),
        number: ActiveValue::Set(r.number),
        title: ActiveValue::Set(r.title.clone()),
        body: ActiveValue::Set(r.body.clone()),
        state: ActiveValue::Set(r.state.clone()),
        draft: ActiveValue::Set(r.draft),
        merged: ActiveValue::Set(r.merged),
        head_sha: ActiveValue::Set(r.head_sha.clone()),
        base_sha: ActiveValue::Set(r.base_sha.clone()),
        lines_added: ActiveValue::Set(r.lines_added),
        lines_removed: ActiveValue::Set(r.lines_removed),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        closed_at: ActiveValue::Set(r.closed_at.clone()),
        merged_at: ActiveValue::Set(r.merged_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        head_ref: ActiveValue::Set(r.head_ref.clone()),
        base_ref: ActiveValue::Set(r.base_ref.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
        author_login: ActiveValue::Set(r.author_login.clone()),
        author_json: ActiveValue::Set(r.author_json.clone()),
        assignees_json: ActiveValue::Set(r.assignees_json.clone()),
        labels_json: ActiveValue::Set(r.labels_json.clone()),
        comments_count: ActiveValue::Set(r.comments_count),
        locked: ActiveValue::Set(r.locked),
        requested_reviewers_json: ActiveValue::Set(r.requested_reviewers_json.clone()),
    }
}

#[async_trait]
impl PullRequestRepository for SeaOrmPullRequestRepository {
    async fn page_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        filter: ListingFilter,
    ) -> Result<(Vec<PullRequest>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items =
                        pull_request_list_by_repo_in(tx, &scope, repo_id, window, filter).await?;
                    let total = pull_request_count_by_repo_in(tx, &scope, repo_id, filter).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        pull_request_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: PullRequestRecord,
    ) -> Result<PullRequest, DomainError> {
        let conn = self.db.conn()?;
        pull_request_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        filter: ListingFilter,
    ) -> Result<Vec<PullRequest>, DomainError> {
        let conn = self.db.conn()?;
        pull_request_list_by_repo_in(&conn, scope, repo_id, window, filter).await
    }
    async fn find_by_number(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        number: i64,
    ) -> Result<Option<PullRequest>, DomainError> {
        let conn = self.db.conn()?;
        let row = pull_request_find_by_number_in(&conn, scope, repo_id, number).await?;
        Ok(row.map(Into::into))
    }

    async fn find_record_by_number(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        number: i64,
    ) -> Result<Option<PullRequestRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = pull_request_find_by_number_in(&conn, scope, repo_id, number).await?;
        Ok(row.map(Into::into))
    }

    async fn open_head_shas(
        &self,
        scope: &AccessScope,
        repo_id: i64,
    ) -> Result<Vec<String>, DomainError> {
        #[derive(sea_orm::FromQueryResult)]
        struct HeadSha {
            head_sha: Option<String>,
        }

        let conn = self.db.conn()?;
        let rows: Vec<HeadSha> = PullRequestEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(pull_requests::Column::RepoId.eq(repo_id))
                    .add(pull_requests::Column::State.eq("open")),
            )
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column(pull_requests::Column::HeadSha)
                    .into_model::<HeadSha>()
            })
            .await
            .map_err(map_scope_error)?;

        Ok(rows.into_iter().filter_map(|row| row.head_sha).collect())
    }
}

pub struct SeaOrmCommitRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmCommitRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn commit_active_model(tenant_id: Uuid, r: &CommitRecord) -> commits::ActiveModel {
    commits::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        sha: ActiveValue::Set(r.sha.clone()),
        message: ActiveValue::Set(r.message.clone()),
        author_login: ActiveValue::Set(r.author_login.clone()),
        committer_login: ActiveValue::Set(r.committer_login.clone()),
        authored_at: ActiveValue::Set(r.authored_at.clone()),
        committed_at: ActiveValue::Set(r.committed_at.clone()),
        additions: ActiveValue::Set(r.additions),
        deletions: ActiveValue::Set(r.deletions),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl CommitRepository for SeaOrmCommitRepository {
    async fn page_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        since: Option<DateTimeUtc>,
    ) -> Result<(Vec<Commit>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items = commit_list_by_repo_in(tx, &scope, repo_id, window, since).await?;
                    let total = commit_count_by_repo_in(tx, &scope, repo_id, since).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        commit_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: CommitRecord,
    ) -> Result<Commit, DomainError> {
        let conn = self.db.conn()?;
        commit_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        since: Option<DateTimeUtc>,
    ) -> Result<Vec<Commit>, DomainError> {
        let conn = self.db.conn()?;
        commit_list_by_repo_in(&conn, scope, repo_id, window, since).await
    }
    async fn find_by_sha(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        sha: &str,
    ) -> Result<Option<Commit>, DomainError> {
        let conn = self.db.conn()?;
        commit_find_by_sha_in(&conn, scope, repo_id, sha).await
    }
}

pub struct SeaOrmCommentRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmCommentRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn comment_active_model(tenant_id: Uuid, r: &CommentRecord) -> comments::ActiveModel {
    comments::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        issue_number: ActiveValue::Set(r.issue_number),
        author_login: ActiveValue::Set(r.author_login.clone()),
        body: ActiveValue::Set(r.body.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
        conversation_id: ActiveValue::NotSet,
    }
}

#[async_trait]
impl CommentRepository for SeaOrmCommentRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        comment_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: CommentRecord,
    ) -> Result<Comment, DomainError> {
        let conn = self.db.conn()?;
        comment_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_issue(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        issue_number: i64,
        window: PageWindow,
    ) -> Result<Vec<Comment>, DomainError> {
        let conn = self.db.conn()?;
        comment_list_by_issue_in(&conn, scope, repo_id, issue_number, window).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
        filter: ListingFilter,
    ) -> Result<Vec<Comment>, DomainError> {
        let conn = self.db.conn()?;
        comment_list_by_repo_in(&conn, scope, repo_id, window, filter).await
    }
}

pub struct SeaOrmReviewCommentRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmReviewCommentRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn review_comment_active_model(
    tenant_id: Uuid,
    r: &ReviewCommentRecord,
) -> review_comments::ActiveModel {
    review_comments::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        pull_number: ActiveValue::Set(r.pull_number),
        author_login: ActiveValue::Set(r.author_login.clone()),
        body: ActiveValue::Set(r.body.clone()),
        path: ActiveValue::Set(r.path.clone()),
        diff_hunk: ActiveValue::Set(r.diff_hunk.clone()),
        in_reply_to_id: ActiveValue::Set(r.in_reply_to_id),
        commit_id: ActiveValue::Set(r.commit_id.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        position: ActiveValue::Set(r.position),
        original_position: ActiveValue::Set(r.original_position),
        line: ActiveValue::Set(r.line),
        original_line: ActiveValue::Set(r.original_line),
        start_line: ActiveValue::Set(r.start_line),
        original_start_line: ActiveValue::Set(r.original_start_line),
        side: ActiveValue::Set(r.side.clone()),
        start_side: ActiveValue::Set(r.start_side.clone()),
        subject_type: ActiveValue::Set(r.subject_type.clone()),
        pull_request_review_id: ActiveValue::Set(r.pull_request_review_id),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
        conversation_id: ActiveValue::NotSet,
        snippet_before: ActiveValue::Set(r.snippet_before.clone()),
        snippet_after: ActiveValue::Set(r.snippet_after.clone()),
    }
}

#[async_trait]
impl ReviewCommentRepository for SeaOrmReviewCommentRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        review_comment_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: ReviewCommentRecord,
    ) -> Result<ReviewComment, DomainError> {
        let conn = self.db.conn()?;
        review_comment_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_pull(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_number: i64,
        window: PageWindow,
    ) -> Result<Vec<ReviewComment>, DomainError> {
        let conn = self.db.conn()?;
        review_comment_list_by_pull_in(&conn, scope, repo_id, pull_number, window).await
    }
}

pub struct SeaOrmReviewRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmReviewRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn review_active_model(tenant_id: Uuid, r: &ReviewRecord) -> reviews::ActiveModel {
    reviews::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        pull_number: ActiveValue::Set(r.pull_number),
        author_login: ActiveValue::Set(r.author_login.clone()),
        state: ActiveValue::Set(r.state.clone()),
        body: ActiveValue::Set(r.body.clone()),
        commit_id: ActiveValue::Set(r.commit_id.clone()),
        submitted_at: ActiveValue::Set(r.submitted_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl ReviewRepository for SeaOrmReviewRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: ReviewRecord,
    ) -> Result<Review, DomainError> {
        let conn = self.db.conn()?;
        review_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_pull(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_number: i64,
        window: PageWindow,
    ) -> Result<Vec<Review>, DomainError> {
        let conn = self.db.conn()?;
        review_list_by_pull_in(&conn, scope, repo_id, pull_number, window).await
    }
}

pub struct SeaOrmLabelRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmLabelRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn label_active_model(tenant_id: Uuid, r: &LabelRecord) -> labels::ActiveModel {
    labels::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        name: ActiveValue::Set(r.name.clone()),
        color: ActiveValue::Set(r.color.clone()),
        is_default: ActiveValue::Set(r.is_default),
        description: ActiveValue::Set(r.description.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl LabelRepository for SeaOrmLabelRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        label_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: LabelRecord,
    ) -> Result<Label, DomainError> {
        let conn = self.db.conn()?;
        label_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Label>, DomainError> {
        let conn = self.db.conn()?;
        label_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmMilestoneRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmMilestoneRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn milestone_active_model(tenant_id: Uuid, r: &MilestoneRecord) -> milestones::ActiveModel {
    milestones::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        number: ActiveValue::Set(r.number),
        title: ActiveValue::Set(r.title.clone()),
        state: ActiveValue::Set(r.state.clone()),
        description: ActiveValue::Set(r.description.clone()),
        open_issues: ActiveValue::Set(r.open_issues),
        closed_issues: ActiveValue::Set(r.closed_issues),
        due_on: ActiveValue::Set(r.due_on.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        closed_at: ActiveValue::Set(r.closed_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl MilestoneRepository for SeaOrmMilestoneRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        milestone_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: MilestoneRecord,
    ) -> Result<Milestone, DomainError> {
        let conn = self.db.conn()?;
        milestone_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Milestone>, DomainError> {
        let conn = self.db.conn()?;
        milestone_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmReleaseRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmReleaseRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn release_active_model(tenant_id: Uuid, r: &ReleaseRecord) -> releases::ActiveModel {
    releases::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        tag_name: ActiveValue::Set(r.tag_name.clone()),
        name: ActiveValue::Set(r.name.clone()),
        draft: ActiveValue::Set(r.draft),
        prerelease: ActiveValue::Set(r.prerelease),
        body: ActiveValue::Set(r.body.clone()),
        author_login: ActiveValue::Set(r.author_login.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        published_at: ActiveValue::Set(r.published_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        assets_json: ActiveValue::Set(r.assets_json.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl ReleaseRepository for SeaOrmReleaseRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        release_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: ReleaseRecord,
    ) -> Result<Release, DomainError> {
        let conn = self.db.conn()?;
        release_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Release>, DomainError> {
        let conn = self.db.conn()?;
        release_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmBranchRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmBranchRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn branch_active_model(tenant_id: Uuid, r: &BranchRecord) -> branches::ActiveModel {
    branches::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        name: ActiveValue::Set(r.name.clone()),
        commit_sha: ActiveValue::Set(r.commit_sha.clone()),
        protected: ActiveValue::Set(r.protected),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl BranchRepository for SeaOrmBranchRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        branch_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: BranchRecord,
    ) -> Result<Branch, DomainError> {
        let conn = self.db.conn()?;
        branch_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Branch>, DomainError> {
        let conn = self.db.conn()?;
        branch_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmContributorRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmContributorRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn contributor_active_model(tenant_id: Uuid, r: &ContributorRecord) -> contributors::ActiveModel {
    contributors::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        user_id: ActiveValue::Set(r.user_id),
        // The column stays NOT NULL; anonymous contributors store ''.
        login: ActiveValue::Set(r.login.clone().unwrap_or_default()),
        account_type: ActiveValue::Set(r.account_type.clone()),
        avatar_url: ActiveValue::Set(r.avatar_url.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        // Comma-separated, as DESIGN's contributors table specifies; the
        // role names are fixed identifiers, so nothing needs escaping.
        roles: ActiveValue::Set(Some(r.roles.join(","))),
        first_seen_at: ActiveValue::Set(r.first_seen_at),
        last_seen_at: ActiveValue::Set(r.last_seen_at),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl ContributorRepository for SeaOrmContributorRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: ContributorRecord,
    ) -> Result<Contributor, DomainError> {
        let conn = self.db.conn()?;
        contributor_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Contributor>, DomainError> {
        let conn = self.db.conn()?;
        contributor_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmWorkflowRunRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmWorkflowRunRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn workflow_run_active_model(tenant_id: Uuid, r: &WorkflowRunRecord) -> workflow_runs::ActiveModel {
    workflow_runs::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        workflow_id: ActiveValue::Set(r.workflow_id),
        run_number: ActiveValue::Set(r.run_number),
        run_attempt: ActiveValue::Set(r.run_attempt),
        name: ActiveValue::Set(r.name.clone()),
        event: ActiveValue::Set(r.event.clone()),
        status: ActiveValue::Set(r.status.clone()),
        conclusion: ActiveValue::Set(r.conclusion.clone()),
        head_branch: ActiveValue::Set(r.head_branch.clone()),
        head_sha: ActiveValue::Set(r.head_sha.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        actor_login: ActiveValue::Set(r.actor_login.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl WorkflowRunRepository for SeaOrmWorkflowRunRepository {
    async fn page_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        workflow_id: Option<i64>,
        window: PageWindow,
    ) -> Result<(Vec<WorkflowRun>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items =
                        workflow_run_list_by_repo_in(tx, &scope, repo_id, workflow_id, window)
                            .await?;
                    let total =
                        workflow_run_count_by_repo_in(tx, &scope, repo_id, workflow_id).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: WorkflowRunRecord,
    ) -> Result<WorkflowRun, DomainError> {
        let conn = self.db.conn()?;
        workflow_run_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<WorkflowRun>, DomainError> {
        let conn = self.db.conn()?;
        workflow_run_list_by_repo_in(&conn, scope, repo_id, None, window).await
    }
}

pub struct SeaOrmPullRequestFileRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmPullRequestFileRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn pull_request_file_active_model(
    tenant_id: Uuid,
    r: &PullRequestFileRecord,
) -> pull_request_files::ActiveModel {
    pull_request_files::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        pull_number: ActiveValue::Set(r.pull_number),
        filename: ActiveValue::Set(r.filename.clone()),
        status: ActiveValue::Set(r.status.clone()),
        additions: ActiveValue::Set(r.additions),
        deletions: ActiveValue::Set(r.deletions),
        changes: ActiveValue::Set(r.changes),
        previous_filename: ActiveValue::Set(r.previous_filename.clone()),
        patch: ActiveValue::Set(r.patch.clone()),
        sha: ActiveValue::Set(r.sha.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl PullRequestFileRepository for SeaOrmPullRequestFileRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: PullRequestFileRecord,
    ) -> Result<PullRequestFile, DomainError> {
        let conn = self.db.conn()?;
        pull_request_file_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_pull(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_number: i64,
        window: PageWindow,
    ) -> Result<Vec<PullRequestFile>, DomainError> {
        let conn = self.db.conn()?;
        pull_request_file_list_by_pull_in(&conn, scope, repo_id, pull_number, window).await
    }
}

pub struct SeaOrmTagRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmTagRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn tag_active_model(tenant_id: Uuid, r: &TagRecord) -> tags::ActiveModel {
    tags::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        name: ActiveValue::Set(r.name.clone()),
        commit_sha: ActiveValue::Set(r.commit_sha.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl TagRepository for SeaOrmTagRepository {
    async fn delete_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        extracted_before: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        tag_delete_stale_in(&conn, scope, repo_id, extracted_before).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: TagRecord,
    ) -> Result<Tag, DomainError> {
        let conn = self.db.conn()?;
        tag_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Tag>, DomainError> {
        let conn = self.db.conn()?;
        tag_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmCommitFileRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmCommitFileRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn commit_file_active_model(tenant_id: Uuid, r: &CommitFileRecord) -> commit_files::ActiveModel {
    commit_files::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        commit_sha: ActiveValue::Set(r.commit_sha.clone()),
        filename: ActiveValue::Set(r.filename.clone()),
        status: ActiveValue::Set(r.status.clone()),
        additions: ActiveValue::Set(r.additions),
        deletions: ActiveValue::Set(r.deletions),
        changes: ActiveValue::Set(r.changes),
        previous_filename: ActiveValue::Set(r.previous_filename.clone()),
        sha: ActiveValue::Set(r.sha.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl CommitFileRepository for SeaOrmCommitFileRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: CommitFileRecord,
    ) -> Result<CommitFile, DomainError> {
        let conn = self.db.conn()?;
        commit_file_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_commit(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        commit_sha: &str,
        query: &ODataQuery,
    ) -> Result<Page<CommitFile>, DomainError> {
        let conn = self.db.conn()?;
        commit_file_list_by_commit_in(&conn, scope, repo_id, commit_sha, query).await
    }
}

pub struct SeaOrmReviewThreadRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmReviewThreadRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn review_thread_active_model(
    tenant_id: Uuid,
    r: &ReviewThreadRecord,
) -> review_threads::ActiveModel {
    review_threads::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id.clone()),
        repo_id: ActiveValue::Set(r.repo_id),
        pull_number: ActiveValue::Set(r.pull_number),
        is_resolved: ActiveValue::Set(r.is_resolved),
        is_outdated: ActiveValue::Set(r.is_outdated),
        path: ActiveValue::Set(r.path.clone()),
        line: ActiveValue::Set(r.line),
        resolved_by: ActiveValue::Set(r.resolved_by.clone()),
        comments_count: ActiveValue::Set(r.comments_count),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl ReviewThreadRepository for SeaOrmReviewThreadRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: ReviewThreadRecord,
    ) -> Result<ReviewThread, DomainError> {
        let conn = self.db.conn()?;
        review_thread_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_pull(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_number: i64,
        query: &ODataQuery,
        extracted_since: Option<DateTimeUtc>,
    ) -> Result<Page<ReviewThread>, DomainError> {
        let conn = self.db.conn()?;
        review_thread_list_by_pull_in(&conn, scope, repo_id, pull_number, query, extracted_since)
            .await
    }
}

pub struct SeaOrmCommitCommentRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmCommitCommentRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn commit_comment_active_model(
    tenant_id: Uuid,
    r: &CommitCommentRecord,
) -> commit_comments::ActiveModel {
    commit_comments::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        commit_sha: ActiveValue::Set(r.commit_sha.clone()),
        path: ActiveValue::Set(r.path.clone()),
        position: ActiveValue::Set(r.position),
        author_login: ActiveValue::Set(r.author_login.clone()),
        body: ActiveValue::Set(r.body.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl CommitCommentRepository for SeaOrmCommitCommentRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: CommitCommentRecord,
    ) -> Result<CommitComment, DomainError> {
        let conn = self.db.conn()?;
        commit_comment_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_commit(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        commit_sha: &str,
        window: PageWindow,
    ) -> Result<Vec<CommitComment>, DomainError> {
        let conn = self.db.conn()?;
        commit_comment_list_by_commit_in(&conn, scope, repo_id, commit_sha, window).await
    }
}

pub struct SeaOrmIssueEventRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmIssueEventRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn issue_event_active_model(tenant_id: Uuid, r: &IssueEventRecord) -> issue_events::ActiveModel {
    issue_events::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        issue_number: ActiveValue::Set(r.issue_number),
        event: ActiveValue::Set(r.event.clone()),
        actor_login: ActiveValue::Set(r.actor_login.clone()),
        label_name: ActiveValue::Set(r.label_name.clone()),
        assignee_login: ActiveValue::Set(r.assignee_login.clone()),
        milestone_title: ActiveValue::Set(r.milestone_title.clone()),
        commit_id: ActiveValue::Set(r.commit_id.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl IssueEventRepository for SeaOrmIssueEventRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: IssueEventRecord,
    ) -> Result<IssueEvent, DomainError> {
        let conn = self.db.conn()?;
        issue_event_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_issue(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        issue_number: i64,
        window: PageWindow,
    ) -> Result<Vec<IssueEvent>, DomainError> {
        let conn = self.db.conn()?;
        issue_event_list_by_issue_in(&conn, scope, repo_id, issue_number, window).await
    }
}

pub struct SeaOrmDeploymentRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmDeploymentRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn deployment_active_model(tenant_id: Uuid, r: &DeploymentRecord) -> deployments::ActiveModel {
    deployments::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        git_ref: ActiveValue::Set(r.git_ref.clone()),
        sha: ActiveValue::Set(r.sha.clone()),
        environment: ActiveValue::Set(r.environment.clone()),
        task: ActiveValue::Set(r.task.clone()),
        description: ActiveValue::Set(r.description.clone()),
        creator_login: ActiveValue::Set(r.creator_login.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl DeploymentRepository for SeaOrmDeploymentRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: DeploymentRecord,
    ) -> Result<Deployment, DomainError> {
        let conn = self.db.conn()?;
        deployment_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<Vec<Deployment>, DomainError> {
        let conn = self.db.conn()?;
        deployment_list_by_repo_in(&conn, scope, repo_id, window).await
    }
}

pub struct SeaOrmArtifactRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmArtifactRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn artifact_active_model(tenant_id: Uuid, r: &ArtifactRecord) -> artifacts::ActiveModel {
    artifacts::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        name: ActiveValue::Set(r.name.clone()),
        size_in_bytes: ActiveValue::Set(r.size_in_bytes),
        expired: ActiveValue::Set(r.expired),
        workflow_run_id: ActiveValue::Set(r.workflow_run_id),
        head_branch: ActiveValue::Set(r.head_branch.clone()),
        head_sha: ActiveValue::Set(r.head_sha.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        expires_at: ActiveValue::Set(r.expires_at.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl ArtifactRepository for SeaOrmArtifactRepository {
    async fn page_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<(Vec<Artifact>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items = artifact_list_by_repo_in(tx, &scope, repo_id, window).await?;
                    let total = artifact_count_by_repo_in(tx, &scope, repo_id).await?;
                    Ok((items, total))
                })
            })
            .await
    }
}

pub struct SeaOrmWorkflowRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmWorkflowRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn workflow_active_model(tenant_id: Uuid, r: &WorkflowRecord) -> workflows::ActiveModel {
    workflows::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        name: ActiveValue::Set(r.name.clone()),
        path: ActiveValue::Set(r.path.clone()),
        state: ActiveValue::Set(r.state.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl WorkflowRepository for SeaOrmWorkflowRepository {
    async fn page_by_repo(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        window: PageWindow,
    ) -> Result<(Vec<Workflow>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items = workflow_list_by_repo_in(tx, &scope, repo_id, window).await?;
                    let total = workflow_count_by_repo_in(tx, &scope, repo_id).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn find_by_id(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        id: i64,
    ) -> Result<Option<Workflow>, DomainError> {
        let conn = self.db.conn()?;
        let key = sea_orm::Condition::all().add(workflows::Column::Id.eq(id));
        workflow_find_in(&conn, scope, repo_id, key).await
    }

    async fn find_by_path(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        path: &str,
    ) -> Result<Option<Workflow>, DomainError> {
        let conn = self.db.conn()?;
        let key = sea_orm::Condition::all().add(workflows::Column::Path.eq(path));
        workflow_find_in(&conn, scope, repo_id, key).await
    }
}

pub struct SeaOrmPullRequestCommitRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmPullRequestCommitRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn pull_request_commit_active_model(
    tenant_id: Uuid,
    r: &PullRequestCommitRecord,
) -> pull_request_commits::ActiveModel {
    pull_request_commits::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        pull_number: ActiveValue::Set(r.pull_number),
        sha: ActiveValue::Set(r.sha.clone()),
        message: ActiveValue::Set(r.message.clone()),
        author_login: ActiveValue::Set(r.author_login.clone()),
        committer_login: ActiveValue::Set(r.committer_login.clone()),
        authored_at: ActiveValue::Set(r.authored_at.clone()),
        committed_at: ActiveValue::Set(r.committed_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl PullRequestCommitRepository for SeaOrmPullRequestCommitRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: PullRequestCommitRecord,
    ) -> Result<PullRequestCommit, DomainError> {
        let conn = self.db.conn()?;
        pull_request_commit_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_pull(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_number: i64,
        window: PageWindow,
    ) -> Result<Vec<PullRequestCommit>, DomainError> {
        let conn = self.db.conn()?;
        pull_request_commit_list_by_pull_in(&conn, scope, repo_id, pull_number, window).await
    }
}

pub struct SeaOrmCommitStatusRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmCommitStatusRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn commit_status_active_model(
    tenant_id: Uuid,
    r: &CommitStatusRecord,
) -> commit_statuses::ActiveModel {
    commit_statuses::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        commit_sha: ActiveValue::Set(r.commit_sha.clone()),
        state: ActiveValue::Set(r.state.clone()),
        context: ActiveValue::Set(r.context.clone()),
        description: ActiveValue::Set(r.description.clone()),
        target_url: ActiveValue::Set(r.target_url.clone()),
        creator_login: ActiveValue::Set(r.creator_login.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl CommitStatusRepository for SeaOrmCommitStatusRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: CommitStatusRecord,
    ) -> Result<CommitStatus, DomainError> {
        let conn = self.db.conn()?;
        commit_status_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_commit(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        commit_sha: &str,
        window: PageWindow,
    ) -> Result<Vec<CommitStatus>, DomainError> {
        let conn = self.db.conn()?;
        commit_status_list_by_commit_in(&conn, scope, repo_id, commit_sha, window).await
    }
}

pub struct SeaOrmWorkflowJobRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmWorkflowJobRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn workflow_job_active_model(tenant_id: Uuid, r: &WorkflowJobRecord) -> workflow_jobs::ActiveModel {
    workflow_jobs::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        run_id: ActiveValue::Set(r.run_id),
        run_attempt: ActiveValue::Set(r.run_attempt),
        name: ActiveValue::Set(r.name.clone()),
        status: ActiveValue::Set(r.status.clone()),
        conclusion: ActiveValue::Set(r.conclusion.clone()),
        head_sha: ActiveValue::Set(r.head_sha.clone()),
        runner_name: ActiveValue::Set(r.runner_name.clone()),
        started_at: ActiveValue::Set(r.started_at.clone()),
        completed_at: ActiveValue::Set(r.completed_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        steps_json: ActiveValue::Set(r.steps_json.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl WorkflowJobRepository for SeaOrmWorkflowJobRepository {
    async fn page_by_run(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        run_id: i64,
        window: PageWindow,
    ) -> Result<(Vec<WorkflowJob>, u64), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items =
                        workflow_job_list_by_run_in(tx, &scope, repo_id, run_id, window).await?;
                    let total = workflow_job_count_by_run_in(tx, &scope, repo_id, run_id).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: WorkflowJobRecord,
    ) -> Result<WorkflowJob, DomainError> {
        let conn = self.db.conn()?;
        workflow_job_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_run(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        run_id: i64,
        window: PageWindow,
    ) -> Result<Vec<WorkflowJob>, DomainError> {
        let conn = self.db.conn()?;
        workflow_job_list_by_run_in(&conn, scope, repo_id, run_id, window).await
    }
}

pub struct SeaOrmIssueReactionRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmIssueReactionRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn issue_reaction_active_model(
    tenant_id: Uuid,
    r: &IssueReactionRecord,
) -> issue_reactions::ActiveModel {
    issue_reactions::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        issue_number: ActiveValue::Set(r.issue_number),
        content: ActiveValue::Set(r.content.clone()),
        user_login: ActiveValue::Set(r.user_login.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl IssueReactionRepository for SeaOrmIssueReactionRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: IssueReactionRecord,
    ) -> Result<IssueReaction, DomainError> {
        let conn = self.db.conn()?;
        issue_reaction_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_issue(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        issue_number: i64,
        window: PageWindow,
    ) -> Result<Vec<IssueReaction>, DomainError> {
        let conn = self.db.conn()?;
        issue_reaction_list_by_issue_in(&conn, scope, repo_id, issue_number, window).await
    }
}

pub struct SeaOrmCheckRunRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmCheckRunRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn check_run_active_model(tenant_id: Uuid, r: &CheckRunRecord) -> check_runs::ActiveModel {
    check_runs::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_id: ActiveValue::Set(r.repo_id),
        head_sha: ActiveValue::Set(r.head_sha.clone()),
        name: ActiveValue::Set(r.name.clone()),
        status: ActiveValue::Set(r.status.clone()),
        conclusion: ActiveValue::Set(r.conclusion.clone()),
        started_at: ActiveValue::Set(r.started_at.clone()),
        completed_at: ActiveValue::Set(r.completed_at.clone()),
        html_url: ActiveValue::Set(r.html_url.clone()),
        details_url: ActiveValue::Set(r.details_url.clone()),
        check_suite_id: ActiveValue::Set(r.check_suite_id),
        app_slug: ActiveValue::Set(r.app_slug.clone()),
        app_name: ActiveValue::Set(r.app_name.clone()),
        output_title: ActiveValue::Set(r.output_title.clone()),
        output_summary: ActiveValue::Set(r.output_summary.clone()),
        annotations_count: ActiveValue::Set(r.annotations_count),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl CheckRunRepository for SeaOrmCheckRunRepository {
    async fn page_by_commit(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        head_sha: &str,
        window: PageWindow,
    ) -> Result<(Vec<CheckRun>, u64), DomainError> {
        let scope = scope.clone();
        let head_sha = head_sha.to_owned();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let items =
                        check_run_list_by_commit_in(tx, &scope, repo_id, &head_sha, window).await?;
                    let total =
                        check_run_count_by_commit_in(tx, &scope, repo_id, &head_sha).await?;
                    Ok((items, total))
                })
            })
            .await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: CheckRunRecord,
    ) -> Result<CheckRun, DomainError> {
        let conn = self.db.conn()?;
        check_run_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_commit(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        head_sha: &str,
        window: PageWindow,
    ) -> Result<Vec<CheckRun>, DomainError> {
        let conn = self.db.conn()?;
        check_run_list_by_commit_in(&conn, scope, repo_id, head_sha, window).await
    }
}

pub struct SeaOrmIssueTimelineRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmIssueTimelineRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn issue_timeline_active_model(
    tenant_id: Uuid,
    r: &IssueTimelineEventRecord,
) -> issue_timeline::ActiveModel {
    issue_timeline::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        issue_number: ActiveValue::Set(r.issue_number),
        position: ActiveValue::Set(r.position),
        event: ActiveValue::Set(r.event.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        actor_login: ActiveValue::Set(r.actor_login.clone()),
        payload_json: ActiveValue::Set(r.payload_json.clone()),
        extracted_at: ActiveValue::Set(Some(Utc::now())),
    }
}

#[async_trait]
impl IssueTimelineRepository for SeaOrmIssueTimelineRepository {
    async fn delete_by_issues(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        issue_numbers: &[i64],
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        issue_timeline_delete_by_issues_in(&conn, scope, repo_id, issue_numbers).await
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: IssueTimelineEventRecord,
    ) -> Result<IssueTimelineEvent, DomainError> {
        let conn = self.db.conn()?;
        issue_timeline_upsert_in(&conn, scope, tenant_id, record).await
    }

    async fn list_by_issue(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        issue_number: i64,
        window: PageWindow,
    ) -> Result<Vec<IssueTimelineEvent>, DomainError> {
        let conn = self.db.conn()?;
        issue_timeline_list_by_issue_in(&conn, scope, repo_id, issue_number, window).await
    }
}

async fn repo_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: RepoRecord,
) -> Result<Repo, DomainError> {
    let on_conflict = SecureOnConflict::<RepoEntity>::columns([
        repositories::Column::TenantId,
        repositories::Column::Id,
    ])
    .update_columns([
        repositories::Column::NodeId,
        repositories::Column::Owner,
        repositories::Column::Name,
        repositories::Column::FullName,
        repositories::Column::DefaultBranch,
        repositories::Column::Private,
        repositories::Column::PushedAt,
        repositories::Column::Stars,
        repositories::Column::Forks,
        repositories::Column::Description,
        repositories::Column::CloneUrl,
        repositories::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = active_model(tenant_id, &record);
    RepoEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Repo {
        id: record.id,
        node_id: record.node_id,
        owner: record.owner,
        name: record.name,
        full_name: record.full_name,
        default_branch: record.default_branch,
        private: record.private,
        pushed_at: record.pushed_at,
        stars: record.stars,
        forks: record.forks,
        description: record.description,
        clone_url: record.clone_url,
    })
}

async fn repo_list_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    query: &ODataQuery,
) -> Result<Page<Repo>, DomainError> {
    paginate_odata::<RepoField, RepoODataMapper, _, _, _, _>(
        RepoEntity::find().secure().scope_with(scope),
        conn,
        query,
        ("full_name", SortDir::Asc),
        LIST_LIMITS,
        Into::into,
    )
    .await
    .map_err(|e| map_odata_error(&e))
}

async fn repo_list_window_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    window: PageWindow,
) -> Result<Vec<Repo>, DomainError> {
    let rows = RepoEntity::find()
        .secure()
        .scope_with(scope)
        .order_by(repositories::Column::FullName, Order::Asc)
        // Unique tie-break: two rows may share a full name, and equal sort
        // keys must not shuffle between adjacent page windows.
        .order_by(repositories::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            repositories::Column::ExtractedAt,
            None,
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn repo_find_by_full_name_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    full_name: &str,
) -> Result<Option<Repo>, DomainError> {
    let row = RepoEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(repositories::Column::FullName.eq(full_name)))
        .one(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(row.map(Into::into))
}

async fn issue_count_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    filter: ListingFilter,
) -> Result<u64, DomainError> {
    let mut condition = sea_orm::Condition::all().add(issues::Column::RepoId.eq(repo_id));
    if let Some(state) = filter.state {
        condition = condition.add(issues::Column::State.eq(state.as_str()));
    }
    if let Some(since) = filter.since {
        condition = condition.add(issues::Column::UpdatedAt.gte(github_instant(since)));
    }
    IssueEntity::find()
        .secure()
        .scope_with(scope)
        .filter(condition)
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn issue_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = IssueEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(issues::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(issues::Column::ExtractedAt.lt(extracted_before))
                        .add(issues::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn issue_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: IssueRecord,
) -> Result<Issue, DomainError> {
    let on_conflict =
        SecureOnConflict::<IssueEntity>::columns([issues::Column::TenantId, issues::Column::Id])
            .update_columns([
                issues::Column::AuthorLogin,
                issues::Column::AuthorJson,
                issues::Column::AssigneesJson,
                issues::Column::LabelsJson,
                issues::Column::CommentsCount,
                issues::Column::Locked,
                issues::Column::NodeId,
                issues::Column::RepoId,
                issues::Column::Number,
                issues::Column::Title,
                issues::Column::Body,
                issues::Column::State,
                issues::Column::IsPullRequest,
                issues::Column::CreatedAt,
                issues::Column::UpdatedAt,
                issues::Column::ClosedAt,
                issues::Column::HtmlUrl,
                issues::Column::ExtractedAt,
            ])
            .map_err(map_scope_error)?;

    let model = issue_active_model(tenant_id, &record);
    IssueEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    let row = StoredRow::new(record.repo_id, record.number);
    Ok(Issue {
        id: record.id,
        node_id: record.node_id,
        repo_id: record.repo_id,
        number: record.number,
        title: record.title,
        body: record.body,
        state: record.state,
        is_pull_request: record.is_pull_request,
        created_at: record.created_at,
        updated_at: record.updated_at,
        closed_at: record.closed_at,
        html_url: record.html_url,
        author_login: record.author_login,
        author: decode::<StoredActor>("author_json", row, record.author_json.as_deref())
            .map(Into::into),
        assignees: decode_list::<StoredActor, _>(
            "assignees_json",
            row,
            record.assignees_json.as_deref(),
        ),
        labels: decode_list::<StoredLabel, _>("labels_json", row, record.labels_json.as_deref()),
        comments_count: record.comments_count,
        locked: record.locked,
    })
}

async fn issue_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
    filter: ListingFilter,
) -> Result<Vec<Issue>, DomainError> {
    let mut condition = sea_orm::Condition::all().add(issues::Column::RepoId.eq(repo_id));
    if let Some(state) = filter.state {
        condition = condition.add(issues::Column::State.eq(state.as_str()));
    }
    if let Some(since) = filter.since {
        condition = condition.add(issues::Column::UpdatedAt.gte(github_instant(since)));
    }
    let (sort_column, direction) = (
        match filter.sort {
            ListingSort::Created => issues::Column::CreatedAt,
            ListingSort::Updated => issues::Column::UpdatedAt,
        },
        match filter.direction {
            ListingDirection::Asc => Order::Asc,
            ListingDirection::Desc => Order::Desc,
        },
    );
    let rows = IssueEntity::find()
        .secure()
        .scope_with(scope)
        .filter(condition)
        .order_by(sort_column, direction)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(issues::Column::Number, Order::Asc)
        .order_by(issues::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            issues::Column::ExtractedAt,
            Some(issues::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn issue_find_by_number_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    number: i64,
) -> Result<Option<Issue>, DomainError> {
    let row = IssueEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(issues::Column::RepoId.eq(repo_id))
                .add(issues::Column::Number.eq(number)),
        )
        .one(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(row.map(Into::into))
}

async fn pull_request_count_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    filter: ListingFilter,
) -> Result<u64, DomainError> {
    let mut condition = sea_orm::Condition::all().add(pull_requests::Column::RepoId.eq(repo_id));
    if let Some(state) = filter.state {
        condition = condition.add(pull_requests::Column::State.eq(state.as_str()));
    }
    if let Some(since) = filter.since {
        condition = condition.add(pull_requests::Column::UpdatedAt.gte(github_instant(since)));
    }
    PullRequestEntity::find()
        .secure()
        .scope_with(scope)
        .filter(condition)
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn pull_request_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = PullRequestEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(pull_requests::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(pull_requests::Column::ExtractedAt.lt(extracted_before))
                        .add(pull_requests::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

const PULL_REQUEST_LISTING_COLUMNS: [pull_requests::Column; 24] = [
    pull_requests::Column::AuthorLogin,
    pull_requests::Column::AuthorJson,
    pull_requests::Column::AssigneesJson,
    pull_requests::Column::LabelsJson,
    pull_requests::Column::Locked,
    pull_requests::Column::RequestedReviewersJson,
    pull_requests::Column::NodeId,
    pull_requests::Column::RepoId,
    pull_requests::Column::Number,
    pull_requests::Column::Title,
    pull_requests::Column::Body,
    pull_requests::Column::State,
    pull_requests::Column::Draft,
    pull_requests::Column::Merged,
    pull_requests::Column::HeadSha,
    pull_requests::Column::BaseSha,
    pull_requests::Column::CreatedAt,
    pull_requests::Column::UpdatedAt,
    pull_requests::Column::ClosedAt,
    pull_requests::Column::MergedAt,
    pull_requests::Column::HtmlUrl,
    pull_requests::Column::HeadRef,
    pull_requests::Column::BaseRef,
    pull_requests::Column::ExtractedAt,
];

async fn write_pull_request_row_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: &PullRequestRecord,
    update_columns: impl IntoIterator<Item = pull_requests::Column>,
) -> Result<(), DomainError> {
    let on_conflict = SecureOnConflict::<PullRequestEntity>::columns([
        pull_requests::Column::TenantId,
        pull_requests::Column::Id,
    ])
    .update_columns(update_columns)
    .map_err(map_scope_error)?;

    let model = pull_request_active_model(tenant_id, record);
    PullRequestEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(())
}

async fn pull_request_listing_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: PullRequestRecord,
) -> Result<(), DomainError> {
    write_pull_request_row_in(
        conn,
        scope,
        tenant_id,
        &record,
        PULL_REQUEST_LISTING_COLUMNS,
    )
    .await
}

async fn pull_request_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: PullRequestRecord,
) -> Result<PullRequest, DomainError> {
    write_pull_request_row_in(
        conn,
        scope,
        tenant_id,
        &record,
        PULL_REQUEST_LISTING_COLUMNS.into_iter().chain([
            pull_requests::Column::CommentsCount,
            pull_requests::Column::LinesAdded,
            pull_requests::Column::LinesRemoved,
        ]),
    )
    .await?;

    let row = StoredRow::new(record.repo_id, record.number);
    Ok(PullRequest {
        id: record.id,
        node_id: record.node_id,
        repo_id: record.repo_id,
        number: record.number,
        title: record.title,
        body: record.body,
        state: record.state,
        draft: record.draft,
        merged: record.merged,
        head_sha: record.head_sha,
        base_sha: record.base_sha,
        lines_added: record.lines_added,
        lines_removed: record.lines_removed,
        created_at: record.created_at,
        updated_at: record.updated_at,
        closed_at: record.closed_at,
        merged_at: record.merged_at,
        html_url: record.html_url,
        head_ref: record.head_ref,
        base_ref: record.base_ref,
        author_login: record.author_login,
        author: decode::<StoredActor>("author_json", row, record.author_json.as_deref())
            .map(Into::into),
        assignees: decode_list::<StoredActor, _>(
            "assignees_json",
            row,
            record.assignees_json.as_deref(),
        ),
        labels: decode_list::<StoredLabel, _>("labels_json", row, record.labels_json.as_deref()),
        comments_count: record.comments_count,
        locked: record.locked,
        requested_reviewers: decode_list::<StoredActor, _>(
            "requested_reviewers_json",
            row,
            record.requested_reviewers_json.as_deref(),
        ),
    })
}

async fn pull_request_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
    filter: ListingFilter,
) -> Result<Vec<PullRequest>, DomainError> {
    let mut condition = sea_orm::Condition::all().add(pull_requests::Column::RepoId.eq(repo_id));
    if let Some(state) = filter.state {
        condition = condition.add(pull_requests::Column::State.eq(state.as_str()));
    }
    if let Some(since) = filter.since {
        condition = condition.add(pull_requests::Column::UpdatedAt.gte(github_instant(since)));
    }
    let (sort_column, direction) = (
        match filter.sort {
            ListingSort::Created => pull_requests::Column::CreatedAt,
            ListingSort::Updated => pull_requests::Column::UpdatedAt,
        },
        match filter.direction {
            ListingDirection::Asc => Order::Asc,
            ListingDirection::Desc => Order::Desc,
        },
    );
    let rows = PullRequestEntity::find()
        .secure()
        .scope_with(scope)
        .filter(condition)
        .order_by(sort_column, direction)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(pull_requests::Column::Number, Order::Asc)
        .order_by(pull_requests::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            pull_requests::Column::ExtractedAt,
            Some(pull_requests::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn pull_request_find_by_number_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    number: i64,
) -> Result<Option<pull_requests::Model>, DomainError> {
    PullRequestEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(pull_requests::Column::RepoId.eq(repo_id))
                .add(pull_requests::Column::Number.eq(number)),
        )
        .one(conn)
        .await
        .map_err(map_scope_error)
}

async fn commit_count_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    since: Option<DateTimeUtc>,
) -> Result<u64, DomainError> {
    CommitEntity::find()
        .secure()
        .scope_with(scope)
        .filter(commit_listing_condition(repo_id, since))
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn commit_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = CommitEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(commits::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(commits::Column::ExtractedAt.lt(extracted_before))
                        .add(commits::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

const COMMIT_LISTING_COLUMNS: [commits::Column; 7] = [
    commits::Column::Message,
    commits::Column::AuthorLogin,
    commits::Column::CommitterLogin,
    commits::Column::AuthoredAt,
    commits::Column::CommittedAt,
    commits::Column::HtmlUrl,
    commits::Column::ExtractedAt,
];

async fn write_commit_row_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: &CommitRecord,
    update_columns: impl IntoIterator<Item = commits::Column>,
) -> Result<(), DomainError> {
    let on_conflict = SecureOnConflict::<CommitEntity>::columns([
        commits::Column::TenantId,
        commits::Column::RepoId,
        commits::Column::Sha,
    ])
    .update_columns(update_columns)
    .map_err(map_scope_error)?;

    let model = commit_active_model(tenant_id, record);
    CommitEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(())
}

async fn commit_listing_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CommitRecord,
) -> Result<(), DomainError> {
    write_commit_row_in(conn, scope, tenant_id, &record, COMMIT_LISTING_COLUMNS).await
}

async fn commit_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CommitRecord,
) -> Result<Commit, DomainError> {
    write_commit_row_in(
        conn,
        scope,
        tenant_id,
        &record,
        COMMIT_LISTING_COLUMNS
            .into_iter()
            .chain([commits::Column::Additions, commits::Column::Deletions]),
    )
    .await?;

    Ok(Commit {
        repo_id: record.repo_id,
        sha: record.sha,
        message: record.message,
        author_login: record.author_login,
        committer_login: record.committer_login,
        authored_at: record.authored_at,
        committed_at: record.committed_at,
        additions: record.additions,
        deletions: record.deletions,
        html_url: record.html_url,
    })
}

/// One repository's commits, narrowed to those committed at or after
/// `since`. The count and the page must share it, or the two disagree.
fn commit_listing_condition(repo_id: i64, since: Option<DateTimeUtc>) -> sea_orm::Condition {
    let mut condition = sea_orm::Condition::all().add(commits::Column::RepoId.eq(repo_id));
    if let Some(since) = since {
        condition = condition.add(commits::Column::CommittedAt.gte(github_instant(since)));
    }
    condition
}

async fn commit_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
    since: Option<DateTimeUtc>,
) -> Result<Vec<Commit>, DomainError> {
    let rows = CommitEntity::find()
        .secure()
        .scope_with(scope)
        .filter(commit_listing_condition(repo_id, since))
        .order_by(commits::Column::CommittedAt, Order::Desc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(commits::Column::Sha, Order::Asc)
        .filter(window_cutoffs(
            commits::Column::ExtractedAt,
            Some(commits::Column::CommittedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn commit_find_by_sha_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    sha: &str,
) -> Result<Option<Commit>, DomainError> {
    let row = CommitEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(commits::Column::RepoId.eq(repo_id))
                .add(commits::Column::Sha.eq(sha)),
        )
        .one(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(row.map(Into::into))
}

async fn comment_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = CommentEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(comments::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(comments::Column::ExtractedAt.lt(extracted_before))
                        .add(comments::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn comment_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CommentRecord,
) -> Result<Comment, DomainError> {
    let on_conflict = SecureOnConflict::<CommentEntity>::columns([
        comments::Column::TenantId,
        comments::Column::Id,
    ])
    .update_columns([
        comments::Column::RepoId,
        comments::Column::IssueNumber,
        comments::Column::AuthorLogin,
        comments::Column::Body,
        comments::Column::CreatedAt,
        comments::Column::UpdatedAt,
        comments::Column::HtmlUrl,
        comments::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = comment_active_model(tenant_id, &record);
    CommentEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Comment {
        id: record.id,
        repo_id: record.repo_id,
        issue_number: record.issue_number,
        author_login: record.author_login,
        body: record.body,
        created_at: record.created_at,
        updated_at: record.updated_at,
        html_url: record.html_url,
    })
}

async fn comment_list_by_issue_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    issue_number: i64,
    window: PageWindow,
) -> Result<Vec<Comment>, DomainError> {
    let rows = CommentEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(comments::Column::RepoId.eq(repo_id))
                .add(comments::Column::IssueNumber.eq(issue_number)),
        )
        .order_by(comments::Column::CreatedAt, Order::Asc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(comments::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            comments::Column::ExtractedAt,
            Some(comments::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn comment_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
    filter: ListingFilter,
) -> Result<Vec<Comment>, DomainError> {
    let mut condition = sea_orm::Condition::all().add(comments::Column::RepoId.eq(repo_id));
    if let Some(since) = filter.since {
        condition = condition.add(comments::Column::UpdatedAt.gte(github_instant(since)));
    }
    let sort_column = match filter.sort {
        ListingSort::Created => comments::Column::CreatedAt,
        ListingSort::Updated => comments::Column::UpdatedAt,
    };
    let direction = match filter.direction {
        ListingDirection::Asc => Order::Asc,
        ListingDirection::Desc => Order::Desc,
    };
    let rows = CommentEntity::find()
        .secure()
        .scope_with(scope)
        .filter(condition)
        .order_by(sort_column, direction)
        .order_by(comments::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            comments::Column::ExtractedAt,
            Some(comments::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn review_comment_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = ReviewCommentEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(review_comments::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(review_comments::Column::ExtractedAt.lt(extracted_before))
                        .add(review_comments::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn review_comment_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: ReviewCommentRecord,
) -> Result<ReviewComment, DomainError> {
    let on_conflict = SecureOnConflict::<ReviewCommentEntity>::columns([
        review_comments::Column::TenantId,
        review_comments::Column::Id,
    ])
    .update_columns([
        review_comments::Column::RepoId,
        review_comments::Column::PullNumber,
        review_comments::Column::AuthorLogin,
        review_comments::Column::Body,
        review_comments::Column::Path,
        review_comments::Column::DiffHunk,
        review_comments::Column::InReplyToId,
        review_comments::Column::CommitId,
        review_comments::Column::CreatedAt,
        review_comments::Column::UpdatedAt,
        review_comments::Column::HtmlUrl,
        review_comments::Column::Position,
        review_comments::Column::Line,
        review_comments::Column::OriginalLine,
        review_comments::Column::StartLine,
        review_comments::Column::OriginalStartLine,
        review_comments::Column::Side,
        review_comments::Column::StartSide,
        review_comments::Column::SubjectType,
        review_comments::Column::OriginalPosition,
        review_comments::Column::PullRequestReviewId,
        review_comments::Column::SnippetBefore,
        review_comments::Column::SnippetAfter,
        review_comments::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = review_comment_active_model(tenant_id, &record);
    ReviewCommentEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(ReviewComment {
        id: record.id,
        repo_id: record.repo_id,
        pull_number: record.pull_number,
        author_login: record.author_login,
        body: record.body,
        path: record.path,
        diff_hunk: record.diff_hunk,
        in_reply_to_id: record.in_reply_to_id,
        commit_id: record.commit_id,
        created_at: record.created_at,
        updated_at: record.updated_at,
        html_url: record.html_url,
        position: record.position,
        original_position: record.original_position,
        line: record.line,
        original_line: record.original_line,
        start_line: record.start_line,
        original_start_line: record.original_start_line,
        side: record.side,
        start_side: record.start_side,
        subject_type: record.subject_type,
        pull_request_review_id: record.pull_request_review_id,
        snippet_before: record.snippet_before,
        snippet_after: record.snippet_after,
    })
}

async fn review_comment_list_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
    window: PageWindow,
) -> Result<Vec<ReviewComment>, DomainError> {
    let rows = ReviewCommentEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(review_comments::Column::RepoId.eq(repo_id))
                .add(review_comments::Column::PullNumber.eq(pull_number)),
        )
        .order_by(review_comments::Column::CreatedAt, Order::Asc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(review_comments::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            review_comments::Column::ExtractedAt,
            Some(review_comments::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn review_delete_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
) -> Result<u64, DomainError> {
    let result = ReviewEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(reviews::Column::RepoId.eq(repo_id))
                .add(reviews::Column::PullNumber.eq(pull_number)),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn review_thread_delete_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
) -> Result<u64, DomainError> {
    let result = ReviewThreadEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(review_threads::Column::RepoId.eq(repo_id))
                .add(review_threads::Column::PullNumber.eq(pull_number)),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn pull_request_file_delete_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
) -> Result<u64, DomainError> {
    let result = PullRequestFileEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(pull_request_files::Column::RepoId.eq(repo_id))
                .add(pull_request_files::Column::PullNumber.eq(pull_number)),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn pull_request_commit_delete_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
) -> Result<u64, DomainError> {
    let result = PullRequestCommitEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(pull_request_commits::Column::RepoId.eq(repo_id))
                .add(pull_request_commits::Column::PullNumber.eq(pull_number)),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn review_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: ReviewRecord,
) -> Result<Review, DomainError> {
    let on_conflict =
        SecureOnConflict::<ReviewEntity>::columns([reviews::Column::TenantId, reviews::Column::Id])
            .update_columns([
                reviews::Column::RepoId,
                reviews::Column::PullNumber,
                reviews::Column::AuthorLogin,
                reviews::Column::State,
                reviews::Column::Body,
                reviews::Column::CommitId,
                reviews::Column::SubmittedAt,
                reviews::Column::HtmlUrl,
                reviews::Column::ExtractedAt,
            ])
            .map_err(map_scope_error)?;

    let model = review_active_model(tenant_id, &record);
    ReviewEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Review {
        id: record.id,
        repo_id: record.repo_id,
        pull_number: record.pull_number,
        author_login: record.author_login,
        state: record.state,
        body: record.body,
        commit_id: record.commit_id,
        submitted_at: record.submitted_at,
        html_url: record.html_url,
    })
}

async fn review_list_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
    window: PageWindow,
) -> Result<Vec<Review>, DomainError> {
    let rows = ReviewEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(reviews::Column::RepoId.eq(repo_id))
                .add(reviews::Column::PullNumber.eq(pull_number)),
        )
        .order_by(reviews::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            reviews::Column::ExtractedAt,
            Some(reviews::Column::SubmittedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn label_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = LabelEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(labels::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(labels::Column::ExtractedAt.lt(extracted_before))
                        .add(labels::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn label_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: LabelRecord,
) -> Result<Label, DomainError> {
    let on_conflict =
        SecureOnConflict::<LabelEntity>::columns([labels::Column::TenantId, labels::Column::Id])
            .update_columns([
                labels::Column::RepoId,
                labels::Column::Name,
                labels::Column::Color,
                labels::Column::IsDefault,
                labels::Column::Description,
                labels::Column::ExtractedAt,
            ])
            .map_err(map_scope_error)?;

    let model = label_active_model(tenant_id, &record);
    LabelEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Label {
        id: record.id,
        repo_id: record.repo_id,
        name: record.name,
        color: record.color,
        is_default: record.is_default,
        description: record.description,
    })
}

async fn label_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Label>, DomainError> {
    let rows = LabelEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(labels::Column::RepoId.eq(repo_id)))
        .order_by(labels::Column::Name, Order::Asc)
        .order_by(labels::Column::Id, Order::Asc)
        .filter(window_cutoffs(labels::Column::ExtractedAt, None, window))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn milestone_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = MilestoneEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(milestones::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(milestones::Column::ExtractedAt.lt(extracted_before))
                        .add(milestones::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn milestone_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: MilestoneRecord,
) -> Result<Milestone, DomainError> {
    let on_conflict = SecureOnConflict::<MilestoneEntity>::columns([
        milestones::Column::TenantId,
        milestones::Column::Id,
    ])
    .update_columns([
        milestones::Column::RepoId,
        milestones::Column::Number,
        milestones::Column::Title,
        milestones::Column::State,
        milestones::Column::Description,
        milestones::Column::OpenIssues,
        milestones::Column::ClosedIssues,
        milestones::Column::DueOn,
        milestones::Column::CreatedAt,
        milestones::Column::UpdatedAt,
        milestones::Column::ClosedAt,
        milestones::Column::HtmlUrl,
        milestones::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = milestone_active_model(tenant_id, &record);
    MilestoneEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Milestone {
        id: record.id,
        repo_id: record.repo_id,
        number: record.number,
        title: record.title,
        state: record.state,
        description: record.description,
        open_issues: record.open_issues,
        closed_issues: record.closed_issues,
        due_on: record.due_on,
        created_at: record.created_at,
        updated_at: record.updated_at,
        closed_at: record.closed_at,
        html_url: record.html_url,
    })
}

async fn milestone_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Milestone>, DomainError> {
    let rows = MilestoneEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(milestones::Column::RepoId.eq(repo_id)))
        .order_by(milestones::Column::Number, Order::Asc)
        .order_by(milestones::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            milestones::Column::ExtractedAt,
            Some(milestones::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn release_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = ReleaseEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(releases::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(releases::Column::ExtractedAt.lt(extracted_before))
                        .add(releases::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn release_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: ReleaseRecord,
) -> Result<Release, DomainError> {
    let on_conflict = SecureOnConflict::<ReleaseEntity>::columns([
        releases::Column::TenantId,
        releases::Column::Id,
    ])
    .update_columns([
        releases::Column::RepoId,
        releases::Column::TagName,
        releases::Column::Name,
        releases::Column::Draft,
        releases::Column::Prerelease,
        releases::Column::Body,
        releases::Column::AuthorLogin,
        releases::Column::CreatedAt,
        releases::Column::PublishedAt,
        releases::Column::HtmlUrl,
        releases::Column::AssetsJson,
        releases::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = release_active_model(tenant_id, &record);
    ReleaseEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Release {
        id: record.id,
        repo_id: record.repo_id,
        tag_name: record.tag_name,
        name: record.name,
        draft: record.draft,
        prerelease: record.prerelease,
        body: record.body,
        author_login: record.author_login,
        created_at: record.created_at,
        published_at: record.published_at,
        html_url: record.html_url,
        assets: decode_list::<StoredAsset, _>(
            "assets_json",
            StoredRow::new(record.repo_id, record.id),
            record.assets_json.as_deref(),
        ),
    })
}

async fn release_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Release>, DomainError> {
    let rows = ReleaseEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(releases::Column::RepoId.eq(repo_id)))
        .order_by(releases::Column::CreatedAt, Order::Desc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(releases::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            releases::Column::ExtractedAt,
            Some(releases::Column::CreatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn branch_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = BranchEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(branches::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(branches::Column::ExtractedAt.lt(extracted_before))
                        .add(branches::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn branch_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: BranchRecord,
) -> Result<Branch, DomainError> {
    let on_conflict = SecureOnConflict::<BranchEntity>::columns([
        branches::Column::TenantId,
        branches::Column::RepoId,
        branches::Column::Name,
    ])
    .update_columns([
        branches::Column::CommitSha,
        branches::Column::Protected,
        branches::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = branch_active_model(tenant_id, &record);
    BranchEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Branch {
        repo_id: record.repo_id,
        name: record.name,
        commit_sha: record.commit_sha,
        protected: record.protected,
    })
}

async fn branch_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Branch>, DomainError> {
    let rows = BranchEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(branches::Column::RepoId.eq(repo_id)))
        .order_by(branches::Column::Name, Order::Asc)
        .filter(window_cutoffs(branches::Column::ExtractedAt, None, window))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn contributor_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: ContributorRecord,
) -> Result<Contributor, DomainError> {
    let on_conflict = SecureOnConflict::<ContributorEntity>::columns([
        contributors::Column::TenantId,
        contributors::Column::RepoId,
        contributors::Column::UserId,
    ])
    .update_columns([
        contributors::Column::Login,
        contributors::Column::AccountType,
        contributors::Column::AvatarUrl,
        contributors::Column::HtmlUrl,
        contributors::Column::Roles,
        contributors::Column::FirstSeenAt,
        contributors::Column::LastSeenAt,
        contributors::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = contributor_active_model(tenant_id, &record);
    ContributorEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Contributor {
        repo_id: record.repo_id,
        user_id: record.user_id,
        login: record.login,
        account_type: record.account_type,
        avatar_url: record.avatar_url,
        html_url: record.html_url,
        roles: record.roles,
        first_seen_at: record.first_seen_at,
        last_seen_at: record.last_seen_at,
    })
}

async fn contributor_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Contributor>, DomainError> {
    let rows = ContributorEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(contributors::Column::RepoId.eq(repo_id)))
        // Derived contributors carry no activity count to rank by, so
        // the unique key is the whole ordering.
        .order_by(contributors::Column::UserId, Order::Asc)
        .filter(window_cutoffs(
            contributors::Column::ExtractedAt,
            None,
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

/// The stored rows for the people a write is about, so a merge reads what it
/// is going to overwrite rather than a fixed first page of the table.
async fn contributor_list_by_ids_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    user_ids: &[i64],
) -> Result<Vec<Contributor>, DomainError> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = ContributorEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(contributors::Column::RepoId.eq(repo_id))
                .add(contributors::Column::UserId.is_in(user_ids.iter().copied())),
        )
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

fn workflow_runs_of(repo_id: i64, workflow_id: Option<i64>) -> sea_orm::Condition {
    let mut condition = sea_orm::Condition::all().add(workflow_runs::Column::RepoId.eq(repo_id));
    if let Some(workflow_id) = workflow_id {
        condition = condition.add(workflow_runs::Column::WorkflowId.eq(workflow_id));
    }
    condition
}

async fn workflow_run_count_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    workflow_id: Option<i64>,
) -> Result<u64, DomainError> {
    WorkflowRunEntity::find()
        .secure()
        .scope_with(scope)
        .filter(workflow_runs_of(repo_id, workflow_id))
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn workflow_run_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: WorkflowRunRecord,
) -> Result<WorkflowRun, DomainError> {
    let on_conflict = SecureOnConflict::<WorkflowRunEntity>::columns([
        workflow_runs::Column::TenantId,
        workflow_runs::Column::Id,
    ])
    .update_columns([
        workflow_runs::Column::RepoId,
        workflow_runs::Column::WorkflowId,
        workflow_runs::Column::RunNumber,
        workflow_runs::Column::RunAttempt,
        workflow_runs::Column::Name,
        workflow_runs::Column::Event,
        workflow_runs::Column::Status,
        workflow_runs::Column::Conclusion,
        workflow_runs::Column::HeadBranch,
        workflow_runs::Column::HeadSha,
        workflow_runs::Column::CreatedAt,
        workflow_runs::Column::UpdatedAt,
        workflow_runs::Column::HtmlUrl,
        workflow_runs::Column::ActorLogin,
        workflow_runs::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = workflow_run_active_model(tenant_id, &record);
    WorkflowRunEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(WorkflowRun {
        id: record.id,
        repo_id: record.repo_id,
        workflow_id: record.workflow_id,
        run_number: record.run_number,
        run_attempt: record.run_attempt,
        name: record.name,
        event: record.event,
        status: record.status,
        conclusion: record.conclusion,
        head_branch: record.head_branch,
        head_sha: record.head_sha,
        created_at: record.created_at,
        updated_at: record.updated_at,
        html_url: record.html_url,
        actor_login: record.actor_login,
    })
}

async fn workflow_run_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    workflow_id: Option<i64>,
    window: PageWindow,
) -> Result<Vec<WorkflowRun>, DomainError> {
    let rows = WorkflowRunEntity::find()
        .secure()
        .scope_with(scope)
        .filter(workflow_runs_of(repo_id, workflow_id))
        .order_by(workflow_runs::Column::CreatedAt, Order::Desc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(workflow_runs::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            workflow_runs::Column::ExtractedAt,
            Some(workflow_runs::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn pull_request_file_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: PullRequestFileRecord,
) -> Result<PullRequestFile, DomainError> {
    let on_conflict = SecureOnConflict::<PullRequestFileEntity>::columns([
        pull_request_files::Column::TenantId,
        pull_request_files::Column::RepoId,
        pull_request_files::Column::PullNumber,
        pull_request_files::Column::Filename,
    ])
    .update_columns([
        pull_request_files::Column::Status,
        pull_request_files::Column::Additions,
        pull_request_files::Column::Deletions,
        pull_request_files::Column::Changes,
        pull_request_files::Column::PreviousFilename,
        pull_request_files::Column::Patch,
        pull_request_files::Column::Sha,
        pull_request_files::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = pull_request_file_active_model(tenant_id, &record);
    PullRequestFileEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(PullRequestFile {
        repo_id: record.repo_id,
        pull_number: record.pull_number,
        filename: record.filename,
        status: record.status,
        additions: record.additions,
        deletions: record.deletions,
        changes: record.changes,
        previous_filename: record.previous_filename,
        patch: record.patch,
        sha: record.sha,
    })
}

async fn pull_request_file_list_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
    window: PageWindow,
) -> Result<Vec<PullRequestFile>, DomainError> {
    let rows = PullRequestFileEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(pull_request_files::Column::RepoId.eq(repo_id))
                .add(pull_request_files::Column::PullNumber.eq(pull_number)),
        )
        .order_by(pull_request_files::Column::Filename, Order::Asc)
        .filter(window_cutoffs(
            pull_request_files::Column::ExtractedAt,
            None,
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn tag_delete_stale_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    extracted_before: DateTimeUtc,
) -> Result<u64, DomainError> {
    // RFC3339 strings order lexicographically; the pre-column default ''
    // sorts before any stamp, so unstamped legacy rows count as stale.
    let result = TagEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(tags::Column::RepoId.eq(repo_id))
                .add(
                    sea_orm::Condition::any()
                        .add(tags::Column::ExtractedAt.lt(extracted_before))
                        .add(tags::Column::ExtractedAt.is_null()),
                ),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn tag_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: TagRecord,
) -> Result<Tag, DomainError> {
    let on_conflict = SecureOnConflict::<TagEntity>::columns([
        tags::Column::TenantId,
        tags::Column::RepoId,
        tags::Column::Name,
    ])
    .update_columns([tags::Column::CommitSha, tags::Column::ExtractedAt])
    .map_err(map_scope_error)?;

    let model = tag_active_model(tenant_id, &record);
    TagEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Tag {
        repo_id: record.repo_id,
        name: record.name,
        commit_sha: record.commit_sha,
    })
}

async fn tag_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Tag>, DomainError> {
    let rows = TagEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(tags::Column::RepoId.eq(repo_id)))
        .order_by(tags::Column::Name, Order::Asc)
        .filter(window_cutoffs(tags::Column::ExtractedAt, None, window))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn commit_file_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CommitFileRecord,
) -> Result<CommitFile, DomainError> {
    let on_conflict = SecureOnConflict::<CommitFileEntity>::columns([
        commit_files::Column::TenantId,
        commit_files::Column::RepoId,
        commit_files::Column::CommitSha,
        commit_files::Column::Filename,
    ])
    .update_columns([
        commit_files::Column::Status,
        commit_files::Column::Additions,
        commit_files::Column::Deletions,
        commit_files::Column::Changes,
        commit_files::Column::PreviousFilename,
        commit_files::Column::Sha,
        commit_files::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = commit_file_active_model(tenant_id, &record);
    CommitFileEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(CommitFile {
        repo_id: record.repo_id,
        commit_sha: record.commit_sha,
        filename: record.filename,
        status: record.status,
        additions: record.additions,
        deletions: record.deletions,
        changes: record.changes,
        previous_filename: record.previous_filename,
        sha: record.sha,
    })
}

async fn commit_file_list_by_commit_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    commit_sha: &str,
    query: &ODataQuery,
) -> Result<Page<CommitFile>, DomainError> {
    paginate_odata::<CommitFileField, CommitFileODataMapper, _, _, _, _>(
        CommitFileEntity::find().secure().scope_with(scope).filter(
            sea_orm::Condition::all()
                .add(commit_files::Column::RepoId.eq(repo_id))
                .add(commit_files::Column::CommitSha.eq(commit_sha)),
        ),
        conn,
        query,
        ("filename", SortDir::Asc),
        LIST_LIMITS,
        Into::into,
    )
    .await
    .map_err(|e| map_odata_error(&e))
}

async fn review_thread_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: ReviewThreadRecord,
) -> Result<ReviewThread, DomainError> {
    let on_conflict = SecureOnConflict::<ReviewThreadEntity>::columns([
        review_threads::Column::TenantId,
        review_threads::Column::Id,
    ])
    .update_columns([
        review_threads::Column::RepoId,
        review_threads::Column::PullNumber,
        review_threads::Column::IsResolved,
        review_threads::Column::IsOutdated,
        review_threads::Column::Path,
        review_threads::Column::Line,
        review_threads::Column::ResolvedBy,
        review_threads::Column::CommentsCount,
        review_threads::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = review_thread_active_model(tenant_id, &record);
    ReviewThreadEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(ReviewThread {
        id: record.id,
        repo_id: record.repo_id,
        pull_number: record.pull_number,
        is_resolved: record.is_resolved,
        is_outdated: record.is_outdated,
        path: record.path,
        line: record.line,
        resolved_by: record.resolved_by,
        comments_count: record.comments_count,
    })
}

async fn review_thread_list_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
    query: &ODataQuery,
    since: Option<DateTimeUtc>,
) -> Result<Page<ReviewThread>, DomainError> {
    paginate_odata::<ReviewThreadField, ReviewThreadODataMapper, _, _, _, _>(
        ReviewThreadEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(review_threads::Column::RepoId.eq(repo_id))
                    .add(review_threads::Column::PullNumber.eq(pull_number)),
            )
            .filter(extracted_since(review_threads::Column::ExtractedAt, since)),
        conn,
        query,
        ("id", SortDir::Asc),
        LIST_LIMITS,
        Into::into,
    )
    .await
    .map_err(|e| map_odata_error(&e))
}

async fn commit_comment_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CommitCommentRecord,
) -> Result<CommitComment, DomainError> {
    let on_conflict = SecureOnConflict::<CommitCommentEntity>::columns([
        commit_comments::Column::TenantId,
        commit_comments::Column::Id,
    ])
    .update_columns([
        commit_comments::Column::RepoId,
        commit_comments::Column::CommitSha,
        commit_comments::Column::Path,
        commit_comments::Column::Position,
        commit_comments::Column::AuthorLogin,
        commit_comments::Column::Body,
        commit_comments::Column::CreatedAt,
        commit_comments::Column::UpdatedAt,
        commit_comments::Column::HtmlUrl,
        commit_comments::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = commit_comment_active_model(tenant_id, &record);
    CommitCommentEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(CommitComment {
        id: record.id,
        repo_id: record.repo_id,
        commit_sha: record.commit_sha,
        path: record.path,
        position: record.position,
        author_login: record.author_login,
        body: record.body,
        created_at: record.created_at,
        updated_at: record.updated_at,
        html_url: record.html_url,
    })
}

async fn commit_comment_list_by_commit_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    commit_sha: &str,
    window: PageWindow,
) -> Result<Vec<CommitComment>, DomainError> {
    let rows = CommitCommentEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(commit_comments::Column::RepoId.eq(repo_id))
                .add(commit_comments::Column::CommitSha.eq(commit_sha)),
        )
        .order_by(commit_comments::Column::CreatedAt, Order::Asc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(commit_comments::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            commit_comments::Column::ExtractedAt,
            Some(commit_comments::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn issue_event_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: IssueEventRecord,
) -> Result<IssueEvent, DomainError> {
    let on_conflict = SecureOnConflict::<IssueEventEntity>::columns([
        issue_events::Column::TenantId,
        issue_events::Column::Id,
    ])
    .update_columns([
        issue_events::Column::RepoId,
        issue_events::Column::IssueNumber,
        issue_events::Column::Event,
        issue_events::Column::ActorLogin,
        issue_events::Column::LabelName,
        issue_events::Column::AssigneeLogin,
        issue_events::Column::MilestoneTitle,
        issue_events::Column::CommitId,
        issue_events::Column::CreatedAt,
        issue_events::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = issue_event_active_model(tenant_id, &record);
    IssueEventEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(IssueEvent {
        id: record.id,
        repo_id: record.repo_id,
        issue_number: record.issue_number,
        event: record.event,
        actor_login: record.actor_login,
        label_name: record.label_name,
        assignee_login: record.assignee_login,
        milestone_title: record.milestone_title,
        commit_id: record.commit_id,
        created_at: record.created_at,
    })
}

async fn issue_event_list_by_issue_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    issue_number: i64,
    window: PageWindow,
) -> Result<Vec<IssueEvent>, DomainError> {
    let rows = IssueEventEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(issue_events::Column::RepoId.eq(repo_id))
                .add(issue_events::Column::IssueNumber.eq(issue_number)),
        )
        .order_by(issue_events::Column::CreatedAt, Order::Asc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(issue_events::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            issue_events::Column::ExtractedAt,
            Some(issue_events::Column::CreatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn deployment_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: DeploymentRecord,
) -> Result<Deployment, DomainError> {
    let on_conflict = SecureOnConflict::<DeploymentEntity>::columns([
        deployments::Column::TenantId,
        deployments::Column::Id,
    ])
    .update_columns([
        deployments::Column::RepoId,
        deployments::Column::GitRef,
        deployments::Column::Sha,
        deployments::Column::Environment,
        deployments::Column::Task,
        deployments::Column::Description,
        deployments::Column::CreatorLogin,
        deployments::Column::CreatedAt,
        deployments::Column::UpdatedAt,
        deployments::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = deployment_active_model(tenant_id, &record);
    DeploymentEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Deployment {
        id: record.id,
        repo_id: record.repo_id,
        git_ref: record.git_ref,
        sha: record.sha,
        environment: record.environment,
        task: record.task,
        description: record.description,
        creator_login: record.creator_login,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

async fn deployment_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Deployment>, DomainError> {
    let rows = DeploymentEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(deployments::Column::RepoId.eq(repo_id)))
        .order_by(deployments::Column::CreatedAt, Order::Desc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(deployments::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            deployments::Column::ExtractedAt,
            Some(deployments::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn artifact_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: ArtifactRecord,
) -> Result<Artifact, DomainError> {
    let on_conflict = SecureOnConflict::<ArtifactEntity>::columns([
        artifacts::Column::TenantId,
        artifacts::Column::Id,
    ])
    .update_columns([
        artifacts::Column::RepoId,
        artifacts::Column::Name,
        artifacts::Column::SizeInBytes,
        artifacts::Column::Expired,
        artifacts::Column::WorkflowRunId,
        artifacts::Column::HeadBranch,
        artifacts::Column::HeadSha,
        artifacts::Column::CreatedAt,
        artifacts::Column::UpdatedAt,
        artifacts::Column::ExpiresAt,
        artifacts::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = artifact_active_model(tenant_id, &record);
    ArtifactEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Artifact {
        id: record.id,
        repo_id: record.repo_id,
        name: record.name,
        size_in_bytes: record.size_in_bytes,
        expired: record.expired,
        workflow_run_id: record.workflow_run_id,
        head_branch: record.head_branch,
        head_sha: record.head_sha,
        created_at: record.created_at,
        updated_at: record.updated_at,
        expires_at: record.expires_at,
    })
}

async fn artifact_count_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
) -> Result<u64, DomainError> {
    ArtifactEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(artifacts::Column::RepoId.eq(repo_id)))
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn artifact_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Artifact>, DomainError> {
    let rows = ArtifactEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(artifacts::Column::RepoId.eq(repo_id)))
        .order_by(artifacts::Column::CreatedAt, Order::Desc)
        .order_by(artifacts::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            artifacts::Column::ExtractedAt,
            Some(artifacts::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn workflow_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: WorkflowRecord,
) -> Result<Workflow, DomainError> {
    let on_conflict = SecureOnConflict::<WorkflowEntity>::columns([
        workflows::Column::TenantId,
        workflows::Column::Id,
    ])
    .update_columns([
        workflows::Column::RepoId,
        workflows::Column::Name,
        workflows::Column::Path,
        workflows::Column::State,
        workflows::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = workflow_active_model(tenant_id, &record);
    WorkflowEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(Workflow {
        id: record.id,
        name: record.name,
        path: record.path,
        state: record.state,
    })
}

async fn workflow_count_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
) -> Result<u64, DomainError> {
    WorkflowEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(workflows::Column::RepoId.eq(repo_id)))
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn workflow_list_by_repo_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    window: PageWindow,
) -> Result<Vec<Workflow>, DomainError> {
    let rows = WorkflowEntity::find()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(workflows::Column::RepoId.eq(repo_id)))
        .order_by(workflows::Column::Id, Order::Asc)
        .filter(window_cutoffs(workflows::Column::ExtractedAt, None, window))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn workflow_find_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    key: sea_orm::Condition,
) -> Result<Option<Workflow>, DomainError> {
    let row = WorkflowEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(workflows::Column::RepoId.eq(repo_id))
                .add(key),
        )
        .one(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(row.map(Into::into))
}

async fn pull_request_commit_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: PullRequestCommitRecord,
) -> Result<PullRequestCommit, DomainError> {
    let on_conflict = SecureOnConflict::<PullRequestCommitEntity>::columns([
        pull_request_commits::Column::TenantId,
        pull_request_commits::Column::RepoId,
        pull_request_commits::Column::PullNumber,
        pull_request_commits::Column::Sha,
    ])
    .update_columns([
        pull_request_commits::Column::Message,
        pull_request_commits::Column::AuthorLogin,
        pull_request_commits::Column::CommitterLogin,
        pull_request_commits::Column::AuthoredAt,
        pull_request_commits::Column::CommittedAt,
        pull_request_commits::Column::HtmlUrl,
        pull_request_commits::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = pull_request_commit_active_model(tenant_id, &record);
    PullRequestCommitEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(PullRequestCommit {
        repo_id: record.repo_id,
        pull_number: record.pull_number,
        sha: record.sha,
        message: record.message,
        author_login: record.author_login,
        committer_login: record.committer_login,
        authored_at: record.authored_at,
        committed_at: record.committed_at,
        html_url: record.html_url,
    })
}

async fn pull_request_commit_list_by_pull_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    pull_number: i64,
    window: PageWindow,
) -> Result<Vec<PullRequestCommit>, DomainError> {
    let rows = PullRequestCommitEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(pull_request_commits::Column::RepoId.eq(repo_id))
                .add(pull_request_commits::Column::PullNumber.eq(pull_number)),
        )
        .order_by(pull_request_commits::Column::CommittedAt, Order::Asc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(pull_request_commits::Column::Sha, Order::Asc)
        .filter(window_cutoffs(
            pull_request_commits::Column::ExtractedAt,
            Some(pull_request_commits::Column::CommittedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn commit_status_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CommitStatusRecord,
) -> Result<CommitStatus, DomainError> {
    let on_conflict = SecureOnConflict::<CommitStatusEntity>::columns([
        commit_statuses::Column::TenantId,
        commit_statuses::Column::Id,
    ])
    .update_columns([
        commit_statuses::Column::RepoId,
        commit_statuses::Column::CommitSha,
        commit_statuses::Column::State,
        commit_statuses::Column::Context,
        commit_statuses::Column::Description,
        commit_statuses::Column::TargetUrl,
        commit_statuses::Column::CreatorLogin,
        commit_statuses::Column::CreatedAt,
        commit_statuses::Column::UpdatedAt,
        commit_statuses::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = commit_status_active_model(tenant_id, &record);
    CommitStatusEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(CommitStatus {
        id: record.id,
        repo_id: record.repo_id,
        commit_sha: record.commit_sha,
        state: record.state,
        context: record.context,
        description: record.description,
        target_url: record.target_url,
        creator_login: record.creator_login,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

async fn commit_status_list_by_commit_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    commit_sha: &str,
    window: PageWindow,
) -> Result<Vec<CommitStatus>, DomainError> {
    let rows = CommitStatusEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(commit_statuses::Column::RepoId.eq(repo_id))
                .add(commit_statuses::Column::CommitSha.eq(commit_sha)),
        )
        .order_by(commit_statuses::Column::CreatedAt, Order::Desc)
        // Unique tie-break: equal sort keys must not shuffle page windows.
        .order_by(commit_statuses::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            commit_statuses::Column::ExtractedAt,
            Some(commit_statuses::Column::UpdatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn workflow_job_count_by_run_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    run_id: i64,
) -> Result<u64, DomainError> {
    WorkflowJobEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(workflow_jobs::Column::RepoId.eq(repo_id))
                .add(workflow_jobs::Column::RunId.eq(run_id)),
        )
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn workflow_job_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: WorkflowJobRecord,
) -> Result<WorkflowJob, DomainError> {
    let on_conflict = SecureOnConflict::<WorkflowJobEntity>::columns([
        workflow_jobs::Column::TenantId,
        workflow_jobs::Column::Id,
    ])
    .update_columns([
        workflow_jobs::Column::RepoId,
        workflow_jobs::Column::RunId,
        workflow_jobs::Column::RunAttempt,
        workflow_jobs::Column::Name,
        workflow_jobs::Column::Status,
        workflow_jobs::Column::Conclusion,
        workflow_jobs::Column::HeadSha,
        workflow_jobs::Column::RunnerName,
        workflow_jobs::Column::StartedAt,
        workflow_jobs::Column::CompletedAt,
        workflow_jobs::Column::HtmlUrl,
        workflow_jobs::Column::StepsJson,
        workflow_jobs::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = workflow_job_active_model(tenant_id, &record);
    WorkflowJobEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(WorkflowJob {
        id: record.id,
        repo_id: record.repo_id,
        run_id: record.run_id,
        run_attempt: record.run_attempt,
        name: record.name,
        status: record.status,
        conclusion: record.conclusion,
        head_sha: record.head_sha,
        runner_name: record.runner_name,
        started_at: record.started_at,
        completed_at: record.completed_at,
        html_url: record.html_url,
        steps: decode_list::<StoredStep, _>(
            "steps_json",
            StoredRow::new(record.repo_id, record.id),
            record.steps_json.as_deref(),
        ),
    })
}

async fn workflow_job_list_by_run_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    run_id: i64,
    window: PageWindow,
) -> Result<Vec<WorkflowJob>, DomainError> {
    let rows = WorkflowJobEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(workflow_jobs::Column::RepoId.eq(repo_id))
                .add(workflow_jobs::Column::RunId.eq(run_id)),
        )
        .order_by(workflow_jobs::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            workflow_jobs::Column::ExtractedAt,
            None,
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn issue_reaction_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: IssueReactionRecord,
) -> Result<IssueReaction, DomainError> {
    let on_conflict = SecureOnConflict::<IssueReactionEntity>::columns([
        issue_reactions::Column::TenantId,
        issue_reactions::Column::Id,
    ])
    .update_columns([
        issue_reactions::Column::RepoId,
        issue_reactions::Column::IssueNumber,
        issue_reactions::Column::Content,
        issue_reactions::Column::UserLogin,
        issue_reactions::Column::CreatedAt,
        issue_reactions::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = issue_reaction_active_model(tenant_id, &record);
    IssueReactionEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(IssueReaction {
        id: record.id,
        repo_id: record.repo_id,
        issue_number: record.issue_number,
        content: record.content,
        user_login: record.user_login,
        created_at: record.created_at,
    })
}

async fn issue_reaction_list_by_issue_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    issue_number: i64,
    window: PageWindow,
) -> Result<Vec<IssueReaction>, DomainError> {
    let rows = IssueReactionEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(issue_reactions::Column::RepoId.eq(repo_id))
                .add(issue_reactions::Column::IssueNumber.eq(issue_number)),
        )
        .order_by(issue_reactions::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            issue_reactions::Column::ExtractedAt,
            Some(issue_reactions::Column::CreatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn check_run_count_by_commit_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    head_sha: &str,
) -> Result<u64, DomainError> {
    CheckRunEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(check_runs::Column::RepoId.eq(repo_id))
                .add(check_runs::Column::HeadSha.eq(head_sha)),
        )
        .count(conn)
        .await
        .map_err(map_scope_error)
}

async fn check_run_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: CheckRunRecord,
) -> Result<CheckRun, DomainError> {
    let on_conflict = SecureOnConflict::<CheckRunEntity>::columns([
        check_runs::Column::TenantId,
        check_runs::Column::Id,
    ])
    .update_columns([
        check_runs::Column::RepoId,
        check_runs::Column::HeadSha,
        check_runs::Column::Name,
        check_runs::Column::Status,
        check_runs::Column::Conclusion,
        check_runs::Column::StartedAt,
        check_runs::Column::CompletedAt,
        check_runs::Column::HtmlUrl,
        check_runs::Column::DetailsUrl,
        check_runs::Column::CheckSuiteId,
        check_runs::Column::AppSlug,
        check_runs::Column::AppName,
        check_runs::Column::OutputTitle,
        check_runs::Column::OutputSummary,
        check_runs::Column::AnnotationsCount,
        check_runs::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = check_run_active_model(tenant_id, &record);
    CheckRunEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(CheckRun {
        id: record.id,
        repo_id: record.repo_id,
        head_sha: record.head_sha,
        name: record.name,
        status: record.status,
        conclusion: record.conclusion,
        started_at: record.started_at,
        completed_at: record.completed_at,
        html_url: record.html_url,
        details_url: record.details_url,
        check_suite_id: record.check_suite_id,
        app_slug: record.app_slug,
        app_name: record.app_name,
        output_title: record.output_title,
        output_summary: record.output_summary,
        annotations_count: record.annotations_count,
    })
}

async fn check_run_list_by_commit_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    head_sha: &str,
    window: PageWindow,
) -> Result<Vec<CheckRun>, DomainError> {
    let rows = CheckRunEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(check_runs::Column::RepoId.eq(repo_id))
                .add(check_runs::Column::HeadSha.eq(head_sha)),
        )
        .order_by(check_runs::Column::Id, Order::Asc)
        .filter(window_cutoffs(
            check_runs::Column::ExtractedAt,
            None,
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

async fn issue_timeline_delete_by_issues_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    issue_numbers: &[i64],
) -> Result<u64, DomainError> {
    // `IN ()` is invalid SQL on some engines and means nothing on any.
    if issue_numbers.is_empty() {
        return Ok(0);
    }

    let result = IssueTimelineEntity::delete_many()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(issue_timeline::Column::RepoId.eq(repo_id))
                .add(issue_timeline::Column::IssueNumber.is_in(issue_numbers.iter().copied())),
        )
        .exec(conn)
        .await
        .map_err(map_scope_error)?;
    Ok(result.rows_affected)
}

async fn issue_timeline_upsert_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    record: IssueTimelineEventRecord,
) -> Result<IssueTimelineEvent, DomainError> {
    let on_conflict = SecureOnConflict::<IssueTimelineEntity>::columns([
        issue_timeline::Column::TenantId,
        issue_timeline::Column::RepoId,
        issue_timeline::Column::IssueNumber,
        issue_timeline::Column::Position,
    ])
    .update_columns([
        issue_timeline::Column::Event,
        issue_timeline::Column::CreatedAt,
        issue_timeline::Column::ActorLogin,
        issue_timeline::Column::PayloadJson,
        issue_timeline::Column::ExtractedAt,
    ])
    .map_err(map_scope_error)?;

    let model = issue_timeline_active_model(tenant_id, &record);
    IssueTimelineEntity::insert(model.clone())
        .secure()
        .scope_with_model(scope, &model)
        .map_err(map_scope_error)?
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(IssueTimelineEvent {
        repo_id: record.repo_id,
        issue_number: record.issue_number,
        position: record.position,
        payload: timeline_payload(
            record.repo_id,
            record.issue_number,
            record.position,
            &record.event,
            Some(&record.payload_json),
        ),
        event: record.event,
        created_at: record.created_at,
        actor_login: record.actor_login,
    })
}

async fn issue_timeline_list_by_issue_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    issue_number: i64,
    window: PageWindow,
) -> Result<Vec<IssueTimelineEvent>, DomainError> {
    let rows = IssueTimelineEntity::find()
        .secure()
        .scope_with(scope)
        .filter(
            sea_orm::Condition::all()
                .add(issue_timeline::Column::RepoId.eq(repo_id))
                .add(issue_timeline::Column::IssueNumber.eq(issue_number)),
        )
        .order_by(issue_timeline::Column::Position, Order::Asc)
        .filter(window_cutoffs(
            issue_timeline::Column::ExtractedAt,
            Some(issue_timeline::Column::CreatedAt),
            window,
        ))
        .limit(window.limit())
        .offset(window.offset())
        .all(conn)
        .await
        .map_err(map_scope_error)?;

    Ok(rows.into_iter().map(Into::into).collect())
}

/// How many user ids one merge asks about at a time. The read is by id, so a
/// repository of any size is merged in full; the chunk only keeps the `IN`
/// list to a size every engine accepts.
const CONTRIBUTOR_MERGE_CHUNK: usize = 500;

/// One mirrored table's upsert pass: writes every fetched record and reports
/// how many rows it wrote.
macro_rules! delete_by_repo {
    ($conn:expr, $scope:expr, $repo_id:expr, $entity:ident, $module:ident) => {
        $entity::delete_many()
            .secure()
            .scope_with($scope)
            .filter(sea_orm::Condition::all().add($module::Column::RepoId.eq($repo_id)))
            .exec($conn)
            .await
            .map_err(map_scope_error)?
            .rows_affected
    };
}

macro_rules! sync_table {
    ($conn:expr, $scope:expr, $tenant:expr, $upsert:ident, $records:expr) => {{
        let mut synced: u64 = 0;
        for record in $records {
            $upsert($conn, $scope, $tenant, record).await?;
            synced += 1;
        }
        synced
    }};
}

async fn merge_known_contributors<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    repo_id: i64,
    derived: Vec<ContributorRecord>,
) -> Result<Vec<ContributorRecord>, DomainError> {
    if derived.is_empty() {
        return Ok(derived);
    }

    let wanted: Vec<i64> = derived.iter().map(|record| record.user_id).collect();
    let mut known: std::collections::HashMap<i64, Contributor> =
        std::collections::HashMap::with_capacity(wanted.len());
    for chunk in wanted.chunks(CONTRIBUTOR_MERGE_CHUNK) {
        let rows = contributor_list_by_ids_in(conn, scope, repo_id, chunk).await?;
        known.extend(rows.into_iter().map(|row| (row.user_id, row)));
    }

    Ok(derived
        .into_iter()
        .map(|mut record| {
            if let Some(stored) = known.remove(&record.user_id) {
                record.absorb(stored_contributor_record(stored));
            }
            record
        })
        .collect())
}

fn stored_contributor_record(stored: Contributor) -> ContributorRecord {
    ContributorRecord {
        repo_id: stored.repo_id,
        user_id: stored.user_id,
        login: stored.login,
        account_type: stored.account_type,
        avatar_url: stored.avatar_url,
        html_url: stored.html_url,
        roles: stored.roles,
        first_seen_at: stored.first_seen_at,
        last_seen_at: stored.last_seen_at,
    }
}

async fn reconcile_stale<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    complete: &ListingCompleteness,
    repo_id: i64,
    watermark: DateTimeUtc,
) -> Result<u64, DomainError> {
    let mut deleted = 0;
    for listing in Listing::iter() {
        if !complete.is_complete(listing) {
            continue;
        }
        deleted += match listing {
            Listing::Issues => issue_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::PullRequests => {
                pull_request_delete_stale_in(conn, scope, repo_id, watermark).await
            }
            Listing::Commits => commit_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::Comments => comment_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::ReviewComments => {
                review_comment_delete_stale_in(conn, scope, repo_id, watermark).await
            }
            Listing::Labels => label_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::Milestones => milestone_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::Releases => release_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::Branches => branch_delete_stale_in(conn, scope, repo_id, watermark).await,
            Listing::Tags => tag_delete_stale_in(conn, scope, repo_id, watermark).await,
        }?;
    }
    Ok(deleted)
}

/// Writes one sync task's result - a listing, one entity's detail, or the
/// deletion pass - as a single transaction, so a task lands whole or not at
/// all.
pub struct SeaOrmSyncWriter {
    db: Arc<DbProvider>,
}

impl SeaOrmSyncWriter {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

async fn write_contributors_in<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    tenant_id: Uuid,
    repo_id: i64,
    derived: Vec<ContributorRecord>,
) -> Result<(), DomainError> {
    let merged = merge_known_contributors(conn, scope, repo_id, derived).await?;
    sync_table!(conn, scope, tenant_id, contributor_upsert_in, merged);
    Ok(())
}

#[async_trait]
impl SyncWriter for SeaOrmSyncWriter {
    async fn write_repository(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repository: RepoRecord,
    ) -> Result<Repo, DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move { repo_upsert_in(tx, &scope, tenant_id, repository).await })
            })
            .await
    }

    async fn write_contributors(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repo_id: i64,
        contributors: Vec<ContributorRecord>,
    ) -> Result<u64, DomainError> {
        let written = u64::try_from(contributors.len()).unwrap_or(u64::MAX);
        // The merge read runs on its own connection, before the transaction:
        // a transaction that reads first and writes later has to upgrade its
        // lock, and on `SQLite` that upgrade fails at once if another writer
        // (the session heartbeat) committed in between.
        let conn = self.db.conn()?;
        let merged = merge_known_contributors(&conn, scope, repo_id, contributors).await?;
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(tx, &scope, tenant_id, contributor_upsert_in, merged);
                    Ok::<(), DomainError>(())
                })
            })
            .await?;
        Ok(written)
    }

    async fn write_issue_listing(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repo_id: i64,
        listing: IssueListing,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(tx, &scope, tenant_id, issue_upsert_in, listing.issues);
                    sync_table!(tx, &scope, tenant_id, comment_upsert_in, listing.comments);
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        issue_event_upsert_in,
                        listing.issue_events
                    );
                    write_contributors_in(tx, &scope, tenant_id, repo_id, listing.contributors)
                        .await
                })
            })
            .await
    }

    async fn write_issue_detail(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repo_id: i64,
        detail: IssueDetail,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        issue_reaction_upsert_in,
                        detail.reactions
                    );
                    if let Some(timeline) = detail.timeline {
                        // Rows are keyed by position, so a shorter timeline would
                        // leave the old tail behind: clear the issue before
                        // rewriting it.
                        issue_timeline_delete_by_issues_in(
                            tx,
                            &scope,
                            repo_id,
                            &[detail.issue_number],
                        )
                        .await?;
                        sync_table!(tx, &scope, tenant_id, issue_timeline_upsert_in, timeline);
                    }
                    Ok(())
                })
            })
            .await
    }

    async fn write_pull_listing(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repo_id: i64,
        listing: PullListing,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        pull_request_listing_upsert_in,
                        listing.pull_requests
                    );
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        review_comment_upsert_in,
                        listing.review_comments
                    );
                    write_contributors_in(tx, &scope, tenant_id, repo_id, listing.contributors)
                        .await
                })
            })
            .await
    }

    async fn write_pull_detail(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repo_id: i64,
        detail: PullDetail,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let pull_number = detail.pull_request.number;
                    // A later refinement of the same pull is the whole truth
                    // about its children: a file, commit, review or thread
                    // GitHub no longer reports is gone, not merely unchanged.
                    review_delete_by_pull_in(tx, &scope, repo_id, pull_number).await?;
                    if detail.review_threads_complete {
                        review_thread_delete_by_pull_in(tx, &scope, repo_id, pull_number).await?;
                    }
                    pull_request_file_delete_by_pull_in(tx, &scope, repo_id, pull_number).await?;
                    pull_request_commit_delete_by_pull_in(tx, &scope, repo_id, pull_number).await?;

                    pull_request_upsert_in(tx, &scope, tenant_id, detail.pull_request).await?;
                    sync_table!(tx, &scope, tenant_id, review_upsert_in, detail.reviews);
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        pull_request_file_upsert_in,
                        detail.files
                    );
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        pull_request_commit_upsert_in,
                        detail.commits
                    );
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        review_thread_upsert_in,
                        detail.review_threads
                    );
                    write_contributors_in(tx, &scope, tenant_id, repo_id, detail.contributors).await
                })
            })
            .await
    }

    async fn write_commit_listing(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        repo_id: i64,
        listing: CommitListing,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        commit_listing_upsert_in,
                        listing.commits
                    );
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        commit_comment_upsert_in,
                        listing.commit_comments
                    );
                    write_contributors_in(tx, &scope, tenant_id, repo_id, listing.contributors)
                        .await
                })
            })
            .await
    }

    async fn write_commit_detail(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        detail: CommitDetail,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    commit_upsert_in(tx, &scope, tenant_id, detail.commit).await?;
                    sync_table!(tx, &scope, tenant_id, commit_file_upsert_in, detail.files);
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        commit_status_upsert_in,
                        detail.statuses
                    );
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        check_run_upsert_in,
                        detail.check_runs
                    );
                    Ok(())
                })
            })
            .await
    }

    async fn write_metadata_listing(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        listing: MetadataListing,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(tx, &scope, tenant_id, label_upsert_in, listing.labels);
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        milestone_upsert_in,
                        listing.milestones
                    );
                    sync_table!(tx, &scope, tenant_id, release_upsert_in, listing.releases);
                    sync_table!(tx, &scope, tenant_id, branch_upsert_in, listing.branches);
                    sync_table!(tx, &scope, tenant_id, tag_upsert_in, listing.tags);
                    Ok(())
                })
            })
            .await
    }

    async fn write_actions_listing(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        listing: ActionsListing,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        workflow_run_upsert_in,
                        listing.workflow_runs
                    );
                    sync_table!(
                        tx,
                        &scope,
                        tenant_id,
                        deployment_upsert_in,
                        listing.deployments
                    );
                    sync_table!(tx, &scope, tenant_id, artifact_upsert_in, listing.artifacts);
                    sync_table!(tx, &scope, tenant_id, workflow_upsert_in, listing.workflows);
                    Ok(())
                })
            })
            .await
    }

    async fn write_workflow_jobs(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        jobs: Vec<WorkflowJobRecord>,
    ) -> Result<(), DomainError> {
        let scope = scope.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    sync_table!(tx, &scope, tenant_id, workflow_job_upsert_in, jobs);
                    Ok(())
                })
            })
            .await
    }

    async fn delete_repository(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        repo_full_name: &str,
    ) -> Result<u64, DomainError> {
        let scope = scope.clone();
        let repo_full_name = repo_full_name.to_owned();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let mut removed = 0;
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, IssueReactionEntity, issue_reactions);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, IssueTimelineEntity, issue_timeline);
                    removed += delete_by_repo!(tx, &scope, repo_id, IssueEventEntity, issue_events);
                    removed += delete_by_repo!(tx, &scope, repo_id, CommentEntity, comments);
                    removed += delete_by_repo!(
                        tx,
                        &scope,
                        repo_id,
                        LogicalConversationEntity,
                        logical_conversations
                    );
                    removed += delete_by_repo!(tx, &scope, repo_id, IssueEntity, issues);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, ReviewCommentEntity, review_comments);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, ReviewThreadEntity, review_threads);
                    removed += delete_by_repo!(tx, &scope, repo_id, ReviewEntity, reviews);
                    removed += delete_by_repo!(
                        tx,
                        &scope,
                        repo_id,
                        PullRequestFileEntity,
                        pull_request_files
                    );
                    removed += delete_by_repo!(
                        tx,
                        &scope,
                        repo_id,
                        PullRequestCommitEntity,
                        pull_request_commits
                    );
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, PullRequestEntity, pull_requests);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, CommitCommentEntity, commit_comments);
                    removed += delete_by_repo!(tx, &scope, repo_id, CommitFileEntity, commit_files);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, CommitStatusEntity, commit_statuses);
                    removed += delete_by_repo!(tx, &scope, repo_id, CheckRunEntity, check_runs);
                    removed += delete_by_repo!(tx, &scope, repo_id, CommitEntity, commits);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, WorkflowJobEntity, workflow_jobs);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, WorkflowRunEntity, workflow_runs);
                    removed += delete_by_repo!(tx, &scope, repo_id, DeploymentEntity, deployments);
                    removed += delete_by_repo!(tx, &scope, repo_id, ArtifactEntity, artifacts);
                    removed += delete_by_repo!(tx, &scope, repo_id, WorkflowEntity, workflows);
                    removed += delete_by_repo!(tx, &scope, repo_id, LabelEntity, labels);
                    removed += delete_by_repo!(tx, &scope, repo_id, MilestoneEntity, milestones);
                    removed += delete_by_repo!(tx, &scope, repo_id, ReleaseEntity, releases);
                    removed += delete_by_repo!(tx, &scope, repo_id, BranchEntity, branches);
                    removed += delete_by_repo!(tx, &scope, repo_id, TagEntity, tags);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, ContributorEntity, contributors);
                    removed +=
                        delete_by_repo!(tx, &scope, repo_id, SyncWatermarkEntity, sync_watermarks);
                    removed += delete_by_repo!(
                        tx,
                        &scope,
                        repo_id,
                        EntityFingerprintEntity,
                        entity_fingerprints
                    );
                    removed +=
                        SyncSessionEntity::delete_many()
                            .secure()
                            .scope_with(&scope)
                            .filter(sea_orm::Condition::all().add(
                                sync_sessions::Column::RepoFullName.eq(repo_full_name.as_str()),
                            ))
                            .exec(tx)
                            .await
                            .map_err(map_scope_error)?
                            .rows_affected;
                    removed += RepoEntity::delete_many()
                        .secure()
                        .scope_with(&scope)
                        .filter(sea_orm::Condition::all().add(repositories::Column::Id.eq(repo_id)))
                        .exec(tx)
                        .await
                        .map_err(map_scope_error)?
                        .rows_affected;
                    Ok(removed)
                })
            })
            .await
    }

    async fn reconcile_stale(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        complete: &ListingCompleteness,
        watermark: DateTimeUtc,
    ) -> Result<u64, DomainError> {
        let scope = scope.clone();
        let complete = complete.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(
                    async move { reconcile_stale(tx, &scope, &complete, repo_id, watermark).await },
                )
            })
            .await
    }
}

/// `SeaORM`-backed conditional-request cache.
///
/// Rows are tenant-partitioned and reached with a scope built from the tenant
/// id the client was called for. The cache is transport state rather than a
/// domain aggregate: nothing outside the GitHub client reads it, and it can be
/// dropped wholesale without losing mirrored data.
pub struct SeaOrmHttpCache {
    db: Arc<DBProvider<DbError>>,
    compression: Compression,
}

impl SeaOrmHttpCache {
    #[must_use]
    pub fn new(db: Arc<DBProvider<DbError>>, compression: Compression) -> Self {
        Self { db, compression }
    }

    /// Decode one stored row, rejecting anything that does not decompress or
    /// whose body no longer matches its recorded hash.
    ///
    /// A rejected row is reported as an error so the caller can log it and
    /// treat the entry as absent; the request then fetches fresh, which is the
    /// safe outcome.
    fn decode(model: http_cache::Model) -> Result<CachedResponse, DomainError> {
        let mode = Compression::parse(&model.compression)?;
        let body = mode.decompress(&model.body)?;
        if content_hash(&body) != model.content_hash {
            return Err(DomainError::internal(format!(
                "cached body for {} failed its integrity check",
                model.url
            )));
        }

        Ok(CachedResponse {
            body: String::from_utf8(body)
                .map_err(|e| DomainError::internal(format!("cached body is not UTF-8: {e}")))?,
            etag: model.etag,
            last_modified: model.last_modified,
            next_page: model.next_page,
        })
    }
}

#[async_trait]
impl HttpCache for SeaOrmHttpCache {
    async fn get(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        key: &CacheKey,
    ) -> Result<Option<CachedResponse>, DomainError> {
        let conn = self.db.conn()?;

        let row = HttpCacheEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(http_cache::Column::TenantId.eq(tenant_id))
                    .add(http_cache::Column::CacheKey.eq(key.as_str())),
            )
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        let Some(model) = row else {
            return Ok(None);
        };
        match Self::decode(model) {
            Ok(entry) => Ok(Some(entry)),
            Err(e) => {
                // A corrupt entry must not fail the sync; drop it on the floor
                // and let the caller fetch fresh.
                tracing::warn!(error = %e, "discarding an unusable cache entry");
                Ok(None)
            }
        }
    }

    async fn put(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        key: &CacheKey,
        url: &str,
        entry: CachedResponse,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;

        let plain = entry.body.as_bytes();
        let hash = content_hash(plain);
        let stored = self.compression.compress(plain)?;

        let model = || http_cache::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            cache_key: ActiveValue::Set(key.as_str().to_owned()),
            url: ActiveValue::Set(url.to_owned()),
            status: ActiveValue::Set(200),
            etag: ActiveValue::Set(entry.etag.clone()),
            last_modified: ActiveValue::Set(entry.last_modified.clone()),
            next_page: ActiveValue::Set(entry.next_page.clone()),
            body: ActiveValue::Set(stored.clone()),
            compression: ActiveValue::Set(self.compression.as_str().to_owned()),
            content_hash: ActiveValue::Set(hash.clone()),
            fetched_at: ActiveValue::Set(now_rfc3339()),
        };

        let on_conflict = SecureOnConflict::<HttpCacheEntity>::columns([
            http_cache::Column::TenantId,
            http_cache::Column::CacheKey,
        ])
        .update_columns([
            http_cache::Column::Url,
            http_cache::Column::Status,
            http_cache::Column::Etag,
            http_cache::Column::LastModified,
            http_cache::Column::NextPage,
            http_cache::Column::Body,
            http_cache::Column::Compression,
            http_cache::Column::ContentHash,
            http_cache::Column::FetchedAt,
        ])
        .map_err(map_scope_error)?;

        HttpCacheEntity::insert(model())
            .secure()
            .scope_with_model(scope, &model())
            .map_err(map_scope_error)?
            .on_conflict(on_conflict)
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(())
    }

    async fn clear(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        url_prefixes: &[&str],
    ) -> Result<u64, DomainError> {
        // Guarded because an empty `Condition::any()` matches every row, and
        // a clear with nothing to clear must delete nothing.
        if url_prefixes.is_empty() {
            return Ok(0);
        }

        let conn = self.db.conn()?;
        let result = HttpCacheEntity::delete_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(http_cache::Column::TenantId.eq(tenant_id))
                    .add(url_below_any(url_prefixes)),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(result.rows_affected)
    }

    async fn expire(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        fetched_before: chrono::DateTime<Utc>,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        let cutoff = fetched_before.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let result = HttpCacheEntity::delete_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(http_cache::Column::TenantId.eq(tenant_id))
                    .add(http_cache::Column::FetchedAt.lt(cutoff)),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(result.rows_affected)
    }

    async fn size(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        url_prefixes: &[&str],
    ) -> Result<u64, DomainError> {
        #[derive(sea_orm::FromQueryResult)]
        struct Total {
            bytes: Option<i64>,
        }

        if url_prefixes.is_empty() {
            return Ok(0);
        }

        let conn = self.db.conn()?;
        let stored = Func::sum(
            Func::cust(Alias::new("LENGTH"))
                .arg(Expr::col((HttpCacheEntity, http_cache::Column::Body))),
        );
        let total = match self.db.db().backend() {
            sea_orm::DbBackend::MySql => Expr::cust_with_expr("CAST(? AS SIGNED)", stored),
            _ => Expr::from(stored),
        };
        let rows: Vec<Total> = HttpCacheEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(http_cache::Column::TenantId.eq(tenant_id))
                    .add(url_below_any(url_prefixes)),
            )
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column_as(total, "bytes")
                    .into_model::<Total>()
            })
            .await
            .map_err(map_scope_error)?;

        Ok(rows
            .into_iter()
            .filter_map(|row| row.bytes)
            .map(|bytes| u64::try_from(bytes).unwrap_or(0))
            .sum())
    }
}

fn url_below_any(url_prefixes: &[&str]) -> sea_orm::Condition {
    let mut matching = sea_orm::Condition::any();
    for url_prefix in url_prefixes {
        let escaped = url_prefix
            .replace('!', "!!")
            .replace('%', "!%")
            .replace('_', "!_");
        let below = |boundary: char| {
            http_cache::Column::Url.like(LikeExpr::new(format!("{escaped}{boundary}%")).escape('!'))
        };
        matching = matching
            .add(http_cache::Column::Url.eq(*url_prefix))
            .add(below('/'))
            .add(below('?'));
    }
    matching
}

fn parse_stored<T: std::str::FromStr>(kind: &str, raw: &str) -> Result<T, DomainError> {
    raw.parse().map_err(|_| {
        DomainError::internal(format!("stored {kind} {raw:?} is not one this build knows"))
    })
}

fn readable_sync_scope(repo_full_name: &str, raw: Option<&str>) -> Option<ScopeConfig> {
    serde_json::from_str(raw?)
        .inspect_err(|e| {
            tracing::warn!(
                repository = %repo_full_name,
                error = %e,
                "the stored sync scope is unreadable; using the configured scope"
            );
        })
        .ok()
}

fn readable_sync_since(repo_full_name: &str, raw: Option<&str>) -> Option<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw?)
        .inspect_err(|e| {
            tracing::warn!(
                repository = %repo_full_name,
                error = %e,
                "the stored sync bound is unreadable; resuming without it"
            );
        })
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

pub struct SeaOrmSyncSessionRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmSyncSessionRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn sync_session_active_model(
    tenant_id: Uuid,
    r: &SyncSessionRecord,
) -> Result<sync_sessions::ActiveModel, DomainError> {
    let scope_json = r
        .scope
        .map(|s| serde_json::to_string(&s))
        .transpose()
        .map_err(|e| DomainError::internal(format!("the sync scope could not be stored: {e}")))?;
    Ok(sync_sessions::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        id: ActiveValue::Set(r.id),
        repo_full_name: ActiveValue::Set(r.repo_full_name.clone()),
        repo_id: ActiveValue::Set(r.repo_id),
        status: ActiveValue::Set(r.status.as_str().to_owned()),
        progress_percent: ActiveValue::Set(r.progress_percent),
        error: ActiveValue::Set(r.error.clone()),
        summary_json: ActiveValue::Set(r.summary_json.clone()),
        telemetry_json: ActiveValue::Set(r.telemetry_json.clone()),
        created_at: ActiveValue::Set(r.created_at.clone()),
        started_at: ActiveValue::Set(r.started_at.clone()),
        ended_at: ActiveValue::Set(r.ended_at.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        scope_json: ActiveValue::Set(scope_json),
        since: ActiveValue::Set(r.since.map(|at| at.to_rfc3339())),
        credential_key: ActiveValue::Set(r.credential_key.clone()),
        credential_key_is_candidate: ActiveValue::Set(r.credential_key_is_candidate),
    })
}

impl TryFrom<sync_sessions::Model> for SyncSessionRecord {
    type Error = DomainError;

    fn try_from(m: sync_sessions::Model) -> Result<Self, DomainError> {
        let scope = readable_sync_scope(&m.repo_full_name, m.scope_json.as_deref());
        let since = readable_sync_since(&m.repo_full_name, m.since.as_deref());
        Ok(Self {
            id: m.id,
            repo_full_name: m.repo_full_name,
            repo_id: m.repo_id,
            status: parse_stored("sync session status", &m.status)?,
            progress_percent: m.progress_percent,
            error: m.error,
            summary_json: m.summary_json,
            telemetry_json: m.telemetry_json,
            created_at: m.created_at,
            started_at: m.started_at,
            ended_at: m.ended_at,
            updated_at: m.updated_at,
            scope,
            since,
            credential_key: m.credential_key,
            credential_key_is_candidate: m.credential_key_is_candidate,
        })
    }
}

#[async_trait]
impl SyncSessionRepository for SeaOrmSyncSessionRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: SyncSessionRecord,
    ) -> Result<SyncSessionRecord, DomainError> {
        let conn = self.db.conn()?;
        let on_conflict = SecureOnConflict::<SyncSessionEntity>::columns([
            sync_sessions::Column::TenantId,
            sync_sessions::Column::Id,
        ])
        .update_columns([
            sync_sessions::Column::RepoFullName,
            sync_sessions::Column::RepoId,
            sync_sessions::Column::Status,
            sync_sessions::Column::ProgressPercent,
            sync_sessions::Column::Error,
            sync_sessions::Column::SummaryJson,
            sync_sessions::Column::TelemetryJson,
            sync_sessions::Column::CreatedAt,
            sync_sessions::Column::StartedAt,
            sync_sessions::Column::EndedAt,
            sync_sessions::Column::UpdatedAt,
        ])
        .map_err(map_scope_error)?;

        let model = sync_session_active_model(tenant_id, &record)?;
        SyncSessionEntity::insert(model.clone())
            .secure()
            .scope_with_model(scope, &model)
            .map_err(map_scope_error)?
            .on_conflict(on_conflict)
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(record)
    }

    async fn find_by_id(
        &self,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<SyncSessionRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = SyncSessionEntity::find()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(sync_sessions::Column::Id.eq(id)))
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        row.map(TryInto::try_into).transpose()
    }

    async fn find_latest_accepted(
        &self,
        scope: &AccessScope,
        repo_full_name: &str,
    ) -> Result<Option<SyncSessionRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = SyncSessionEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(sync_sessions::Column::RepoFullName.eq(repo_full_name))
                    .add(accepted_session()),
            )
            .order_by(sync_sessions::Column::CreatedAt, Order::Desc)
            .order_by(sync_sessions::Column::Id, Order::Desc)
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        row.map(TryInto::try_into).transpose()
    }

    async fn list_latest_accepted(
        &self,
        scope: &AccessScope,
        start_after_repo: Option<&str>,
        completed: Option<bool>,
        limit: u64,
    ) -> Result<Vec<SyncSessionRecord>, DomainError> {
        let mut ranked = sea_orm::Condition::all().add(accepted_session());
        if let Some(start_after_repo) = start_after_repo {
            ranked = ranked.add(sync_sessions::Column::RepoFullName.gt(start_after_repo));
        }
        let mut outer = sea_orm::Condition::all();
        if let Some(completed) = completed {
            let complete = SessionStatus::Complete.as_str();
            outer = outer.add(if completed {
                sync_sessions::Column::Status.eq(complete)
            } else {
                sync_sessions::Column::Status.ne(complete)
            });
        }
        let conn = self.db.conn()?;
        newest_session_per_repo(&conn, scope, ranked, outer, Some(limit)).await
    }

    async fn find_latest_complete_of(
        &self,
        scope: &AccessScope,
        repo_full_names: &[String],
    ) -> Result<Vec<SyncSessionRecord>, DomainError> {
        if repo_full_names.is_empty() {
            return Ok(Vec::new());
        }
        let ranked = sea_orm::Condition::all()
            .add(
                sync_sessions::Column::RepoFullName
                    .is_in(repo_full_names.iter().map(String::as_str)),
            )
            .add(sync_sessions::Column::Status.eq(SessionStatus::Complete.as_str()));
        let conn = self.db.conn()?;
        newest_session_per_repo(&conn, scope, ranked, sea_orm::Condition::all(), None).await
    }

    async fn find_latest_bound(
        &self,
        scope: &AccessScope,
        repo_full_name: &str,
    ) -> Result<Option<SyncSessionRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = SyncSessionEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(sync_sessions::Column::RepoFullName.eq(repo_full_name))
                    .add(sync_sessions::Column::CredentialKeyIsCandidate.eq(false)),
            )
            .order_by(sync_sessions::Column::CreatedAt, Order::Desc)
            .order_by(sync_sessions::Column::Id, Order::Desc)
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        row.map(TryInto::try_into).transpose()
    }

    async fn find_latest_bound_of(
        &self,
        scope: &AccessScope,
        repo_full_names: &[String],
    ) -> Result<Vec<SyncSessionRecord>, DomainError> {
        if repo_full_names.is_empty() {
            return Ok(Vec::new());
        }
        let ranked = sea_orm::Condition::all()
            .add(
                sync_sessions::Column::RepoFullName
                    .is_in(repo_full_names.iter().map(String::as_str)),
            )
            .add(sync_sessions::Column::CredentialKeyIsCandidate.eq(false));
        let conn = self.db.conn()?;
        newest_session_per_repo(&conn, scope, ranked, sea_orm::Condition::all(), None).await
    }

    async fn bind_credential_key(
        &self,
        scope: &AccessScope,
        session_id: Uuid,
    ) -> Result<bool, DomainError> {
        let conn = self.db.conn()?;
        let result = SyncSessionEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(sync_sessions::Column::Id.eq(session_id)))
            .col_expr(
                sync_sessions::Column::CredentialKeyIsCandidate,
                Expr::value(false),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(result.rows_affected > 0)
    }

    async fn record_repo_id(
        &self,
        scope: &AccessScope,
        session_id: Uuid,
        repo_id: i64,
    ) -> Result<bool, DomainError> {
        let conn = self.db.conn()?;
        let result = SyncSessionEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(sync_sessions::Column::Id.eq(session_id)))
            .col_expr(sync_sessions::Column::RepoId, Expr::value(repo_id))
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(result.rows_affected > 0)
    }

    async fn record_heartbeat(
        &self,
        scope: &AccessScope,
        id: Uuid,
        progress_percent: i32,
        telemetry_json: &str,
        updated_at: &str,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        let result = SyncSessionEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(sync_sessions::Column::Id.eq(id))
                    .add(sync_sessions::Column::Status.is_in([
                        SessionStatus::Queued.as_str(),
                        SessionStatus::InProgress.as_str(),
                    ])),
            )
            .col_expr(
                sync_sessions::Column::ProgressPercent,
                Expr::value(progress_percent),
            )
            .col_expr(
                sync_sessions::Column::TelemetryJson,
                Expr::value(telemetry_json),
            )
            .col_expr(sync_sessions::Column::UpdatedAt, Expr::value(updated_at))
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        // A heartbeat that writes no row is what the liveness check reads as a
        // dead process, so it has to be said out loud rather than passed off as
        // a write: the row is gone, this scope cannot see it, or the session
        // has already ended.
        if result.rows_affected == 0 {
            return Err(DomainError::internal(format!(
                "the heartbeat for sync session {id} matched no running session"
            )));
        }
        Ok(())
    }

    async fn finish_if_running(
        &self,
        scope: &AccessScope,
        record: &SyncSessionRecord,
    ) -> Result<bool, DomainError> {
        let conn = self.db.conn()?;
        let result = SyncSessionEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(sync_sessions::Column::Id.eq(record.id))
                    .add(sync_sessions::Column::Status.is_in([
                        SessionStatus::Queued.as_str(),
                        SessionStatus::InProgress.as_str(),
                    ])),
            )
            .col_expr(
                sync_sessions::Column::Status,
                Expr::value(record.status.as_str()),
            )
            .col_expr(
                sync_sessions::Column::ProgressPercent,
                Expr::value(record.progress_percent),
            )
            .col_expr(
                sync_sessions::Column::Error,
                Expr::value(record.error.clone()),
            )
            .col_expr(
                sync_sessions::Column::SummaryJson,
                Expr::value(record.summary_json.clone()),
            )
            .col_expr(
                sync_sessions::Column::TelemetryJson,
                Expr::value(record.telemetry_json.clone()),
            )
            .col_expr(
                sync_sessions::Column::EndedAt,
                Expr::value(record.ended_at.clone()),
            )
            .col_expr(
                sync_sessions::Column::UpdatedAt,
                Expr::value(record.updated_at.clone()),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(result.rows_affected > 0)
    }

    async fn list_recent(
        &self,
        scope: &AccessScope,
        after: Option<(&str, Uuid)>,
        limit: u64,
    ) -> Result<Vec<SyncSessionRecord>, DomainError> {
        let conn = self.db.conn()?;
        let mut condition = sea_orm::Condition::all();
        if let Some((created_at, id)) = after {
            condition = condition.add(
                sea_orm::Condition::any()
                    .add(sync_sessions::Column::CreatedAt.lt(created_at))
                    .add(
                        sea_orm::Condition::all()
                            .add(sync_sessions::Column::CreatedAt.eq(created_at))
                            .add(sync_sessions::Column::Id.lt(id)),
                    ),
            );
        }
        let rows = SyncSessionEntity::find()
            .secure()
            .scope_with(scope)
            .filter(condition)
            .order_by(sync_sessions::Column::CreatedAt, Order::Desc)
            .order_by(sync_sessions::Column::Id, Order::Desc)
            .limit(limit)
            .all(&conn)
            .await
            .map_err(map_scope_error)?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    async fn list_by_statuses(
        &self,
        scope: &AccessScope,
        statuses: &[SessionStatus],
    ) -> Result<Vec<(Uuid, SyncSessionRecord)>, DomainError> {
        let conn = self.db.conn()?;
        let wanted: Vec<String> = statuses.iter().map(|s| s.as_str().to_owned()).collect();
        let rows = SyncSessionEntity::find()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(sync_sessions::Column::Status.is_in(wanted)))
            .all(&conn)
            .await
            .map_err(map_scope_error)?;

        rows.into_iter()
            .map(|m| Ok((m.tenant_id, m.try_into()?)))
            .collect()
    }
}

pub struct SeaOrmActiveSyncRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmActiveSyncRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn stored_scope_json(r: &ActiveSyncRecord) -> Result<String, DomainError> {
    serde_json::to_string(&r.scope)
        .map_err(|e| DomainError::internal(format!("the sync scope could not be stored: {e}")))
}

fn active_sync_model(
    tenant_id: Uuid,
    r: &ActiveSyncRecord,
) -> Result<active_syncs::ActiveModel, DomainError> {
    Ok(active_syncs::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_full_name: ActiveValue::Set(r.repo_full_name.clone()),
        session_id: ActiveValue::Set(r.session_id),
        owner_id: ActiveValue::Set(r.owner_id),
        scope_json: ActiveValue::Set(stored_scope_json(r)?),
        since: ActiveValue::Set(r.since.map(|at| at.to_rfc3339())),
        credential_key: ActiveValue::Set(r.credential_key.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
    })
}

impl TryFrom<active_syncs::Model> for ActiveSyncRecord {
    type Error = DomainError;

    fn try_from(m: active_syncs::Model) -> Result<Self, DomainError> {
        let scope = serde_json::from_str(&m.scope_json).map_err(|e| {
            DomainError::internal(format!("a stored sync scope does not parse: {e}"))
        })?;
        let since = m
            .since
            .as_deref()
            .map(|raw| {
                chrono::DateTime::parse_from_rfc3339(raw)
                    .map(|at| at.with_timezone(&Utc))
                    .map_err(|e| {
                        DomainError::internal(format!("a stored sync bound does not parse: {e}"))
                    })
            })
            .transpose()?;
        Ok(Self {
            repo_full_name: m.repo_full_name,
            session_id: m.session_id,
            owner_id: m.owner_id,
            scope,
            since,
            credential_key: m.credential_key,
            updated_at: m.updated_at,
        })
    }
}

#[async_trait]
impl ActiveSyncRepository for SeaOrmActiveSyncRepository {
    async fn find(
        &self,
        scope: &AccessScope,
        repo_full_name: &str,
    ) -> Result<Option<ActiveSyncRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = ActiveSyncEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(active_syncs::Column::RepoFullName.eq(repo_full_name)),
            )
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        row.map(TryInto::try_into).transpose()
    }

    async fn insert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: &ActiveSyncRecord,
    ) -> Result<bool, DomainError> {
        let model = active_sync_model(tenant_id, record)?;
        {
            let conn = self.db.conn()?;
            let mut on_conflict = SecureOnConflict::<ActiveSyncEntity>::columns([
                active_syncs::Column::TenantId,
                active_syncs::Column::RepoFullName,
            ]);
            on_conflict
                .inner_mut()
                .do_nothing_on([active_syncs::Column::TenantId]);
            match ActiveSyncEntity::insert(model.clone())
                .secure()
                .scope_with_model(scope, &model)
                .map_err(map_scope_error)?
                .on_conflict(on_conflict)
                .exec(&conn)
                .await
            {
                Ok(_) | Err(ScopeError::Db(sea_orm::DbErr::RecordNotInserted)) => {}
                Err(e) => return Err(map_scope_error(e)),
            }
        }
        let stored = self.find(scope, &record.repo_full_name).await?;
        Ok(stored.is_some_and(|stored| stored.session_id == record.session_id))
    }

    async fn replace(
        &self,
        scope: &AccessScope,
        record: &ActiveSyncRecord,
        previous_session_id: Uuid,
    ) -> Result<bool, DomainError> {
        let conn = self.db.conn()?;
        let result = ActiveSyncEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(active_syncs::Column::RepoFullName.eq(record.repo_full_name.as_str()))
                    .add(active_syncs::Column::SessionId.eq(previous_session_id)),
            )
            .col_expr(
                active_syncs::Column::SessionId,
                Expr::value(record.session_id),
            )
            .col_expr(active_syncs::Column::OwnerId, Expr::value(record.owner_id))
            .col_expr(
                active_syncs::Column::ScopeJson,
                Expr::value(stored_scope_json(record)?),
            )
            .col_expr(
                active_syncs::Column::Since,
                Expr::value(record.since.map(|at| at.to_rfc3339())),
            )
            .col_expr(
                active_syncs::Column::CredentialKey,
                Expr::value(record.credential_key.clone()),
            )
            .col_expr(
                active_syncs::Column::UpdatedAt,
                Expr::value(record.updated_at.clone()),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(result.rows_affected == 1)
    }

    async fn delete(
        &self,
        scope: &AccessScope,
        repo_full_name: &str,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        ActiveSyncEntity::delete_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(active_syncs::Column::RepoFullName.eq(repo_full_name))
                    .add(active_syncs::Column::SessionId.eq(session_id)),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(())
    }

    async fn touch(
        &self,
        scope: &AccessScope,
        owner_id: Uuid,
        updated_at: &str,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        ActiveSyncEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(active_syncs::Column::OwnerId.eq(owner_id)))
            .col_expr(active_syncs::Column::UpdatedAt, Expr::value(updated_at))
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(())
    }

    async fn list(&self, scope: &AccessScope) -> Result<Vec<ActiveSyncRecord>, DomainError> {
        let conn = self.db.conn()?;
        let rows = ActiveSyncEntity::find()
            .secure()
            .scope_with(scope)
            .all(&conn)
            .await
            .map_err(map_scope_error)?;

        rows.into_iter().map(TryInto::try_into).collect()
    }
}

pub struct SeaOrmSyncWatermarkRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmSyncWatermarkRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn sync_watermark_active_model(
    tenant_id: Uuid,
    r: &SyncWatermarkRecord,
) -> sync_watermarks::ActiveModel {
    sync_watermarks::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        family: ActiveValue::Set(r.family.clone()),
        last_seen_updated_at: ActiveValue::Set(r.last_seen_updated_at.clone()),
        stage_etags: ActiveValue::Set(
            serde_json::to_string(&r.stage_etags)
                .ok()
                .filter(|_| !r.stage_etags.is_empty()),
        ),
        last_head_sha: ActiveValue::Set(r.last_head_sha.clone()),
        sweep_in_progress: ActiveValue::Set(r.sweep_in_progress),
        candidate_high_water: ActiveValue::Set(r.candidate_high_water.clone()),
    }
}

impl From<sync_watermarks::Model> for SyncWatermarkRecord {
    fn from(m: sync_watermarks::Model) -> Self {
        Self {
            repo_id: m.repo_id,
            family: m.family,
            last_seen_updated_at: m.last_seen_updated_at,
            stage_etags: m
                .stage_etags
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            last_head_sha: m.last_head_sha,
            sweep_in_progress: m.sweep_in_progress,
            candidate_high_water: m.candidate_high_water,
        }
    }
}

#[async_trait]
impl SyncWatermarkRepository for SeaOrmSyncWatermarkRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: SyncWatermarkRecord,
    ) -> Result<SyncWatermarkRecord, DomainError> {
        let conn = self.db.conn()?;
        let on_conflict = SecureOnConflict::<SyncWatermarkEntity>::columns([
            sync_watermarks::Column::TenantId,
            sync_watermarks::Column::RepoId,
            sync_watermarks::Column::Family,
        ])
        .update_columns([
            sync_watermarks::Column::LastSeenUpdatedAt,
            sync_watermarks::Column::StageEtags,
            sync_watermarks::Column::LastHeadSha,
            sync_watermarks::Column::SweepInProgress,
            sync_watermarks::Column::CandidateHighWater,
        ])
        .map_err(map_scope_error)?;

        SyncWatermarkEntity::insert(sync_watermark_active_model(tenant_id, &record))
            .secure()
            .scope_with_model(scope, &sync_watermark_active_model(tenant_id, &record))
            .map_err(map_scope_error)?
            .on_conflict(on_conflict)
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(record)
    }

    async fn find(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        family: &str,
    ) -> Result<Option<SyncWatermarkRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = SyncWatermarkEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(sync_watermarks::Column::RepoId.eq(repo_id))
                    .add(sync_watermarks::Column::Family.eq(family)),
            )
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(row.map(Into::into))
    }
}

pub struct SeaOrmEntityFingerprintRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmEntityFingerprintRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

fn entity_fingerprint_active_model(
    tenant_id: Uuid,
    r: &EntityFingerprintRecord,
) -> entity_fingerprints::ActiveModel {
    entity_fingerprints::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        repo_id: ActiveValue::Set(r.repo_id),
        family: ActiveValue::Set(r.family.clone()),
        entity_id: ActiveValue::Set(r.entity_id.clone()),
        fingerprint: ActiveValue::Set(r.fingerprint.clone()),
        updated_at: ActiveValue::Set(r.updated_at.clone()),
        node_id: ActiveValue::Set(r.node_id.clone()),
        child_counts_hash: ActiveValue::Set(r.child_counts_hash.clone()),
        last_refined_at: ActiveValue::Set(r.last_refined_at.clone()),
        refinement_status: ActiveValue::Set(r.refinement_status.clone()),
    }
}

impl From<entity_fingerprints::Model> for EntityFingerprintRecord {
    fn from(m: entity_fingerprints::Model) -> Self {
        Self {
            repo_id: m.repo_id,
            family: m.family,
            entity_id: m.entity_id,
            fingerprint: m.fingerprint,
            updated_at: m.updated_at,
            node_id: m.node_id,
            child_counts_hash: m.child_counts_hash,
            last_refined_at: m.last_refined_at,
            refinement_status: m.refinement_status,
        }
    }
}

const FINGERPRINT_UPSERT_CHUNK: usize = 500;

#[async_trait]
impl EntityFingerprintRepository for SeaOrmEntityFingerprintRepository {
    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: EntityFingerprintRecord,
    ) -> Result<EntityFingerprintRecord, DomainError> {
        let conn = self.db.conn()?;
        let on_conflict = SecureOnConflict::<EntityFingerprintEntity>::columns([
            entity_fingerprints::Column::TenantId,
            entity_fingerprints::Column::RepoId,
            entity_fingerprints::Column::Family,
            entity_fingerprints::Column::EntityId,
        ])
        .update_columns([
            entity_fingerprints::Column::Fingerprint,
            entity_fingerprints::Column::UpdatedAt,
            entity_fingerprints::Column::NodeId,
            entity_fingerprints::Column::ChildCountsHash,
            entity_fingerprints::Column::LastRefinedAt,
            entity_fingerprints::Column::RefinementStatus,
        ])
        .map_err(map_scope_error)?;

        EntityFingerprintEntity::insert(entity_fingerprint_active_model(tenant_id, &record))
            .secure()
            .scope_with_model(scope, &entity_fingerprint_active_model(tenant_id, &record))
            .map_err(map_scope_error)?
            .on_conflict(on_conflict)
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(record)
    }

    async fn find_many(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        family: &str,
        entity_ids: &[String],
    ) -> Result<Vec<EntityFingerprintRecord>, DomainError> {
        let conn = self.db.conn()?;
        let mut found = Vec::with_capacity(entity_ids.len());
        for chunk in entity_ids.chunks(FINGERPRINT_UPSERT_CHUNK) {
            let rows = EntityFingerprintEntity::find()
                .secure()
                .scope_with(scope)
                .filter(
                    sea_orm::Condition::all()
                        .add(entity_fingerprints::Column::RepoId.eq(repo_id))
                        .add(entity_fingerprints::Column::Family.eq(family))
                        .add(
                            entity_fingerprints::Column::EntityId
                                .is_in(chunk.iter().map(String::as_str)),
                        ),
                )
                .all(&conn)
                .await
                .map_err(map_scope_error)?;
            found.extend(rows.into_iter().map(Into::into));
        }
        Ok(found)
    }

    async fn upsert_many(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        records: Vec<EntityFingerprintRecord>,
    ) -> Result<(), DomainError> {
        // A batch insert cannot be checked row by row the way the single-row
        // upsert is, so the tenant is checked once here instead. Every row
        // below is built from this one `tenant_id`, which makes the two checks
        // equivalent, and without it a scope that does not cover the tenant
        // would write anyway.
        validate_tenant_in_scope(tenant_id, scope).map_err(map_scope_error)?;

        let conn = self.db.conn()?;
        for chunk in records.chunks(FINGERPRINT_UPSERT_CHUNK) {
            let on_conflict = SecureOnConflict::<EntityFingerprintEntity>::columns([
                entity_fingerprints::Column::TenantId,
                entity_fingerprints::Column::RepoId,
                entity_fingerprints::Column::Family,
                entity_fingerprints::Column::EntityId,
            ])
            .update_columns([
                entity_fingerprints::Column::Fingerprint,
                entity_fingerprints::Column::UpdatedAt,
                entity_fingerprints::Column::NodeId,
                entity_fingerprints::Column::ChildCountsHash,
                entity_fingerprints::Column::LastRefinedAt,
                entity_fingerprints::Column::RefinementStatus,
            ])
            .map_err(map_scope_error)?;
            let models = chunk
                .iter()
                .map(|record| entity_fingerprint_active_model(tenant_id, record));
            EntityFingerprintEntity::insert_many(models)
                .secure()
                .scope_unchecked(scope)
                .map_err(map_scope_error)?
                .on_conflict(on_conflict)
                .exec(&conn)
                .await
                .map_err(map_scope_error)?;
        }
        Ok(())
    }

    async fn find(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        family: &str,
        entity_id: &str,
    ) -> Result<Option<EntityFingerprintRecord>, DomainError> {
        let conn = self.db.conn()?;
        let row = EntityFingerprintEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(entity_fingerprints::Column::RepoId.eq(repo_id))
                    .add(entity_fingerprints::Column::Family.eq(family))
                    .add(entity_fingerprints::Column::EntityId.eq(entity_id)),
            )
            .one(&conn)
            .await
            .map_err(map_scope_error)?;

        Ok(row.map(Into::into))
    }
}

pub struct SeaOrmConversationRepository {
    db: Arc<DbProvider>,
}

impl SeaOrmConversationRepository {
    #[must_use]
    pub fn new(db: Arc<DbProvider>) -> Self {
        Self { db }
    }
}

const GROUPING_CHUNK: usize = 500;

fn rows_of_parents<C: ColumnTrait>(
    repo_column: C,
    repo_id: i64,
    parent_column: C,
    parents: &[i64],
) -> sea_orm::Condition {
    sea_orm::Condition::all()
        .add(repo_column.eq(repo_id))
        .add(parent_column.is_in(parents.iter().copied()))
}

fn conversation_from_model(m: logical_conversations::Model) -> LogicalConversation {
    LogicalConversation {
        repo_id: m.repo_id,
        conv_type: m.conv_type,
        root_comment_id: m.root_comment_id,
        parent_kind: m.parent_kind,
        parent_number: m.parent_number,
        comment_count: m.comment_count,
        is_resolved: m.is_resolved,
        created_at: m.created_at,
    }
}

/// A session the queue took in: anything but a `failed` session that never started.
fn accepted_session() -> sea_orm::Condition {
    sea_orm::Condition::any()
        .add(sync_sessions::Column::Status.ne(SessionStatus::Failed.as_str()))
        .add(sync_sessions::Column::StartedAt.is_not_null())
}

const NEWEST: &str = "newest";
const NEWEST_RANK: &str = "rank_in_repo";

/// The newest session of each repository among the sessions `ranked` keeps,
/// by `created_at` then `id`, narrowed by `outer`, in slug order: one query,
/// whatever the number of repositories.
async fn newest_session_per_repo<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    ranked: sea_orm::Condition,
    outer: sea_orm::Condition,
    limit: Option<u64>,
) -> Result<Vec<SyncSessionRecord>, DomainError> {
    use sea_orm::sea_query::{OverStatement as _, SelectExprTrait as _};
    use sea_orm::{ExprTrait as _, QueryFilter as _};

    let newest_first_per_repo = WindowStatement::new()
        .partition_by_columns([
            sync_sessions::Column::TenantId,
            sync_sessions::Column::RepoFullName,
        ])
        .order_by(sync_sessions::Column::CreatedAt, Order::Desc)
        .order_by(sync_sessions::Column::Id, Order::Desc)
        .take();
    let mut query = SyncSessionEntity::find()
        .secure()
        .scope_with(scope)
        .with_ctes()
        .cte::<SyncSessionEntity>(NEWEST, |body| {
            body.select_only()
                .column(sync_sessions::Column::Id)
                .expr(
                    Func::cust(Alias::new("ROW_NUMBER"))
                        .over(newest_first_per_repo)
                        .alias(NEWEST_RANK),
                )
                .filter(ranked)
        })
        .join_cte(
            NEWEST,
            sea_orm::Condition::all().add(
                Expr::col((Alias::new(NEWEST), Alias::new("id")))
                    .equals((SyncSessionEntity, sync_sessions::Column::Id)),
            ),
        )
        .filter(outer)
        .filter(
            sea_orm::Condition::all()
                .add(Expr::col((Alias::new(NEWEST), Alias::new(NEWEST_RANK))).eq(1)),
        )
        .order_by(sync_sessions::Column::RepoFullName, Order::Asc);
    if let Some(limit) = limit {
        query = query.limit(limit);
    }
    query
        .all(conn)
        .await
        .map_err(map_scope_error)?
        .into_iter()
        .map(TryInto::try_into)
        .collect()
}

#[derive(sea_orm::FromQueryResult)]
struct ParentNumber {
    number: i64,
}

#[derive(sea_orm::FromQueryResult)]
struct CommentGroupingRow {
    id: i64,
    issue_number: i64,
    body: Option<String>,
    created_at: String,
    conversation_id: Option<i64>,
}

#[derive(sea_orm::FromQueryResult)]
struct ReviewCommentGroupingRow {
    id: i64,
    pull_number: i64,
    in_reply_to_id: Option<i64>,
    created_at: String,
    conversation_id: Option<i64>,
}

#[derive(sea_orm::FromQueryResult)]
struct ReviewThreadGroupingRow {
    id: String,
    pull_number: i64,
    is_resolved: bool,
    comments_count: i64,
}

#[async_trait]
impl ConversationRepository for SeaOrmConversationRepository {
    async fn pull_numbers(
        &self,
        scope: &AccessScope,
        repo_id: i64,
    ) -> Result<Vec<i64>, DomainError> {
        let conn = self.db.conn()?;
        let rows: Vec<ParentNumber> = PullRequestEntity::find()
            .secure()
            .scope_with(scope)
            .filter(sea_orm::Condition::all().add(pull_requests::Column::RepoId.eq(repo_id)))
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column_as(pull_requests::Column::Number, "number")
                    .into_model::<ParentNumber>()
            })
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(|row| row.number).collect())
    }

    async fn comments_for_grouping(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        issue_numbers: &[i64],
    ) -> Result<Vec<CommentForGrouping>, DomainError> {
        let conn = self.db.conn()?;
        let mut out = Vec::new();
        for chunk in issue_numbers.chunks(GROUPING_CHUNK) {
            let rows: Vec<CommentGroupingRow> = CommentEntity::find()
                .secure()
                .scope_with(scope)
                .filter(rows_of_parents(
                    comments::Column::RepoId,
                    repo_id,
                    comments::Column::IssueNumber,
                    chunk,
                ))
                .project_all(&conn, |select| {
                    select
                        .select_only()
                        .columns([
                            comments::Column::Id,
                            comments::Column::IssueNumber,
                            comments::Column::Body,
                            comments::Column::CreatedAt,
                            comments::Column::ConversationId,
                        ])
                        .into_model::<CommentGroupingRow>()
                })
                .await
                .map_err(map_scope_error)?;
            out.extend(rows.into_iter().map(|m| CommentForGrouping {
                id: m.id,
                issue_number: m.issue_number,
                body: m.body,
                created_at: m.created_at,
                conversation_id: m.conversation_id,
            }));
        }
        Ok(out)
    }

    async fn review_comments_for_grouping(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_numbers: &[i64],
    ) -> Result<Vec<ReviewCommentForGrouping>, DomainError> {
        let conn = self.db.conn()?;
        let mut out = Vec::new();
        for chunk in pull_numbers.chunks(GROUPING_CHUNK) {
            let rows: Vec<ReviewCommentGroupingRow> = ReviewCommentEntity::find()
                .secure()
                .scope_with(scope)
                .filter(rows_of_parents(
                    review_comments::Column::RepoId,
                    repo_id,
                    review_comments::Column::PullNumber,
                    chunk,
                ))
                .project_all(&conn, |select| {
                    select
                        .select_only()
                        .columns([
                            review_comments::Column::Id,
                            review_comments::Column::PullNumber,
                            review_comments::Column::InReplyToId,
                            review_comments::Column::CreatedAt,
                            review_comments::Column::ConversationId,
                        ])
                        .into_model::<ReviewCommentGroupingRow>()
                })
                .await
                .map_err(map_scope_error)?;
            out.extend(rows.into_iter().map(|m| ReviewCommentForGrouping {
                id: m.id,
                pull_number: m.pull_number,
                in_reply_to_id: m.in_reply_to_id,
                created_at: m.created_at,
                conversation_id: m.conversation_id,
            }));
        }
        Ok(out)
    }

    async fn review_threads_for_grouping(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        pull_numbers: &[i64],
    ) -> Result<Vec<ReviewThreadForGrouping>, DomainError> {
        let conn = self.db.conn()?;
        let mut out = Vec::new();
        for chunk in pull_numbers.chunks(GROUPING_CHUNK) {
            let rows: Vec<ReviewThreadGroupingRow> = ReviewThreadEntity::find()
                .secure()
                .scope_with(scope)
                .filter(rows_of_parents(
                    review_threads::Column::RepoId,
                    repo_id,
                    review_threads::Column::PullNumber,
                    chunk,
                ))
                .project_all(&conn, |select| {
                    select
                        .select_only()
                        .columns([
                            review_threads::Column::Id,
                            review_threads::Column::PullNumber,
                            review_threads::Column::IsResolved,
                            review_threads::Column::CommentsCount,
                        ])
                        .into_model::<ReviewThreadGroupingRow>()
                })
                .await
                .map_err(map_scope_error)?;
            out.extend(rows.into_iter().map(|m| ReviewThreadForGrouping {
                id: m.id,
                pull_number: m.pull_number,
                is_resolved: m.is_resolved,
                comments_count: m.comments_count,
            }));
        }
        Ok(out)
    }

    async fn issues_with_comments_since(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        since: Option<DateTimeUtc>,
    ) -> Result<Vec<i64>, DomainError> {
        let conn = self.db.conn()?;
        let mut condition = sea_orm::Condition::all().add(comments::Column::RepoId.eq(repo_id));
        if let Some(since) = since {
            condition = condition.add(comments::Column::ExtractedAt.gte(since));
        }
        let rows: Vec<ParentNumber> = CommentEntity::find()
            .secure()
            .scope_with(scope)
            .filter(condition)
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column_as(comments::Column::IssueNumber, "number")
                    .distinct()
                    .into_model::<ParentNumber>()
            })
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(|row| row.number).collect())
    }

    async fn pulls_with_review_comments_since(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        since: Option<DateTimeUtc>,
    ) -> Result<Vec<i64>, DomainError> {
        let conn = self.db.conn()?;
        let mut condition =
            sea_orm::Condition::all().add(review_comments::Column::RepoId.eq(repo_id));
        if let Some(since) = since {
            condition = condition.add(review_comments::Column::ExtractedAt.gte(since));
        }
        let rows: Vec<ParentNumber> = ReviewCommentEntity::find()
            .secure()
            .scope_with(scope)
            .filter(condition)
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column_as(review_comments::Column::PullNumber, "number")
                    .distinct()
                    .into_model::<ParentNumber>()
            })
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(|row| row.number).collect())
    }

    async fn conversation_parents(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        conv_type: &str,
    ) -> Result<Vec<i64>, DomainError> {
        let conn = self.db.conn()?;
        let rows: Vec<ParentNumber> = LogicalConversationEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(logical_conversations::Column::RepoId.eq(repo_id))
                    .add(logical_conversations::Column::ConvType.eq(conv_type)),
            )
            .project_all(&conn, |select| {
                select
                    .select_only()
                    .column_as(logical_conversations::Column::ParentNumber, "number")
                    .distinct()
                    .into_model::<ParentNumber>()
            })
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(|row| row.number).collect())
    }

    async fn conversations_of(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        conv_type: &str,
        parent_numbers: &[i64],
    ) -> Result<Vec<LogicalConversation>, DomainError> {
        let conn = self.db.conn()?;
        let mut out = Vec::new();
        for chunk in parent_numbers.chunks(GROUPING_CHUNK) {
            let rows = LogicalConversationEntity::find()
                .secure()
                .scope_with(scope)
                .filter(
                    rows_of_parents(
                        logical_conversations::Column::RepoId,
                        repo_id,
                        logical_conversations::Column::ParentNumber,
                        chunk,
                    )
                    .add(logical_conversations::Column::ConvType.eq(conv_type)),
                )
                .all(&conn)
                .await
                .map_err(map_scope_error)?;
            out.extend(rows.into_iter().map(conversation_from_model));
        }
        Ok(out)
    }

    async fn list(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        parent_number: Option<i64>,
    ) -> Result<Vec<LogicalConversation>, DomainError> {
        let conn = self.db.conn()?;
        let mut condition =
            sea_orm::Condition::all().add(logical_conversations::Column::RepoId.eq(repo_id));
        if let Some(number) = parent_number {
            condition = condition.add(logical_conversations::Column::ParentNumber.eq(number));
        }
        let rows = LogicalConversationEntity::find()
            .secure()
            .scope_with(scope)
            .filter(condition)
            .order_by(logical_conversations::Column::ParentNumber, Order::Asc)
            .order_by(logical_conversations::Column::ConvType, Order::Asc)
            .order_by(logical_conversations::Column::RootCommentId, Order::Asc)
            .all(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(conversation_from_model).collect())
    }

    async fn upsert(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        record: LogicalConversation,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        let model = logical_conversations::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            repo_id: ActiveValue::Set(record.repo_id),
            conv_type: ActiveValue::Set(record.conv_type),
            root_comment_id: ActiveValue::Set(record.root_comment_id),
            parent_kind: ActiveValue::Set(record.parent_kind),
            parent_number: ActiveValue::Set(record.parent_number),
            comment_count: ActiveValue::Set(record.comment_count),
            is_resolved: ActiveValue::Set(record.is_resolved),
            created_at: ActiveValue::Set(record.created_at),
            extracted_at: ActiveValue::Set(Some(Utc::now())),
        };
        let on_conflict = SecureOnConflict::<LogicalConversationEntity>::columns([
            logical_conversations::Column::TenantId,
            logical_conversations::Column::RepoId,
            logical_conversations::Column::ConvType,
            logical_conversations::Column::RootCommentId,
        ])
        .update_columns([
            logical_conversations::Column::ParentKind,
            logical_conversations::Column::ParentNumber,
            logical_conversations::Column::CommentCount,
            logical_conversations::Column::IsResolved,
            logical_conversations::Column::CreatedAt,
            logical_conversations::Column::ExtractedAt,
        ])
        .map_err(map_scope_error)?;
        LogicalConversationEntity::insert(model.clone())
            .secure()
            .scope_with_model(scope, &model)
            .map_err(map_scope_error)?
            .on_conflict(on_conflict)
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(())
    }

    async fn delete(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        conv_type: &str,
        root_comment_ids: &[i64],
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn()?;
        let mut removed = 0;
        for chunk in root_comment_ids.chunks(GROUPING_CHUNK) {
            removed += LogicalConversationEntity::delete_many()
                .secure()
                .scope_with(scope)
                .filter(
                    sea_orm::Condition::all()
                        .add(logical_conversations::Column::RepoId.eq(repo_id))
                        .add(logical_conversations::Column::ConvType.eq(conv_type))
                        .add(
                            logical_conversations::Column::RootCommentId
                                .is_in(chunk.iter().copied()),
                        ),
                )
                .exec(&conn)
                .await
                .map_err(map_scope_error)?
                .rows_affected;
        }
        Ok(removed)
    }

    async fn set_comment_conversation(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        comment_id: i64,
        conversation_id: Option<i64>,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        CommentEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(comments::Column::RepoId.eq(repo_id))
                    .add(comments::Column::Id.eq(comment_id)),
            )
            .col_expr(
                comments::Column::ConversationId,
                Expr::value(conversation_id),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(())
    }

    async fn set_review_comment_conversation(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        comment_id: i64,
        conversation_id: Option<i64>,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        ReviewCommentEntity::update_many()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(review_comments::Column::RepoId.eq(repo_id))
                    .add(review_comments::Column::Id.eq(comment_id)),
            )
            .col_expr(
                review_comments::Column::ConversationId,
                Expr::value(conversation_id),
            )
            .exec(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(())
    }

    async fn comments_in(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        root_comment_id: i64,
    ) -> Result<Vec<Comment>, DomainError> {
        let conn = self.db.conn()?;
        let rows = CommentEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(comments::Column::RepoId.eq(repo_id))
                    .add(comments::Column::ConversationId.eq(root_comment_id)),
            )
            .order_by(comments::Column::CreatedAt, Order::Asc)
            .order_by(comments::Column::Id, Order::Asc)
            .all(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn review_comments_in(
        &self,
        scope: &AccessScope,
        repo_id: i64,
        root_comment_id: i64,
    ) -> Result<Vec<ReviewComment>, DomainError> {
        let conn = self.db.conn()?;
        let rows = ReviewCommentEntity::find()
            .secure()
            .scope_with(scope)
            .filter(
                sea_orm::Condition::all()
                    .add(review_comments::Column::RepoId.eq(repo_id))
                    .add(review_comments::Column::ConversationId.eq(root_comment_id)),
            )
            .order_by(review_comments::Column::CreatedAt, Order::Asc)
            .order_by(review_comments::Column::Id, Order::Asc)
            .all(&conn)
            .await
            .map_err(map_scope_error)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }
}
