//! The gear's [`Worker`]: one implementation handling every phase, fetching
//! through the GitHub port and writing through the sync writer.
//!
//! Discovery fetches the repository row and seeds one Indexing task per
//! enabled family. Each Indexing task walks its family's listings, writes
//! them, and seeds one Refinement task per entity that has per-entity
//! sub-resources to fetch. Each Refinement task fetches and writes exactly one
//! entity's detail, in its own transaction, so a run interrupted anywhere
//! leaves nothing half-written.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use github_mirror_sdk::{CountDrift, SyncSummary};
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::change_gate::{self, ChangeGate, GateInputs};
use super::sweep_watermark::{SweepStart, SweepWatermark, high_water, is_stale};
use super::task::{Entity, ExtractionTask, Family, NewTask, RunIdentity, TaskKind, TaskPriority};
use super::verification::{CountGap, GapOutcome, pull_gaps};
use super::worker::{Worker, WorkerContext};
use crate::domain::error::DomainError;
use crate::domain::ports::github::{
    ActionsListing, CommitDetail, CommitListing, FetchOptions, ForceMode, GithubPort, IssueDetail,
    Listing, ListingCompleteness, ListingState, MetadataListing, PullBatchEntry, PullDetail,
    RepoRef,
};
use crate::domain::repo::{
    CommitRecord, ContributorRecord, IssueRecord, PullRequestRecord, PullRequestRepository,
    RepoRecord, SyncSessionRepository, SyncWriter, WorkflowRunRecord,
};
use crate::domain::scope::{CollectionMode, ScopeConfig};

const PULLS_PER_BATCH: usize = 20;

/// What a family's walk leaves for the next run once it reached its end.
#[domain_model]
#[derive(Debug, Clone, Default)]
pub struct SweptEnd {
    /// Page one's `ETag` of each listing walked, by listing path.
    pub stage_etags: BTreeMap<String, String>,
}

/// What the commits walk leaves for the next run once it reached its end.
#[domain_model]
#[derive(Debug, Clone, Default)]
pub struct CommitSweptEnd {
    pub swept: SweptEnd,
    /// The default branch's head this walk saw, the base of the next run's
    /// comparison.
    pub head_sha: Option<String>,
}

/// Everything the tasks of one run share.
///
/// `repo_id` is learned by Discovery and read by every later task; the
/// completeness flags and the summary are accumulated as tasks finish and
/// read by the service once the run is over.
#[domain_model]
pub struct RunState {
    pub session_id: Uuid,
    pub scope: AccessScope,
    pub tenant_id: Uuid,
    pub owner: String,
    pub name: String,
    pub options: FetchOptions,
    repo_id: OnceLock<i64>,
    complete: Mutex<ListingCompleteness>,
    swept: Mutex<HashMap<Family, SweptEnd>>,
    commit_swept: Mutex<Option<CommitSweptEnd>>,
    summary: Mutex<SyncSummary>,
    drift: Mutex<Vec<CountDrift>>,
    contributors: Mutex<HashMap<i64, ContributorRecord>>,
    /// The size of the last count gap seen per pull request and entity type,
    /// so a repair pass can tell a shrinking gap from one GitHub will not
    /// close.
    gap_sizes: Mutex<HashMap<(i64, String), u64>>,
}

impl RunState {
    #[must_use]
    pub fn new(
        session_id: Uuid,
        scope: AccessScope,
        tenant_id: Uuid,
        owner: &str,
        name: &str,
        options: FetchOptions,
    ) -> Self {
        Self {
            session_id,
            scope,
            tenant_id,
            owner: owner.to_owned(),
            name: name.to_owned(),
            options,
            repo_id: OnceLock::new(),
            complete: Mutex::new(ListingCompleteness::none()),
            swept: Mutex::new(HashMap::new()),
            commit_swept: Mutex::new(None),
            summary: Mutex::new(SyncSummary {
                repository: format!("{owner}/{name}"),
                ..SyncSummary::default()
            }),
            drift: Mutex::new(Vec::new()),
            contributors: Mutex::new(HashMap::new()),
            gap_sizes: Mutex::new(HashMap::new()),
        }
    }

    /// GitHub's id for the repository, once Discovery has run.
    ///
    /// # Errors
    /// `Internal` when asked before Discovery — a scheduling bug, since every
    /// other phase is seeded by it.
    pub fn repo_id(&self) -> Result<i64, DomainError> {
        self.repo_id
            .get()
            .copied()
            .ok_or_else(|| DomainError::internal("repository was not discovered before indexing"))
    }

    #[must_use]
    pub fn identity(&self) -> RunIdentity {
        RunIdentity {
            session_id: self.session_id,
            tenant_id: self.tenant_id,
        }
    }

    /// # Errors
    /// As [`Self::repo_id`]: the repository must have been discovered.
    pub fn repo_ref(&self) -> Result<RepoRef<'_>, DomainError> {
        Ok(RepoRef {
            owner: &self.owner,
            name: &self.name,
            repo_id: self.repo_id()?,
        })
    }

    /// Which listings this run walked to their end.
    #[must_use]
    pub fn completeness(&self) -> ListingCompleteness {
        self.complete
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Row counts so far, in the shape the session records.
    #[must_use]
    pub fn summary(&self) -> SyncSummary {
        self.summary
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record_completeness(&self, complete: &ListingCompleteness) {
        self.complete
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .absorb(complete);
    }

    /// Record that `family`'s sweep reached its last page, so its watermark
    /// may be promoted. Independent of [`Self::completeness`]: a walk bounded
    /// by `updated_after` saw everything it asked for without seeing everything there
    /// is, so it may advance the watermark but not drive reconciliation.
    fn mark_swept(&self, family: Family, end: SweptEnd) {
        self.swept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(family, end);
    }

    #[must_use]
    pub fn swept_end(&self, family: Family) -> Option<SweptEnd> {
        self.swept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&family)
            .cloned()
    }

    fn mark_commit_swept(&self, end: CommitSweptEnd) {
        *self
            .commit_swept
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(end);
    }

    #[must_use]
    pub fn commit_swept_end(&self) -> Option<CommitSweptEnd> {
        self.commit_swept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn accept_drift(&self, drift: CountDrift) {
        self.drift
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(drift);
    }

    #[must_use]
    pub fn drift(&self) -> Vec<CountDrift> {
        self.drift
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn absorb_contributors(&self, records: Vec<ContributorRecord>) {
        let mut known = self
            .contributors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for record in records {
            match known.entry(record.user_id) {
                Entry::Vacant(slot) => {
                    slot.insert(record);
                }
                Entry::Occupied(mut slot) => slot.get_mut().absorb(record),
            }
        }
    }

    /// Record how wide `entity_type`'s gap on this pull request is now, and
    /// answer with how wide it was on the pass before.
    fn note_gap(&self, pull_number: i64, entity_type: &str, size: u64) -> Option<u64> {
        self.gap_sizes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((pull_number, entity_type.to_owned()), size)
    }

    #[must_use]
    pub fn take_contributors(&self) -> Vec<ContributorRecord> {
        let mut known = self
            .contributors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *known).into_values().collect()
    }

    fn tally(&self, add: impl FnOnce(&mut SyncSummary)) {
        add(&mut self.summary.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// The session of the job a run serves: Discovery stores the repository id
/// on it, and binds the repository to the credential the sync names
/// (gears-rust#5970).
#[domain_model]
pub struct JobSession {
    pub sync_sessions: Arc<dyn SyncSessionRepository>,
    /// The scope the session row is written in.
    pub scope: AccessScope,
    /// The session Discovery writes to.
    pub session_id: Uuid,
    /// Whether the session's `credential_key` is a candidate to bind.
    pub binds_credential: bool,
}

impl JobSession {
    /// Store `repo_id` on the session and bind `repo_full_name` to the
    /// session's candidate credential.
    ///
    /// # Errors
    /// As the session table answers, and `Internal` when it holds no row for
    /// the session: a missing row is a bug or a concurrent delete, and the run
    /// must not go on as if the repository were bound.
    pub async fn record_discovery(
        &self,
        repo_full_name: &str,
        repo_id: i64,
    ) -> Result<(), DomainError> {
        let mut written = self
            .sync_sessions
            .record_repo_id(&self.scope, self.session_id, repo_id)
            .await?;
        if self.binds_credential {
            written &= self
                .sync_sessions
                .bind_credential_key(&self.scope, self.session_id)
                .await?;
        }
        if written {
            return Ok(());
        }
        if self
            .sync_sessions
            .find_by_id(&self.scope, self.session_id)
            .await?
            .is_none()
        {
            return Err(DomainError::internal(format!(
                "no session for {repo_full_name} to record its discovery on"
            )));
        }
        Ok(())
    }
}

/// The worker behind every task of one repository sync.
#[domain_model]
pub struct MirrorWorker {
    github: Arc<dyn GithubPort>,
    writer: Arc<dyn SyncWriter>,
    gate: Arc<ChangeGate>,
    watermark: Arc<SweepWatermark>,
    pull_requests: Arc<dyn PullRequestRepository>,
    run: Arc<RunState>,
    configured_scope: ScopeConfig,
    session: Option<JobSession>,
    pull_batch_size: tokio::sync::Mutex<usize>,
    batched_pulls: Mutex<HashMap<i64, PullBatchEntry>>,
}

impl MirrorWorker {
    #[must_use]
    pub fn new(
        github: Arc<dyn GithubPort>,
        writer: Arc<dyn SyncWriter>,
        gate: Arc<ChangeGate>,
        watermark: Arc<SweepWatermark>,
        pull_requests: Arc<dyn PullRequestRepository>,
        run: Arc<RunState>,
        configured_scope: ScopeConfig,
    ) -> Self {
        Self {
            github,
            writer,
            gate,
            watermark,
            pull_requests,
            run,
            configured_scope,
            session: None,
            pull_batch_size: tokio::sync::Mutex::new(PULLS_PER_BATCH),
            batched_pulls: Mutex::new(HashMap::new()),
        }
    }

    /// Record Discovery on the job's session as soon as it has read the
    /// repository, before any later phase runs: a run that stops partway
    /// leaves the session with the repository id and the repository bound,
    /// so its resume reads with the same credential.
    #[must_use]
    pub fn with_job_session(mut self, session: Option<JobSession>) -> Self {
        self.session = session;
        self
    }

    fn moves_watermarks(&self) -> bool {
        self.run.options.since.is_none() && self.run.options.scope.covers(&self.configured_scope)
    }

    async fn seed_refinements(
        &self,
        ctx: &WorkerContext,
        entity: Entity,
        candidates: Vec<RefinementCandidate>,
    ) -> Result<(), DomainError> {
        if candidates.is_empty() {
            return Ok(());
        }
        let run = &self.run;
        run.options.telemetry.add_indexed(candidates.len());
        let items: Vec<(&str, &GateInputs)> = candidates
            .iter()
            .map(|candidate| (candidate.entity_id.as_str(), &candidate.inputs))
            .collect();
        let reasons = self
            .gate
            .evaluate_page(
                &run.scope,
                run.tenant_id,
                run.repo_id()?,
                entity,
                &items,
                Utc::now(),
                run.options.force.refetches_all(),
            )
            .await?;
        for (candidate, reason) in candidates.into_iter().zip(reasons) {
            let Some(reason) = reason else {
                run.options.telemetry.add_skipped();
                continue;
            };
            tracing::debug!(
                entity = %entity,
                entity_id = %candidate.entity_id,
                reason = reason.as_str(),
                "refining"
            );
            self.seed(
                ctx,
                TaskKind::Refine(entity),
                Some(candidate.entity_id),
                candidate.priority,
            );
        }
        Ok(())
    }

    async fn mark_refined(&self, entity: Entity, entity_id: &str) -> Result<(), DomainError> {
        let run = &self.run;
        self.gate
            .mark_refined(
                &run.scope,
                run.tenant_id,
                run.repo_id()?,
                entity,
                entity_id,
                Utc::now(),
            )
            .await?;
        run.options.telemetry.add_refined();
        Ok(())
    }

    fn seed(
        &self,
        ctx: &WorkerContext,
        kind: TaskKind,
        entity_id: Option<String>,
        priority: TaskPriority,
    ) {
        self.seed_attempt(ctx, kind, entity_id, priority, 0);
    }

    fn seed_attempt(
        &self,
        ctx: &WorkerContext,
        kind: TaskKind,
        entity_id: Option<String>,
        priority: TaskPriority,
        attempt: u32,
    ) {
        ctx.queue.enqueue_task(&NewTask {
            run: self.run.identity(),
            kind,
            entity_id,
            priority,
            attempt,
        });
    }

    async fn discover(&self, ctx: &WorkerContext) -> Result<(), DomainError> {
        let run = &self.run;
        let github = &self.github;
        let repository = github
            .get_repository(&run.owner, &run.name, &run.options)
            .await?;
        self.store_discovered_repository(ctx, repository).await
    }

    async fn store_discovered_repository(
        &self,
        ctx: &WorkerContext,
        repository: RepoRecord,
    ) -> Result<(), DomainError> {
        let run = &self.run;
        let stored = self
            .writer
            .write_repository(&run.scope, run.tenant_id, repository)
            .await?;
        run.repo_id.set(stored.id).map_err(|_| {
            DomainError::internal("the repository was discovered twice in one sync")
        })?;
        run.options.public_repo.set(!stored.private).map_err(|_| {
            DomainError::internal("the repository was discovered twice in one sync")
        })?;
        run.tally(|s| s.repository.clone_from(&stored.full_name));
        // A failed write fails Discovery and so the sync: a repository read
        // with a tenant credential must not be left to a read without a token.
        if let Some(session) = &self.session {
            session
                .record_discovery(&format!("{}/{}", run.owner, run.name), stored.id)
                .await?;
        }

        let objects = run.options.scope.objects;
        let seeds = [
            (
                Family::PullRequests,
                objects.pull_requests,
                TaskPriority::OPEN_PR,
            ),
            (Family::Issues, objects.issues, TaskPriority::OPEN_ISSUE),
            (Family::Commits, objects.commits, TaskPriority::GLOBAL),
            (
                Family::Metadata,
                objects.labels || objects.milestones || objects.releases || objects.branches,
                TaskPriority::GLOBAL,
            ),
            (
                Family::Actions,
                objects.github_actions,
                TaskPriority::GLOBAL,
            ),
        ];
        for (family, enabled, priority) in seeds {
            if enabled {
                self.seed(ctx, TaskKind::Index(family), None, priority);
            }
        }
        Ok(())
    }

    async fn index_issues(&self, ctx: &WorkerContext) -> Result<(), DomainError> {
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let options = &run.options;
        if !options.scope.objects.issues {
            return Ok(());
        }
        let start = self
            .watermark
            .start_sweep(
                &run.scope,
                repo_id,
                Family::Issues,
                options.force.refetches_all(),
            )
            .await?;
        let updated_after = start.updated_after;
        let stop_at = updated_after.max(options.since);
        let mut swept: HashSet<i64> = HashSet::new();
        let mut stage_etags: BTreeMap<String, String> = BTreeMap::new();

        let mut high = self
            .walk_issues(
                ctx,
                ListingState::All,
                stop_at,
                &start,
                &mut swept,
                &mut stage_etags,
            )
            .await?;
        if options.since > updated_after {
            let open_high = self
                .walk_issues(
                    ctx,
                    ListingState::Open,
                    updated_after,
                    &start,
                    &mut swept,
                    &mut stage_etags,
                )
                .await?;
            high = high.max(open_high);
        }
        self.walk_issue_comments(ctx, updated_after, &start, &mut stage_etags)
            .await?;
        self.walk_issue_events(ctx, stop_at, &start, &mut stage_etags)
            .await?;

        if !ctx.cancel.is_cancelled() && self.moves_watermarks() {
            run.mark_swept(Family::Issues, SweptEnd { stage_etags });
        }
        self.watermark
            .stage(&run.scope, run.tenant_id, repo_id, Family::Issues, high)
            .await?;
        Ok(())
    }

    async fn walk_issues(
        &self,
        ctx: &WorkerContext,
        state: ListingState,
        since: Option<DateTime<Utc>>,
        start: &SweepStart,
        swept: &mut HashSet<i64>,
        stage_etags: &mut BTreeMap<String, String>,
    ) -> Result<Option<DateTime<Utc>>, DomainError> {
        let mut high = start.updated_after;
        let github = &self.github;
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let mut next_url: Option<String> = None;
        while !ctx.cancel.is_cancelled() {
            let mut listing = github
                .get_issues_page(repo, state, since, next_url.as_deref(), options)
                .await?;
            if page_one_unchanged(start, listing.stage_etag.take(), stage_etags) {
                break;
            }
            run.record_completeness(&listing.complete);
            listing.issues.retain(|i| swept.insert(i.number));
            let seen: Vec<&str> = listing
                .issues
                .iter()
                .map(|i| i.updated_at.as_str())
                .collect();
            high = high_water(&seen, high);

            let candidates = self.issue_candidates(&listing.issues, start.updated_after);
            run.absorb_contributors(std::mem::take(&mut listing.contributors));
            let issues = count(&listing.issues);
            next_url = listing.next_url.take();
            self.writer
                .write_issue_listing(&run.scope, run.tenant_id, repo_id, listing)
                .await?;
            self.seed_refinements(ctx, Entity::Issue, candidates)
                .await?;
            run.tally(|s| s.issues_synced += issues);
            if next_url.is_none() {
                break;
            }
        }
        Ok(high)
    }

    fn issue_candidates(
        &self,
        issues: &[IssueRecord],
        updated_after: Option<DateTime<Utc>>,
    ) -> Vec<RefinementCandidate> {
        let collection = self.run.options.scope.collection;
        let mut candidates = Vec::new();
        for issue in issues {
            if is_stale(Some(&issue.updated_at), updated_after) {
                continue;
            }
            let open = issue.state == "open";
            if !collection.wants_issue_detail(open) {
                continue;
            }
            candidates.push(RefinementCandidate {
                entity_id: issue.number.to_string(),
                inputs: issue_inputs(issue),
                priority: if open {
                    TaskPriority::OPEN_ISSUE
                } else {
                    TaskPriority::CLOSED_ISSUE
                },
            });
        }
        candidates
    }

    async fn walk_issue_comments(
        &self,
        ctx: &WorkerContext,
        since: Option<DateTime<Utc>>,
        start: &SweepStart,
        stage_etags: &mut BTreeMap<String, String>,
    ) -> Result<(), DomainError> {
        let github = &self.github;
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let mut page = 1;
        while !ctx.cancel.is_cancelled() {
            let mut listing = github
                .get_issue_comments_page(repo, since, page, options)
                .await?;
            if page_one_unchanged(start, listing.stage_etag.take(), stage_etags) {
                break;
            }
            run.record_completeness(&listing.complete);
            run.absorb_contributors(std::mem::take(&mut listing.contributors));
            let comments = count(&listing.comments);
            let last_page = listing.swept_to_end;
            self.writer
                .write_issue_listing(&run.scope, run.tenant_id, repo_id, listing)
                .await?;
            run.tally(|s| s.comments_synced += comments);
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(())
    }

    async fn walk_issue_events(
        &self,
        ctx: &WorkerContext,
        stop_at: Option<DateTime<Utc>>,
        start: &SweepStart,
        stage_etags: &mut BTreeMap<String, String>,
    ) -> Result<(), DomainError> {
        let github = &self.github;
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let mut page = 1;
        while !ctx.cancel.is_cancelled() {
            let mut listing = github.get_issue_events_page(repo, page, options).await?;
            if page_one_unchanged(start, listing.stage_etag.take(), stage_etags) {
                break;
            }
            let all_older = !listing.issue_events.is_empty()
                && listing
                    .issue_events
                    .iter()
                    .all(|e| is_stale(Some(&e.created_at), stop_at));
            let events = count(&listing.issue_events);
            let last_page = listing.swept_to_end || all_older;
            self.writer
                .write_issue_listing(&run.scope, run.tenant_id, repo_id, listing)
                .await?;
            run.tally(|s| s.issue_events_synced += events);
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(())
    }

    async fn refine_issue(&self, task: &ExtractionTask) -> Result<(), DomainError> {
        let run = &self.run;
        let github = &self.github;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let number = entity_number(task)?;
        let open = task.priority.is_open_tier();
        let collection = options.scope.collection;

        let mut detail = IssueDetail {
            issue_number: number,
            ..IssueDetail::default()
        };
        if collection.reactions.includes(open) {
            detail.reactions = github.get_issue_reactions(repo, number, options).await?;
        }
        if collection.timeline.includes(open) {
            detail.timeline = Some(github.get_issue_timeline(repo, number, options).await?);
        }
        let (reactions, timeline) = (
            count(&detail.reactions),
            count(detail.timeline.as_deref().unwrap_or_default()),
        );
        self.writer
            .write_issue_detail(&run.scope, run.tenant_id, repo_id, detail)
            .await?;
        run.tally(|s| {
            s.issue_reactions_synced += reactions;
            s.issue_timeline_synced += timeline;
        });
        self.mark_refined(Entity::Issue, &number.to_string()).await
    }

    async fn index_pull_requests(&self, ctx: &WorkerContext) -> Result<(), DomainError> {
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let options = &run.options;
        if !options.scope.objects.pull_requests {
            return Ok(());
        }
        let start = self
            .watermark
            .start_sweep(
                &run.scope,
                repo_id,
                Family::PullRequests,
                options.force.refetches_all(),
            )
            .await?;
        let updated_after = start.updated_after;
        let stop_at = updated_after.max(options.since);
        let mut swept: HashSet<i64> = HashSet::new();
        let mut stage_etags: BTreeMap<String, String> = BTreeMap::new();

        let mut high = self
            .walk_pulls(
                ctx,
                ListingState::All,
                stop_at,
                &start,
                &mut swept,
                &mut stage_etags,
            )
            .await?;
        if options.since > updated_after {
            let open_high = self
                .walk_pulls(
                    ctx,
                    ListingState::Open,
                    updated_after,
                    &start,
                    &mut swept,
                    &mut stage_etags,
                )
                .await?;
            high = high.max(open_high);
        }
        self.walk_pull_comments(ctx, updated_after, &start, &mut stage_etags)
            .await?;

        if !ctx.cancel.is_cancelled() && self.moves_watermarks() {
            run.mark_swept(Family::PullRequests, SweptEnd { stage_etags });
        }
        self.watermark
            .stage(
                &run.scope,
                run.tenant_id,
                repo_id,
                Family::PullRequests,
                high,
            )
            .await?;
        Ok(())
    }

    async fn walk_pulls(
        &self,
        ctx: &WorkerContext,
        state: ListingState,
        stop_before: Option<DateTime<Utc>>,
        start: &SweepStart,
        swept: &mut HashSet<i64>,
        stage_etags: &mut BTreeMap<String, String>,
    ) -> Result<Option<DateTime<Utc>>, DomainError> {
        let mut high = start.updated_after;
        let github = &self.github;
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let mut page = 1;
        while !ctx.cancel.is_cancelled() {
            let mut listing = github
                .get_pull_requests_page(repo, state, page, options)
                .await?;
            if page_one_unchanged(start, listing.stage_etag.take(), stage_etags) {
                break;
            }
            if stop_before.is_none() {
                run.record_completeness(&listing.complete);
            }
            let all_older = !listing.pull_requests.is_empty()
                && listing
                    .pull_requests
                    .iter()
                    .all(|p| is_stale(Some(&p.updated_at), stop_before));
            let last_page = listing.swept_to_end || all_older;
            listing.pull_requests.retain(|p| {
                let wanted = p.state == "open" || !is_stale(Some(&p.updated_at), options.since);
                wanted && swept.insert(p.number)
            });
            let seen: Vec<&str> = listing
                .pull_requests
                .iter()
                .map(|p| p.updated_at.as_str())
                .collect();
            high = high_water(&seen, high);

            let candidates = pull_candidates(&listing.pull_requests, start.updated_after);
            run.absorb_contributors(std::mem::take(&mut listing.contributors));
            let pulls = count(&listing.pull_requests);
            self.writer
                .write_pull_listing(&run.scope, run.tenant_id, repo_id, listing)
                .await?;
            self.seed_refinements(ctx, Entity::PullRequest, candidates)
                .await?;
            run.tally(|s| s.pull_requests_synced += pulls);
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(high)
    }

    async fn walk_pull_comments(
        &self,
        ctx: &WorkerContext,
        since: Option<DateTime<Utc>>,
        start: &SweepStart,
        stage_etags: &mut BTreeMap<String, String>,
    ) -> Result<(), DomainError> {
        let github = &self.github;
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let mut page = 1;
        while !ctx.cancel.is_cancelled() {
            let mut listing = github
                .get_pull_request_comments_page(repo, since, page, options)
                .await?;
            if page_one_unchanged(start, listing.stage_etag.take(), stage_etags) {
                break;
            }
            run.record_completeness(&listing.complete);
            run.absorb_contributors(std::mem::take(&mut listing.contributors));
            let comments = count(&listing.review_comments);
            let last_page = listing.swept_to_end;
            self.writer
                .write_pull_listing(&run.scope, run.tenant_id, repo_id, listing)
                .await?;
            run.tally(|s| s.review_comments_synced += comments);
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(())
    }

    async fn refine_pull_request(
        &self,
        ctx: &WorkerContext,
        task: &ExtractionTask,
    ) -> Result<(), DomainError> {
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let number = entity_number(task)?;
        let batched = self.fetch_batched_pull_detail(ctx, task, number).await?;
        let mut detail = match batched {
            Some(detail) => detail,
            None => self.fetch_pull_detail(number).await?,
        };

        let gaps = pull_gaps(&detail);
        let threads_complete = detail.review_threads_complete;
        run.absorb_contributors(std::mem::take(&mut detail.contributors));
        let (reviews, files, commits, threads) = (
            count(&detail.reviews),
            count(&detail.files),
            count(&detail.commits),
            count(&detail.review_threads),
        );
        self.writer
            .write_pull_detail(&run.scope, run.tenant_id, repo_id, detail)
            .await?;
        run.tally(|s| {
            s.reviews_synced += reviews;
            s.pull_request_files_synced += files;
            s.pull_request_commits_synced += commits;
            s.review_threads_synced += threads;
        });

        for gap in &gaps {
            self.report_gap(ctx, number, gap, task.attempt);
        }
        if !threads_complete {
            tracing::warn!(
                pull = number,
                "the pull request keeps its unrefined mark: its review threads are \
                 short, so the next run comes back to it"
            );
            return Ok(());
        }
        self.mark_refined(Entity::PullRequest, &number.to_string())
            .await
    }

    async fn fetch_batched_pull_detail(
        &self,
        ctx: &WorkerContext,
        task: &ExtractionTask,
        number: i64,
    ) -> Result<Option<PullDetail>, DomainError> {
        let run = &self.run;
        let github = &self.github;
        let repo = run.repo_ref()?;
        let options = &run.options;
        if options.force == ForceMode::Full || task.attempt > 0 {
            return Ok(None);
        }
        let Some(batched) = self.take_batched_pull(ctx, number).await? else {
            return Ok(None);
        };
        let stored = self
            .pull_requests
            .find_record_by_number(&run.scope, repo.repo_id, number)
            .await?;
        let Some(stored) = stored.filter(|pull| pull.updated_at == batched.updated_at) else {
            return Ok(None);
        };
        let (reviews, contributors) = match batched.reviews {
            Some(reviews) => reviews,
            None => {
                github
                    .get_pull_request_reviews(repo, number, options)
                    .await?
            }
        };
        let files = github.get_pull_request_files(repo, number, options).await?;
        let commits = match batched.commits {
            Some(commits) => commits,
            None => {
                github
                    .get_pull_request_commits(repo, number, options)
                    .await?
            }
        };
        let (review_threads, review_threads_complete) = match batched.review_threads {
            Some(threads) => (threads, true),
            None => github.get_review_threads(repo, number, options).await?,
        };
        Ok(Some(PullDetail {
            pull_request: PullRequestRecord {
                lines_added: batched.lines_added,
                lines_removed: batched.lines_removed,
                comments_count: Some(batched.comments_count),
                ..stored
            },
            reviews,
            files,
            commits,
            review_threads,
            review_threads_complete,
            declared: batched.declared,
            contributors,
        }))
    }

    async fn take_batched_pull(
        &self,
        ctx: &WorkerContext,
        number: i64,
    ) -> Result<Option<PullBatchEntry>, DomainError> {
        let run = &self.run;
        let already_read = self.batched_pulls().remove(&number);
        if already_read.is_some() {
            return Ok(already_read);
        }
        let mut batch_size = self.pull_batch_size.lock().await;
        let read_while_waiting = self.batched_pulls().remove(&number);
        if read_while_waiting.is_some() || *batch_size == 0 {
            return Ok(read_while_waiting);
        }
        let numbers = self.next_batch_numbers(ctx, number, *batch_size);
        match self
            .github
            .get_pull_request_batch(run.repo_ref()?, &numbers, &run.options)
            .await
        {
            Ok(entries) => self.batched_pulls().extend(entries),
            Err(DomainError::Cancelled) => return Err(DomainError::Cancelled),
            Err(e) => {
                *batch_size /= 2;
                tracing::warn!(
                    session_id = %run.session_id,
                    repository = %format!("{}/{}", run.owner, run.name),
                    pulls = numbers.len(),
                    next_size = *batch_size,
                    error = %e.public_text(),
                    "a batched pull request read failed; reading this pull over REST"
                );
            }
        }
        Ok(self.batched_pulls().remove(&number))
    }

    fn batched_pulls(&self) -> MutexGuard<'_, HashMap<i64, PullBatchEntry>> {
        self.batched_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn next_batch_numbers(&self, ctx: &WorkerContext, number: i64, batch_size: usize) -> Vec<i64> {
        let batched = self.batched_pulls();
        let waiting = ctx.queue.next_pending_entity_ids(
            self.run.session_id,
            TaskKind::Refine(Entity::PullRequest),
            batch_size + batched.len(),
        );
        let mut numbers = vec![number];
        numbers.extend(
            waiting
                .iter()
                .filter_map(|id| id.parse::<i64>().ok())
                .filter(|waiting| !batched.contains_key(waiting))
                .take(batch_size - 1),
        );
        numbers
    }

    async fn fetch_pull_detail(&self, number: i64) -> Result<PullDetail, DomainError> {
        let github = &self.github;
        let repo = self.run.repo_ref()?;
        let options = &self.run.options;
        let (mut pull_request, declared) = github.get_pull_request(repo, number, options).await?;
        let (reviews, contributors) = github
            .get_pull_request_reviews(repo, number, options)
            .await?;
        let files = github.get_pull_request_files(repo, number, options).await?;
        if pull_request.lines_added == 0 {
            pull_request.lines_added = files.iter().map(|f| f.additions).sum();
        }
        if pull_request.lines_removed == 0 {
            pull_request.lines_removed = files.iter().map(|f| f.deletions).sum();
        }
        let commits = github
            .get_pull_request_commits(repo, number, options)
            .await?;
        let (review_threads, review_threads_complete) =
            github.get_review_threads(repo, number, options).await?;
        Ok(PullDetail {
            pull_request,
            reviews,
            files,
            commits,
            review_threads,
            review_threads_complete,
            declared,
            contributors,
        })
    }

    fn report_gap(&self, ctx: &WorkerContext, number: i64, gap: &CountGap, attempt: u32) {
        let previous_gap = self.run.note_gap(number, &gap.entity_type, gap.size());
        let gap = CountGap {
            repair_attempts: attempt,
            previous_gap,
            ..gap.clone()
        };
        match gap.outcome() {
            GapOutcome::Complete => {}
            GapOutcome::Repair => {
                tracing::debug!(
                    pull = number,
                    entity_type = %gap.entity_type,
                    expected = gap.expected,
                    stored = gap.stored,
                    attempt = attempt + 1,
                    "repairing a short pull request walk"
                );
                self.seed_attempt(
                    ctx,
                    TaskKind::Verify(Entity::PullRequest),
                    Some(number.to_string()),
                    TaskPriority::HIGH,
                    attempt + 1,
                );
            }
            GapOutcome::AcceptedDrift => {
                self.run.accept_drift(CountDrift {
                    entity_type: gap.entity_type.clone(),
                    pull_number: number,
                    expected: gap.expected,
                    stored: gap.stored,
                    passes: attempt,
                });
                tracing::warn!(
                    pull = number,
                    entity_type = %gap.entity_type,
                    expected = gap.expected,
                    stored = gap.stored,
                    passes = attempt,
                    "accepting a pull request count gap GitHub will not serve"
                );
            }
        }
    }

    async fn index_commits(&self, ctx: &WorkerContext) -> Result<(), DomainError> {
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let github = &self.github;
        if !options.scope.objects.commits {
            return Ok(());
        }
        let start = self
            .watermark
            .start_commit_sweep(&run.scope, repo_id, options.force.refetches_all())
            .await?;
        let mut stage_etags: BTreeMap<String, String> = BTreeMap::new();
        let mut swept: HashSet<String> = HashSet::new();

        let mut first_page = github.get_commits_page(repo, 1, options).await?;
        let head_sha = first_page.head_sha.clone();
        if !page_one_unchanged(&start.sweep, first_page.stage_etag.take(), &mut stage_etags) {
            let compared = match (start.last_head_sha.as_deref(), head_sha.as_deref()) {
                (Some(base), Some(head)) => {
                    self.walk_comparison(ctx, base, head, &mut swept).await?
                }
                _ => false,
            };
            if !compared {
                let last_page = first_page.swept_to_end;
                self.save_commit_listing(ctx, first_page, &mut swept)
                    .await?;
                if !last_page {
                    self.walk_commits(ctx, 2, &mut swept).await?;
                }
            }
        }
        self.walk_commit_comments(ctx, &mut swept).await?;

        if !ctx.cancel.is_cancelled() && self.moves_watermarks() {
            run.mark_commit_swept(CommitSweptEnd {
                swept: SweptEnd { stage_etags },
                head_sha,
            });
        }
        self.watermark
            .stage(&run.scope, run.tenant_id, repo_id, Family::Commits, None)
            .await?;
        Ok(())
    }

    async fn walk_commits(
        &self,
        ctx: &WorkerContext,
        from_page: u32,
        swept: &mut HashSet<String>,
    ) -> Result<(), DomainError> {
        let github = &self.github;
        let repo = self.run.repo_ref()?;
        let options = &self.run.options;
        let mut page = from_page;
        while !ctx.cancel.is_cancelled() {
            let listing = github.get_commits_page(repo, page, options).await?;
            let last_page = listing.swept_to_end;
            self.save_commit_listing(ctx, listing, swept).await?;
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(())
    }

    async fn walk_comparison(
        &self,
        ctx: &WorkerContext,
        base: &str,
        head: &str,
        swept: &mut HashSet<String>,
    ) -> Result<bool, DomainError> {
        let github = &self.github;
        let repo = self.run.repo_ref()?;
        let options = &self.run.options;
        let mut page = 1;
        while !ctx.cancel.is_cancelled() {
            let Some(listing) = github
                .get_comparison_page(repo, base, head, page, options)
                .await?
            else {
                return Ok(false);
            };
            let last_page = listing.swept_to_end;
            self.save_commit_listing(ctx, listing, swept).await?;
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(true)
    }

    async fn walk_commit_comments(
        &self,
        ctx: &WorkerContext,
        swept: &mut HashSet<String>,
    ) -> Result<(), DomainError> {
        let github = &self.github;
        let repo = self.run.repo_ref()?;
        let options = &self.run.options;
        let mut page = 1;
        while !ctx.cancel.is_cancelled() {
            let listing = github.get_commit_comments_page(repo, page, options).await?;
            let last_page = listing.swept_to_end;
            self.save_commit_listing(ctx, listing, swept).await?;
            if last_page {
                break;
            }
            page += 1;
        }
        Ok(())
    }

    async fn save_commit_listing(
        &self,
        ctx: &WorkerContext,
        mut listing: CommitListing,
        swept: &mut HashSet<String>,
    ) -> Result<(), DomainError> {
        let run = &self.run;
        let repo_id = run.repo_id()?;
        let with_ci = run.options.scope.collection.actions == CollectionMode::All;
        run.record_completeness(&listing.complete);
        listing
            .commits
            .retain(|commit| swept.insert(commit.sha.clone()));
        let candidates: Vec<RefinementCandidate> = listing
            .commits
            .iter()
            .map(|commit| RefinementCandidate {
                entity_id: commit.sha.clone(),
                inputs: commit_inputs(commit, with_ci),
                priority: TaskPriority::NORMAL,
            })
            .collect();
        run.absorb_contributors(std::mem::take(&mut listing.contributors));
        let (commits, comments) = (count(&listing.commits), count(&listing.commit_comments));
        self.writer
            .write_commit_listing(&run.scope, run.tenant_id, repo_id, listing)
            .await?;
        self.seed_refinements(ctx, Entity::Commit, candidates)
            .await?;
        run.tally(|s| {
            s.commits_synced += commits;
            s.commit_comments_synced += comments;
        });
        Ok(())
    }

    async fn refine_commit(&self, task: &ExtractionTask) -> Result<(), DomainError> {
        let run = &self.run;
        let github = &self.github;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let sha = task
            .entity_id
            .as_deref()
            .ok_or_else(|| DomainError::internal("commit task without a SHA"))?;
        let with_ci = options.scope.collection.actions == CollectionMode::All;

        let (commit, files) = github.get_commit(repo, sha, options).await?;
        let (mut statuses, mut check_runs) = (Vec::new(), Vec::new());
        if with_ci {
            statuses = github.get_commit_statuses(repo, sha, options).await?;
            check_runs = github.get_commit_check_runs(repo, sha, options).await?;
        }
        let detail = CommitDetail {
            commit,
            files,
            statuses,
            check_runs,
        };
        let (files, statuses, checks) = (
            count(&detail.files),
            count(&detail.statuses),
            count(&detail.check_runs),
        );
        self.writer
            .write_commit_detail(&run.scope, run.tenant_id, detail)
            .await?;
        run.tally(|s| {
            s.commit_files_synced += files;
            s.commit_statuses_synced += statuses;
            s.check_runs_synced += checks;
        });
        self.mark_refined(Entity::Commit, sha).await
    }

    async fn index_metadata(&self) -> Result<(), DomainError> {
        let run = &self.run;
        let github = &self.github;
        let repo = run.repo_ref()?;
        let options = &run.options;
        let objects = &options.scope.objects;
        let mut listing = MetadataListing::default();
        if objects.labels {
            listing.labels = github.get_labels(repo, options).await?;
            listing.complete.set(Listing::Labels, true);
        }
        if objects.milestones {
            listing.milestones = github.get_milestones(repo, options).await?;
            listing.complete.set(Listing::Milestones, true);
        }
        if objects.releases {
            listing.releases = github.get_releases(repo, options).await?;
            listing.complete.set(Listing::Releases, true);
        }
        if objects.branches {
            listing.branches = github.get_branches(repo, options).await?;
            listing.complete.set(Listing::Branches, true);
            listing.tags = github.get_tags(repo, options).await?;
            listing.complete.set(Listing::Tags, true);
        }
        run.record_completeness(&listing.complete);
        let (labels, milestones, releases, branches, tags) = (
            count(&listing.labels),
            count(&listing.milestones),
            count(&listing.releases),
            count(&listing.branches),
            count(&listing.tags),
        );
        self.writer
            .write_metadata_listing(&run.scope, run.tenant_id, listing)
            .await?;
        run.tally(|s| {
            s.labels_synced += labels;
            s.milestones_synced += milestones;
            s.releases_synced += releases;
            s.branches_synced += branches;
            s.tags_synced += tags;
        });
        Ok(())
    }

    async fn open_pull_heads(&self, mode: CollectionMode) -> Result<HashSet<String>, DomainError> {
        if mode != CollectionMode::Open {
            return Ok(HashSet::new());
        }
        let run = &self.run;
        let heads = self
            .pull_requests
            .open_head_shas(&run.scope, run.repo_id()?)
            .await?;
        Ok(heads.into_iter().collect())
    }

    async fn index_actions(&self, ctx: &WorkerContext) -> Result<(), DomainError> {
        let run = &self.run;
        let github = &self.github;
        let options = &run.options;
        if !options.scope.objects.github_actions {
            return Ok(());
        }
        let repo = run.repo_ref()?;
        let listing = ActionsListing {
            workflows: github.get_workflows(repo, options).await?,
            workflow_runs: github.get_newest_workflow_runs(repo, options).await?,
            deployments: github.get_deployments(repo, options).await?,
            artifacts: github.get_newest_artifacts(repo, options).await?,
        };

        let mode = options.scope.collection.actions;
        let open_heads = self.open_pull_heads(mode).await?;
        let candidates = listing
            .workflow_runs
            .iter()
            .filter(|workflow_run| {
                mode == CollectionMode::All || open_heads.contains(&workflow_run.head_sha)
            })
            .map(|workflow_run| RefinementCandidate {
                entity_id: workflow_run.id.to_string(),
                inputs: workflow_run_inputs(workflow_run),
                priority: TaskPriority::NORMAL,
            })
            .collect();
        self.seed_refinements(ctx, Entity::WorkflowRun, candidates)
            .await?;

        let (runs, deployments) = (count(&listing.workflow_runs), count(&listing.deployments));
        let artifacts = count(&listing.artifacts);
        self.writer
            .write_actions_listing(&run.scope, run.tenant_id, listing)
            .await?;
        run.tally(|s| {
            s.workflow_runs_synced += runs;
            s.deployments_synced += deployments;
            s.artifacts_synced += artifacts;
        });
        Ok(())
    }

    async fn refine_workflow_run(&self, task: &ExtractionTask) -> Result<(), DomainError> {
        let run = &self.run;
        let github = &self.github;
        let run_id = entity_number(task)?;
        let jobs = github
            .get_workflow_run_jobs(run.repo_ref()?, run_id, &run.options)
            .await?;
        let count = count(&jobs);
        self.writer
            .write_workflow_jobs(&run.scope, run.tenant_id, jobs)
            .await?;
        run.tally(|s| s.workflow_jobs_synced += count);
        self.mark_refined(Entity::WorkflowRun, &run_id.to_string())
            .await
    }
}

#[async_trait]
impl Worker for MirrorWorker {
    fn handles(&self, _kind: TaskKind) -> bool {
        true
    }

    async fn execute(&self, ctx: &WorkerContext, task: &ExtractionTask) -> Result<(), DomainError> {
        match task.kind {
            TaskKind::Discover => self.discover(ctx).await,
            TaskKind::Index(Family::Issues) => self.index_issues(ctx).await,
            TaskKind::Index(Family::PullRequests) => self.index_pull_requests(ctx).await,
            TaskKind::Index(Family::Commits) => self.index_commits(ctx).await,
            TaskKind::Index(Family::Metadata) => self.index_metadata().await,
            TaskKind::Index(Family::Actions) => self.index_actions(ctx).await,
            TaskKind::Refine(entity) | TaskKind::Verify(entity) => {
                let refined = match entity {
                    Entity::Issue => self.refine_issue(task).await,
                    Entity::PullRequest => self.refine_pull_request(ctx, task).await,
                    Entity::Commit => self.refine_commit(task).await,
                    Entity::WorkflowRun => self.refine_workflow_run(task).await,
                };
                match refined {
                    Err(DomainError::NotFound) => {
                        tracing::info!(
                            entity = ?entity,
                            id = task.entity_id.as_deref().unwrap_or_default(),
                            "GitHub no longer has this entity; skipping its refinement"
                        );
                        Ok(())
                    }
                    other => other,
                }
            }
        }
    }
}

struct RefinementCandidate {
    entity_id: String,
    inputs: GateInputs,
    priority: TaskPriority,
}

fn issue_inputs(issue: &IssueRecord) -> GateInputs {
    GateInputs {
        fingerprint: change_gate::fingerprint(vec![
            ("updated_at", issue.updated_at.clone()),
            ("state", issue.state.clone()),
            ("closed_at", issue.closed_at.clone().unwrap_or_default()),
            ("labels", issue.labels_json.clone().unwrap_or_default()),
            (
                "assignees",
                issue.assignees_json.clone().unwrap_or_default(),
            ),
            ("locked", issue.locked.unwrap_or(false).to_string()),
        ]),
        child_counts_hash: change_gate::child_counts_hash(&[("comments", issue.comments_count)]),
        updated_at: Some(issue.updated_at.clone()),
        node_id: issue.node_id.clone(),
        terminal: issue.state != "open",
    }
}

fn pull_inputs(pull: &PullRequestRecord) -> GateInputs {
    GateInputs {
        fingerprint: change_gate::fingerprint(vec![
            ("updated_at", pull.updated_at.clone()),
            ("state", pull.state.clone()),
            ("draft", pull.draft.to_string()),
            ("merged", pull.merged.to_string()),
            ("merged_at", pull.merged_at.clone().unwrap_or_default()),
            ("closed_at", pull.closed_at.clone().unwrap_or_default()),
            ("head_sha", pull.head_sha.clone().unwrap_or_default()),
            ("base_sha", pull.base_sha.clone().unwrap_or_default()),
            ("labels", pull.labels_json.clone().unwrap_or_default()),
            ("assignees", pull.assignees_json.clone().unwrap_or_default()),
            (
                "reviewers",
                pull.requested_reviewers_json.clone().unwrap_or_default(),
            ),
        ]),
        child_counts_hash: change_gate::child_counts_hash(&[("comments", pull.comments_count)]),
        updated_at: Some(pull.updated_at.clone()),
        node_id: pull.node_id.clone(),
        terminal: pull.state != "open",
    }
}

fn commit_inputs(commit: &CommitRecord, with_ci: bool) -> GateInputs {
    GateInputs {
        fingerprint: change_gate::fingerprint(vec![("sha", commit.sha.clone())]),
        child_counts_hash: None,
        updated_at: commit.committed_at.clone(),
        node_id: None,
        terminal: !with_ci,
    }
}

fn workflow_run_inputs(run: &WorkflowRunRecord) -> GateInputs {
    GateInputs {
        fingerprint: change_gate::fingerprint(vec![
            ("updated_at", run.updated_at.clone()),
            ("status", run.status.clone().unwrap_or_default()),
            ("conclusion", run.conclusion.clone().unwrap_or_default()),
            ("run_attempt", run.run_attempt.to_string()),
            ("head_sha", run.head_sha.clone()),
        ]),
        child_counts_hash: None,
        updated_at: Some(run.updated_at.clone()),
        node_id: None,
        terminal: run.conclusion.is_some(),
    }
}
/// A number-keyed task's `entity_id`, parsed.
fn entity_number(task: &ExtractionTask) -> Result<i64, DomainError> {
    task.entity_id
        .as_deref()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| {
            DomainError::internal(format!(
                "{} task without a numeric entity id: {:?}",
                task.kind, task.entity_id
            ))
        })
}

fn pull_candidates(
    pulls: &[PullRequestRecord],
    updated_after: Option<DateTime<Utc>>,
) -> Vec<RefinementCandidate> {
    pulls
        .iter()
        .filter(|pull| !is_stale(Some(&pull.updated_at), updated_after))
        .map(|pull| RefinementCandidate {
            entity_id: pull.number.to_string(),
            inputs: pull_inputs(pull),
            priority: if pull.state == "open" {
                TaskPriority::OPEN_PR
            } else {
                TaskPriority::CLOSED_PR
            },
        })
        .collect()
}

fn page_one_unchanged(
    start: &SweepStart,
    stage_etag: Option<(String, String)>,
    stage_etags: &mut BTreeMap<String, String>,
) -> bool {
    let Some((list, etag)) = stage_etag else {
        return false;
    };
    let unchanged = start.stage_etags.get(&list) == Some(&etag);
    stage_etags.entry(list).or_insert(etag);
    unchanged
}

fn count<T>(items: &[T]) -> u64 {
    u64::try_from(items.len()).unwrap_or(u64::MAX)
}
