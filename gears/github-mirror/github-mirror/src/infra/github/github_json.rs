use std::collections::hash_map::Entry;

use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommentRecord, CommitCommentRecord,
    CommitFileRecord, CommitRecord, CommitStatusRecord, ContributorRecord, DeploymentRecord,
    IssueEventRecord, IssueReactionRecord, IssueRecord, IssueTimelineEventRecord, LabelRecord,
    MilestoneRecord, PullRequestCommitRecord, PullRequestFileRecord, PullRequestRecord,
    ReleaseRecord, RepoRecord, ReviewCommentRecord, ReviewRecord, ReviewThreadRecord, TagRecord,
    WorkflowJobRecord, WorkflowRecord, WorkflowRunRecord,
};
use crate::domain::scope::InlineCommentSnippets;

#[derive(Debug, Deserialize)]
pub(super) struct GhOwner {
    pub(super) login: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhRepository {
    pub(super) clone_url: Option<String>,
    pub(super) id: i64,
    #[serde(default)]
    pub(super) node_id: Option<String>,
    pub(super) name: String,
    pub(super) full_name: String,
    pub(super) owner: GhOwner,
    pub(super) default_branch: String,
    pub(super) private: bool,
    pub(super) pushed_at: Option<String>,
    pub(super) stargazers_count: i64,
    pub(super) forks_count: i64,
    pub(super) description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhIssue {
    pub(super) id: i64,
    #[serde(default)]
    pub(super) node_id: Option<String>,
    pub(super) number: i64,
    pub(super) title: String,
    pub(super) body: Option<String>,
    pub(super) state: String,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    #[serde(default)]
    pub(super) assignees: Vec<GhActor>,
    #[serde(default)]
    pub(super) labels: Vec<GhLabelRef>,
    #[serde(default)]
    pub(super) comments: Option<i64>,
    #[serde(default)]
    pub(super) locked: Option<bool>,
    #[serde(default)]
    pub(super) pull_request: Option<serde::de::IgnoredAny>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) closed_at: Option<String>,
    pub(super) html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhIssueReaction {
    pub(super) id: i64,
    pub(super) content: String,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    pub(super) created_at: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCheckSuiteRef {
    pub(super) id: i64,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCheckApp {
    pub(super) slug: Option<String>,
    pub(super) name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCheckOutput {
    pub(super) title: Option<String>,
    pub(super) summary: Option<String>,
    #[serde(default)]
    pub(super) annotations_count: i64,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCheckRun {
    pub(super) id: i64,
    pub(super) head_sha: String,
    pub(super) name: String,
    pub(super) status: Option<String>,
    pub(super) conclusion: Option<String>,
    pub(super) started_at: Option<String>,
    pub(super) completed_at: Option<String>,
    pub(super) html_url: Option<String>,
    pub(super) details_url: Option<String>,
    pub(super) check_suite: Option<GhCheckSuiteRef>,
    pub(super) app: Option<GhCheckApp>,
    pub(super) output: Option<GhCheckOutput>,
}

/// `GET .../commits/{sha}/check-runs` wraps the list in an object, the way
/// the workflow-run and job listings do.
#[derive(Debug, Deserialize)]
pub(super) struct GhCheckRunsPage {
    pub(super) check_runs: Vec<GhCheckRun>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhRef {
    pub(super) sha: Option<String>,
    /// Branch name; GitHub calls it `ref`, which is a Rust keyword.
    #[serde(rename = "ref")]
    pub(super) ref_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhPullRequest {
    pub(super) id: i64,
    #[serde(default)]
    pub(super) node_id: Option<String>,
    pub(super) number: i64,
    pub(super) title: String,
    pub(super) body: Option<String>,
    pub(super) state: String,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    #[serde(default)]
    pub(super) assignees: Vec<GhActor>,
    #[serde(default)]
    pub(super) requested_reviewers: Vec<GhActor>,
    #[serde(default)]
    pub(super) labels: Vec<GhLabelRef>,
    #[serde(default)]
    pub(super) comments: Option<i64>,
    #[serde(default)]
    pub(super) locked: Option<bool>,

    /// Present on the per-pull response, absent from the listing; when the
    /// payload carries them the record needs no file walk to be accurate.
    #[serde(default)]
    pub(super) additions: Option<i64>,
    #[serde(default)]
    pub(super) deletions: Option<i64>,
    #[serde(default)]
    pub(super) commits: Option<i64>,
    #[serde(default)]
    pub(super) changed_files: Option<i64>,
    #[serde(default)]
    pub(super) review_comments: Option<i64>,
    pub(super) draft: Option<bool>,
    pub(super) merged_at: Option<String>,
    pub(super) head: Option<GhRef>,
    pub(super) base: Option<GhRef>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) closed_at: Option<String>,
    pub(super) html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCommitPerson {
    pub(super) date: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCommitDetails {
    pub(super) message: String,
    pub(super) author: Option<GhCommitPerson>,
    pub(super) committer: Option<GhCommitPerson>,
}

pub(super) fn actor_or_none<'de, D>(deserializer: D) -> Result<Option<GhActor>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(actor) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if !actor.get("login").is_some_and(serde_json::Value::is_string) {
        tracing::warn!(%actor, "GitHub sent an actor without a login; recorded as no actor");
        return Ok(None);
    }
    GhActor::deserialize(actor)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Deserialize)]
pub(super) struct GhActor {
    /// Every real GitHub user object carries one; kept optional so a
    /// stripped-down or anonymous actor still yields its login.
    #[serde(default)]
    pub(super) id: Option<i64>,
    pub(super) login: String,
    #[serde(default)]
    pub(super) node_id: Option<String>,
    #[serde(rename = "type", default)]
    pub(super) user_type: Option<String>,
    #[serde(default)]
    pub(super) avatar_url: Option<String>,
    #[serde(default)]
    pub(super) html_url: Option<String>,
    #[serde(default)]
    pub(super) site_admin: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhComment {
    pub(super) id: i64,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    pub(super) body: Option<String>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) html_url: Option<String>,
    pub(super) issue_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhReviewComment {
    pub(super) id: i64,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    pub(super) body: Option<String>,
    pub(super) path: Option<String>,
    pub(super) diff_hunk: Option<String>,
    pub(super) in_reply_to_id: Option<i64>,
    pub(super) commit_id: Option<String>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) html_url: Option<String>,
    pub(super) pull_request_url: Option<String>,
    /// Absent once GitHub considers the commented-on line outdated.
    pub(super) position: Option<i64>,
    pub(super) original_position: Option<i64>,
    /// GitHub's current diff anchors: the line and side a comment sits on,
    /// plus the start of a multi-line selection. `position` above is the
    /// deprecated single-line form GitHub still sends.
    #[serde(default)]
    pub(super) line: Option<i64>,
    #[serde(default)]
    pub(super) original_line: Option<i64>,
    #[serde(default)]
    pub(super) start_line: Option<i64>,
    #[serde(default)]
    pub(super) original_start_line: Option<i64>,
    #[serde(default)]
    pub(super) side: Option<String>,
    #[serde(default)]
    pub(super) start_side: Option<String>,
    #[serde(default)]
    pub(super) subject_type: Option<String>,
    /// The review this inline comment belongs to; clients group comments
    /// under their review by it.
    #[serde(default)]
    pub(super) pull_request_review_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhLabel {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) color: String,
    #[serde(default, rename = "default")]
    pub(super) is_default: bool,
    pub(super) description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhMilestone {
    pub(super) id: i64,
    pub(super) number: i64,
    pub(super) title: String,
    pub(super) state: String,
    pub(super) description: Option<String>,
    pub(super) open_issues: i64,
    pub(super) closed_issues: i64,
    pub(super) due_on: Option<String>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) closed_at: Option<String>,
    pub(super) html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhRelease {
    pub(super) id: i64,
    pub(super) tag_name: String,
    pub(super) name: Option<String>,
    pub(super) draft: bool,
    pub(super) prerelease: bool,
    pub(super) body: Option<String>,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) author: Option<GhActor>,
    pub(super) created_at: String,
    pub(super) published_at: Option<String>,
    pub(super) html_url: Option<String>,
    #[serde(default)]
    pub(super) assets: Vec<GhReleaseAsset>,
}

/// A label as it appears embedded in an issue or pull-request payload.
///
/// Stored whole rather than by name: names are renameable, the id is not, and
/// the colour is what a client paints the chip with.
#[derive(Debug, serde::Serialize, Deserialize)]
pub(super) struct GhLabelRef {
    #[serde(default)]
    pub(super) id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) node_id: Option<String>,
    pub(super) name: String,
    #[serde(default)]
    pub(super) color: Option<String>,
    #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
    pub(super) is_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
}

/// The slice of a release asset the mirror keeps: enough to name it and
/// download it.
#[derive(Debug, serde::Serialize, Deserialize)]
pub(super) struct GhReleaseAsset {
    pub(super) name: String,
    pub(super) browser_download_url: Option<String>,
    pub(super) size: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhBranchCommit {
    pub(super) sha: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhBranch {
    pub(super) name: String,
    pub(super) commit: GhBranchCommit,
    #[serde(default)]
    pub(super) protected: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhWorkflowRun {
    pub(super) id: i64,
    pub(super) workflow_id: i64,
    pub(super) run_number: i64,
    pub(super) run_attempt: Option<i64>,
    pub(super) name: Option<String>,
    pub(super) event: String,
    pub(super) status: Option<String>,
    pub(super) conclusion: Option<String>,
    pub(super) head_branch: Option<String>,
    pub(super) head_sha: String,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) actor: Option<GhActor>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) html_url: Option<String>,
}

/// `GET .../actions/runs` wraps the list in an object instead of returning a
/// bare array like every other list endpoint.
#[derive(Debug, Deserialize)]
pub(super) struct GhWorkflowRunsPage {
    pub(super) workflow_runs: Vec<GhWorkflowRun>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhArtifactWorkflowRun {
    pub(super) id: Option<i64>,
    pub(super) head_branch: Option<String>,
    pub(super) head_sha: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhArtifact {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) size_in_bytes: i64,
    pub(super) expired: bool,
    pub(super) created_at: Option<String>,
    pub(super) updated_at: Option<String>,
    pub(super) expires_at: Option<String>,
    pub(super) workflow_run: Option<GhArtifactWorkflowRun>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhArtifactsPage {
    pub(super) artifacts: Vec<GhArtifact>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhWorkflow {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) path: String,
    pub(super) state: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhWorkflowsPage {
    pub(super) workflows: Vec<GhWorkflow>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhPullFile {
    pub(super) filename: String,
    /// The file's unified diff; GitHub omits it for very large diffs.
    #[serde(default)]
    pub(super) patch: Option<String>,
    pub(super) status: String,
    pub(super) additions: i64,
    pub(super) deletions: i64,
    pub(super) changes: i64,
    pub(super) previous_filename: Option<String>,
    pub(super) sha: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhTag {
    pub(super) name: String,
    pub(super) commit: GhBranchCommit,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCommitStats {
    pub(super) additions: i64,
    pub(super) deletions: i64,
}

/// `GET /repos/{owner}/{name}/commits/{sha}`: the listing entry's fields plus
/// the stats and changed files only the detail endpoint carries.
#[derive(Debug, Deserialize)]
pub(super) struct GhCommitDetail {
    #[serde(flatten)]
    pub(super) base: GhCommit,
    pub(super) stats: Option<GhCommitStats>,
    #[serde(default)]
    pub(super) files: Vec<GhPullFile>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCommitComment {
    pub(super) id: i64,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    pub(super) commit_id: String,
    pub(super) path: Option<String>,
    pub(super) position: Option<i64>,
    pub(super) body: Option<String>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhEventLabel {
    pub(super) name: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhEventMilestone {
    pub(super) title: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhIssueEventIssue {
    pub(super) number: i64,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhIssueEvent {
    pub(super) id: i64,
    pub(super) event: String,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) actor: Option<GhActor>,
    #[serde(default)]
    pub(super) label: Option<GhEventLabel>,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) assignee: Option<GhActor>,
    #[serde(default)]
    pub(super) milestone: Option<GhEventMilestone>,
    pub(super) commit_id: Option<String>,
    pub(super) created_at: String,
    #[serde(default)]
    pub(super) issue: Option<GhIssueEventIssue>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhDeployment {
    pub(super) id: i64,
    #[serde(rename = "ref")]
    pub(super) git_ref: String,
    pub(super) sha: String,
    pub(super) environment: String,
    pub(super) task: String,
    pub(super) description: Option<String>,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) creator: Option<GhActor>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCommitStatus {
    pub(super) id: i64,
    pub(super) state: String,
    pub(super) context: String,
    pub(super) description: Option<String>,
    pub(super) target_url: Option<String>,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) creator: Option<GhActor>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhWorkflowJob {
    pub(super) id: i64,
    pub(super) run_id: i64,
    pub(super) run_attempt: Option<i64>,
    pub(super) name: String,
    pub(super) status: Option<String>,
    pub(super) conclusion: Option<String>,
    pub(super) head_sha: String,
    pub(super) runner_name: Option<String>,
    pub(super) started_at: Option<String>,
    pub(super) completed_at: Option<String>,
    pub(super) html_url: Option<String>,
    #[serde(default)]
    pub(super) steps: Option<serde_json::Value>,
}

/// `GET .../actions/runs/{id}/jobs` wraps the list in an object, the way
/// the workflow-run listing does.
#[derive(Debug, Deserialize)]
pub(super) struct GhWorkflowJobsPage {
    pub(super) jobs: Vec<GhWorkflowJob>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhReview {
    pub(super) id: i64,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) user: Option<GhActor>,
    pub(super) state: String,
    pub(super) body: Option<String>,
    pub(super) commit_id: Option<String>,
    pub(super) submitted_at: Option<String>,
    pub(super) html_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhComparison {
    pub(super) status: String,
    pub(super) total_commits: usize,
    pub(super) commits: Vec<GhCommit>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GhCommit {
    pub(super) sha: String,
    pub(super) commit: GhCommitDetails,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) author: Option<GhActor>,
    #[serde(default, deserialize_with = "actor_or_none")]
    pub(super) committer: Option<GhActor>,
    pub(super) html_url: Option<String>,
}

pub(super) fn repository_record(r: GhRepository) -> RepoRecord {
    RepoRecord {
        id: r.id,
        node_id: r.node_id,
        owner: r.owner.login,
        name: r.name,
        full_name: r.full_name,
        default_branch: r.default_branch,
        private: r.private,
        pushed_at: r.pushed_at,
        stars: r.stargazers_count,
        forks: r.forks_count,
        description: r.description,
        clone_url: r.clone_url,
    }
}

pub(super) fn issue_record(repo_id: i64, i: GhIssue) -> IssueRecord {
    let assignees_json = actors_json(&i.assignees);
    let labels_json = labels_json(&i.labels);
    IssueRecord {
        id: i.id,
        node_id: i.node_id,
        repo_id,
        number: i.number,
        title: i.title,
        body: i.body,
        state: i.state,
        is_pull_request: i.pull_request.is_some(),
        created_at: i.created_at,
        updated_at: i.updated_at,
        closed_at: i.closed_at,
        html_url: i.html_url,
        author_login: i.user.as_ref().map(|u| u.login.clone()),
        author_json: actor_json(i.user.as_ref()),
        assignees_json,
        labels_json,
        comments_count: i.comments,
        locked: i.locked,
    }
}

pub(super) fn pull_request_record(repo_id: i64, p: GhPullRequest) -> PullRequestRecord {
    let head = p.head;
    let base = p.base;
    let assignees_json = actors_json(&p.assignees);
    let labels_json = labels_json(&p.labels);
    let requested_reviewers_json = actors_json(&p.requested_reviewers);

    PullRequestRecord {
        id: p.id,
        node_id: p.node_id,
        repo_id,
        number: p.number,
        title: p.title,
        body: p.body,
        state: p.state,
        draft: p.draft.unwrap_or(false),
        merged: p.merged_at.is_some(),
        head_sha: head.as_ref().and_then(|r| r.sha.clone()),
        base_sha: base.as_ref().and_then(|r| r.sha.clone()),
        lines_added: p.additions.unwrap_or(0),
        lines_removed: p.deletions.unwrap_or(0),
        created_at: p.created_at,
        updated_at: p.updated_at,
        closed_at: p.closed_at,
        merged_at: p.merged_at,
        html_url: p.html_url,
        head_ref: head.and_then(|r| r.ref_name),
        base_ref: base.and_then(|r| r.ref_name),
        author_login: p.user.as_ref().map(|u| u.login.clone()),
        author_json: actor_json(p.user.as_ref()),
        assignees_json,
        labels_json,
        comments_count: p.comments,
        locked: p.locked,
        requested_reviewers_json,
    }
}

/// The trailing number of an `.../issues/11` or `.../pulls/13` URL.
///
/// `None` when the URL is absent or does not end in a number: the row's
/// parent is then unknown, and storing it under number 0 would file it
/// against an issue that cannot exist.
pub(super) fn issue_number_from_url(issue_url: Option<&str>) -> Option<i64> {
    issue_url
        .and_then(|u| u.rsplit('/').next())
        .and_then(|n| n.parse().ok())
}

pub(super) fn comment_record(repo_id: i64, c: GhComment) -> Option<CommentRecord> {
    let Some(issue_number) = issue_number_from_url(c.issue_url.as_deref()) else {
        tracing::warn!(
            comment_id = c.id,
            issue_url = ?c.issue_url,
            "issue comment has no resolvable issue number; skipping"
        );
        return None;
    };
    Some(CommentRecord {
        id: c.id,
        repo_id,
        issue_number,
        author_login: c.user.map(|u| u.login),
        body: c.body,
        created_at: c.created_at,
        updated_at: c.updated_at,
        html_url: c.html_url,
    })
}

pub(super) fn review_comment_record(
    repo_id: i64,
    c: GhReviewComment,
    snippets: InlineCommentSnippets,
) -> Option<ReviewCommentRecord> {
    let Some(pull_number) = issue_number_from_url(c.pull_request_url.as_deref()) else {
        tracing::warn!(
            comment_id = c.id,
            pull_request_url = ?c.pull_request_url,
            "review comment has no resolvable pull number; skipping"
        );
        return None;
    };
    let (snippet_before, snippet_after) = snippets.cut(c.diff_hunk.as_deref());
    Some(ReviewCommentRecord {
        id: c.id,
        repo_id,
        pull_number,
        author_login: c.user.map(|u| u.login),
        body: c.body,
        path: c.path,
        diff_hunk: c.diff_hunk,
        in_reply_to_id: c.in_reply_to_id,
        commit_id: c.commit_id,
        created_at: c.created_at,
        updated_at: c.updated_at,
        html_url: c.html_url,
        position: c.position,
        original_position: c.original_position,
        line: c.line,
        original_line: c.original_line,
        start_line: c.start_line,
        original_start_line: c.original_start_line,
        side: c.side,
        start_side: c.start_side,
        subject_type: c.subject_type,
        pull_request_review_id: c.pull_request_review_id,
        snippet_before,
        snippet_after,
    })
}

pub(super) fn label_record(repo_id: i64, l: GhLabel) -> LabelRecord {
    LabelRecord {
        id: l.id,
        repo_id,
        name: l.name,
        color: l.color,
        is_default: l.is_default,
        description: l.description,
    }
}

pub(super) fn milestone_record(repo_id: i64, m: GhMilestone) -> MilestoneRecord {
    MilestoneRecord {
        id: m.id,
        repo_id,
        number: m.number,
        title: m.title,
        state: m.state,
        description: m.description,
        open_issues: m.open_issues,
        closed_issues: m.closed_issues,
        due_on: m.due_on,
        created_at: m.created_at,
        updated_at: m.updated_at,
        closed_at: m.closed_at,
        html_url: m.html_url,
    }
}

pub(super) fn release_record(repo_id: i64, r: GhRelease) -> ReleaseRecord {
    // Kept as the raw asset slice, serialized: the mirror's job is to hand
    // the download URLs back out, not to model asset lifecycles.
    let assets_json = if r.assets.is_empty() {
        None
    } else {
        serde_json::to_string(&r.assets).ok()
    };
    ReleaseRecord {
        id: r.id,
        repo_id,
        tag_name: r.tag_name,
        name: r.name,
        draft: r.draft,
        prerelease: r.prerelease,
        body: r.body,
        author_login: r.author.map(|a| a.login),
        created_at: r.created_at,
        published_at: r.published_at,
        html_url: r.html_url,
        assets_json,
    }
}

pub(super) fn branch_record(repo_id: i64, b: GhBranch) -> BranchRecord {
    BranchRecord {
        repo_id,
        name: b.name,
        commit_sha: b.commit.sha,
        protected: b.protected,
    }
}

/// PRD 5.2's derivation, split the way the fetch is: each family harvests the
/// people out of the entities it downloaded, and `fetch_repository` folds the
/// three together. No `/contributors` request, which PRD 5.2 forbids.
pub(super) fn derive_issue_people(
    repo_id: i64,
    issues: &[GhIssue],
    comments: &[GhComment],
) -> DerivedContributors {
    let mut people = DerivedContributors::default();
    for issue in issues {
        people.track(
            repo_id,
            issue.user.as_ref(),
            roles::AUTHOR,
            Some(&issue.created_at),
        );
        for assignee in &issue.assignees {
            people.track(
                repo_id,
                Some(assignee),
                roles::ASSIGNEE,
                Some(&issue.created_at),
            );
        }
    }
    for comment in comments {
        people.track(
            repo_id,
            comment.user.as_ref(),
            roles::COMMENTER,
            Some(&comment.created_at),
        );
    }
    people
}

/// The pull-request half: authors, assignees, requested reviewers, and the
/// people who left inline comments. Reviewers who actually submitted a review
/// join from `fetch_pull_details`.
pub(super) fn derive_pull_people(
    repo_id: i64,
    pulls: &[GhPullRequest],
    review_comments: &[GhReviewComment],
) -> DerivedContributors {
    let mut people = DerivedContributors::default();
    for pull in pulls {
        people.track(
            repo_id,
            pull.user.as_ref(),
            roles::AUTHOR,
            Some(&pull.created_at),
        );
        for assignee in &pull.assignees {
            people.track(
                repo_id,
                Some(assignee),
                roles::ASSIGNEE,
                Some(&pull.created_at),
            );
        }
        for reviewer in &pull.requested_reviewers {
            people.track(
                repo_id,
                Some(reviewer),
                roles::REVIEWER,
                Some(&pull.created_at),
            );
        }
    }
    for comment in review_comments {
        people.track(
            repo_id,
            comment.user.as_ref(),
            roles::COMMENTER,
            Some(&comment.created_at),
        );
    }
    people
}

/// The commit half: the GitHub accounts behind `author` and `committer`, plus
/// commit commenters.
pub(super) fn derive_commit_people(
    repo_id: i64,
    commits: &[GhCommit],
    commit_comments: &[GhCommitComment],
) -> DerivedContributors {
    let mut people = DerivedContributors::default();
    for commit in commits {
        people.track(
            repo_id,
            commit.author.as_ref(),
            roles::AUTHOR,
            commit
                .commit
                .author
                .as_ref()
                .and_then(|p| p.date.as_deref()),
        );
        people.track(
            repo_id,
            commit.committer.as_ref(),
            roles::COMMITTER,
            commit
                .commit
                .committer
                .as_ref()
                .and_then(|p| p.date.as_deref()),
        );
    }
    for comment in commit_comments {
        people.track(
            repo_id,
            comment.user.as_ref(),
            roles::COMMENTER,
            Some(&comment.created_at),
        );
    }
    people
}

/// The capacities a person can be seen in. PRD 5.2 wants contributors
/// derived from the entities themselves, and the entity a user object came
/// out of is what names their role.
pub(super) mod roles {
    pub const AUTHOR: &str = "author";
    pub const ASSIGNEE: &str = "assignee";
    pub const REVIEWER: &str = "reviewer";
    pub const COMMENTER: &str = "commenter";
    pub const COMMITTER: &str = "committer";
}

/// Contributors assembled from the user objects embedded in data the sync
/// already fetched — no `/contributors` request, which PRD 5.2 forbids.
///
/// Keyed by GitHub user id; an actor without one (anonymous or stripped) is
/// skipped, since the mirrored row is keyed by that id.
#[derive(Default)]
pub(super) struct DerivedContributors {
    by_user: std::collections::HashMap<i64, ContributorRecord>,
}

impl DerivedContributors {
    /// Track one sighting: the person, the capacity, and when it happened.
    ///
    /// `at` is GitHub's own RFC3339 text; it is parsed here so the stored
    /// window is a real instant. An unparseable stamp is ignored rather than
    /// dropping the sighting.
    pub(super) fn track(
        &mut self,
        repo_id: i64,
        actor: Option<&GhActor>,
        role: &str,
        at: Option<&str>,
    ) {
        let Some(actor) = actor else { return };
        let Some(user_id) = actor.id else { return };
        let at = at.and_then(parse_github_timestamp);
        let sighting = ContributorRecord {
            repo_id,
            user_id,
            login: Some(actor.login.clone()),
            account_type: actor.user_type.clone().unwrap_or_else(|| "User".to_owned()),
            avatar_url: actor.avatar_url.clone(),
            html_url: actor.html_url.clone(),
            roles: vec![role.to_owned()],
            first_seen_at: at,
            last_seen_at: at,
        };
        match self.by_user.entry(user_id) {
            Entry::Vacant(slot) => {
                slot.insert(sighting);
            }
            Entry::Occupied(mut slot) => slot.get_mut().absorb(sighting),
        }
    }

    /// Stable output: by user id, each record's roles sorted.
    pub(super) fn into_records(self) -> Vec<ContributorRecord> {
        let mut records: Vec<ContributorRecord> = self.by_user.into_values().collect();
        records.sort_by_key(|r| r.user_id);
        records
    }
}

/// A person as the mirror stores them inside an issue or pull row: the login
/// a client renders, plus the id it takes to join `gm_contributors`, since a
/// login can be renamed and later reused by someone else.
#[derive(Debug, serde::Serialize)]
pub(super) struct StoredActor<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    login: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<&'a str>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    user_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    html_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site_admin: Option<bool>,
}

impl<'a> StoredActor<'a> {
    fn of(actor: &'a GhActor) -> Self {
        Self {
            id: actor.id,
            login: actor.login.as_str(),
            node_id: actor.node_id.as_deref(),
            user_type: actor.user_type.as_deref(),
            avatar_url: actor.avatar_url.as_deref(),
            html_url: actor.html_url.as_deref(),
            site_admin: actor.site_admin,
        }
    }
}

/// One actor as the stored JSON object, for the author of an issue or pull.
pub(super) fn actor_json(actor: Option<&GhActor>) -> Option<String> {
    actor.and_then(|a| serde_json::to_string(&StoredActor::of(a)).ok())
}

/// A list of actors as a JSON array, or `None` when the list is empty — the
/// column stays `NULL` rather than holding `[]`.
pub(super) fn actors_json(actors: &[GhActor]) -> Option<String> {
    if actors.is_empty() {
        return None;
    }
    let stored: Vec<StoredActor<'_>> = actors.iter().map(StoredActor::of).collect();
    serde_json::to_string(&stored).ok()
}

/// Labels as a JSON array, on the same terms as [`actors_json`].
pub(super) fn labels_json(labels: &[GhLabelRef]) -> Option<String> {
    if labels.is_empty() {
        return None;
    }
    serde_json::to_string(labels).ok()
}

/// GitHub's RFC3339 text as an instant; `None` when it does not parse.
pub(super) fn parse_github_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|stamp| stamp.with_timezone(&Utc))
}

pub(super) fn workflow_run_record(repo_id: i64, w: GhWorkflowRun) -> WorkflowRunRecord {
    WorkflowRunRecord {
        id: w.id,
        repo_id,
        workflow_id: w.workflow_id,
        run_number: w.run_number,
        run_attempt: w.run_attempt.unwrap_or(1),
        name: w.name,
        event: w.event,
        status: w.status,
        conclusion: w.conclusion,
        head_branch: w.head_branch,
        head_sha: w.head_sha,
        created_at: w.created_at,
        updated_at: w.updated_at,
        html_url: w.html_url,
        actor_login: w.actor.map(|a| a.login),
    }
}

pub(super) fn workflow_record(repo_id: i64, w: GhWorkflow) -> WorkflowRecord {
    WorkflowRecord {
        id: w.id,
        repo_id,
        name: w.name,
        path: w.path,
        state: w.state,
    }
}

pub(super) fn artifact_record(repo_id: i64, a: GhArtifact) -> ArtifactRecord {
    let (workflow_run_id, head_branch, head_sha) = a
        .workflow_run
        .map_or((None, None, None), |r| (r.id, r.head_branch, r.head_sha));
    ArtifactRecord {
        id: a.id,
        repo_id,
        name: a.name,
        size_in_bytes: a.size_in_bytes,
        expired: a.expired,
        workflow_run_id,
        head_branch,
        head_sha,
        created_at: a.created_at,
        updated_at: a.updated_at,
        expires_at: a.expires_at,
    }
}

pub(super) fn pull_request_file_record(
    repo_id: i64,
    pull_number: i64,
    f: GhPullFile,
) -> PullRequestFileRecord {
    PullRequestFileRecord {
        repo_id,
        pull_number,
        filename: f.filename,
        status: f.status,
        additions: f.additions,
        deletions: f.deletions,
        changes: f.changes,
        previous_filename: f.previous_filename,
        sha: f.sha,
        patch: f.patch,
    }
}

pub(super) fn tag_record(repo_id: i64, t: GhTag) -> TagRecord {
    TagRecord {
        repo_id,
        name: t.name,
        commit_sha: t.commit.sha,
    }
}

pub(super) fn commit_file_record(
    repo_id: i64,
    commit_sha: &str,
    f: GhPullFile,
) -> CommitFileRecord {
    CommitFileRecord {
        repo_id,
        commit_sha: commit_sha.to_owned(),
        filename: f.filename,
        status: f.status,
        additions: f.additions,
        deletions: f.deletions,
        changes: f.changes,
        previous_filename: f.previous_filename,
        sha: f.sha,
    }
}

pub(super) fn review_thread_record(
    repo_id: i64,
    pull_number: i64,
    node: &serde_json::Value,
) -> Option<ReviewThreadRecord> {
    let id = node.get("id")?.as_str()?.to_owned();
    Some(ReviewThreadRecord {
        id,
        repo_id,
        pull_number,
        is_resolved: node["isResolved"].as_bool().unwrap_or(false),
        is_outdated: node["isOutdated"].as_bool().unwrap_or(false),
        path: node["path"].as_str().map(str::to_owned),
        line: node["line"].as_i64(),
        resolved_by: node["resolvedBy"]["login"].as_str().map(str::to_owned),
        comments_count: node["comments"]["totalCount"].as_i64().unwrap_or(0),
    })
}

pub(super) fn commit_comment_record(repo_id: i64, c: GhCommitComment) -> CommitCommentRecord {
    CommitCommentRecord {
        id: c.id,
        repo_id,
        commit_sha: c.commit_id,
        path: c.path,
        position: c.position,
        author_login: c.user.map(|u| u.login),
        body: c.body,
        created_at: c.created_at,
        updated_at: c.updated_at,
        html_url: c.html_url,
    }
}

pub(super) fn issue_event_record(repo_id: i64, e: GhIssueEvent) -> IssueEventRecord {
    IssueEventRecord {
        id: e.id,
        repo_id,
        issue_number: e.issue.map_or(0, |i| i.number),
        event: e.event,
        actor_login: e.actor.map(|a| a.login),
        label_name: e.label.map(|l| l.name),
        assignee_login: e.assignee.map(|a| a.login),
        milestone_title: e.milestone.map(|m| m.title),
        commit_id: e.commit_id,
        created_at: e.created_at,
    }
}

pub(super) fn deployment_record(repo_id: i64, d: GhDeployment) -> DeploymentRecord {
    DeploymentRecord {
        id: d.id,
        repo_id,
        git_ref: d.git_ref,
        sha: d.sha,
        environment: d.environment,
        task: d.task,
        description: d.description,
        creator_login: d.creator.map(|c| c.login),
        created_at: d.created_at,
        updated_at: d.updated_at,
    }
}

pub(super) fn pull_request_commit_record(
    repo_id: i64,
    pull_number: i64,
    c: GhCommit,
) -> PullRequestCommitRecord {
    PullRequestCommitRecord {
        repo_id,
        pull_number,
        sha: c.sha,
        message: c.commit.message,
        author_login: c.author.map(|a| a.login),
        committer_login: c.committer.map(|a| a.login),
        authored_at: c.commit.author.and_then(|p| p.date),
        committed_at: c.commit.committer.and_then(|p| p.date),
        html_url: c.html_url,
    }
}

pub(super) fn commit_status_record(
    repo_id: i64,
    commit_sha: &str,
    s: GhCommitStatus,
) -> CommitStatusRecord {
    CommitStatusRecord {
        id: s.id,
        repo_id,
        commit_sha: commit_sha.to_owned(),
        state: s.state,
        context: s.context,
        description: s.description,
        target_url: s.target_url,
        creator_login: s.creator.map(|c| c.login),
        created_at: s.created_at,
        updated_at: s.updated_at,
    }
}

pub(super) fn issue_reaction_record(
    repo_id: i64,
    issue_number: i64,
    r: GhIssueReaction,
) -> IssueReactionRecord {
    IssueReactionRecord {
        id: r.id,
        repo_id,
        issue_number,
        content: r.content,
        user_login: r.user.map(|u| u.login),
        created_at: r.created_at,
    }
}

pub(super) fn check_run_record(repo_id: i64, c: GhCheckRun) -> CheckRunRecord {
    let (app_slug, app_name) = c.app.map_or((None, None), |a| (a.slug, a.name));
    let (output_title, output_summary, annotations_count) = c.output.map_or((None, None, 0), |o| {
        (o.title, o.summary, o.annotations_count)
    });

    CheckRunRecord {
        id: c.id,
        repo_id,
        head_sha: c.head_sha,
        name: c.name,
        status: c.status,
        conclusion: c.conclusion,
        started_at: c.started_at,
        completed_at: c.completed_at,
        html_url: c.html_url,
        details_url: c.details_url,
        check_suite_id: c.check_suite.map(|s| s.id),
        app_slug,
        app_name,
        output_title,
        output_summary,
        annotations_count,
    }
}

/// Timeline entries have no shared schema, so the record keeps GitHub's
/// object verbatim and lifts only what the mirror indexes on.
pub(super) fn issue_timeline_record(
    repo_id: i64,
    issue_number: i64,
    position: usize,
    entry: &serde_json::Value,
) -> IssueTimelineEventRecord {
    let string_at = |key: &str| {
        entry
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
    };
    let login_of = |key: &str| {
        entry
            .get(key)
            .and_then(|v| v.get("login"))
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
    };

    IssueTimelineEventRecord {
        repo_id,
        issue_number,
        position: i64::try_from(position).unwrap_or(i64::MAX),
        event: string_at("event").unwrap_or_else(|| "unknown".to_owned()),
        created_at: string_at("created_at"),
        actor_login: login_of("actor").or_else(|| login_of("user")),
        payload_json: entry.to_string(),
    }
}

pub(super) fn workflow_job_record(repo_id: i64, j: GhWorkflowJob) -> WorkflowJobRecord {
    WorkflowJobRecord {
        id: j.id,
        repo_id,
        run_id: j.run_id,
        run_attempt: j.run_attempt.unwrap_or(1),
        name: j.name,
        status: j.status,
        conclusion: j.conclusion,
        head_sha: j.head_sha,
        runner_name: j.runner_name,
        started_at: j.started_at,
        completed_at: j.completed_at,
        html_url: j.html_url,
        steps_json: j.steps.map(|s| s.to_string()),
    }
}

pub(super) fn review_record(repo_id: i64, pull_number: i64, r: GhReview) -> ReviewRecord {
    ReviewRecord {
        id: r.id,
        repo_id,
        pull_number,
        author_login: r.user.map(|u| u.login),
        state: r.state,
        body: r.body,
        commit_id: r.commit_id,
        submitted_at: r.submitted_at,
        html_url: r.html_url,
    }
}

pub(super) fn review_records(
    repo_id: i64,
    pull_number: i64,
    reviews: Vec<GhReview>,
) -> (Vec<ReviewRecord>, Vec<ContributorRecord>) {
    let mut reviewers = DerivedContributors::default();
    for review in &reviews {
        reviewers.track(
            repo_id,
            review.user.as_ref(),
            roles::REVIEWER,
            review.submitted_at.as_deref(),
        );
    }
    let records = reviews
        .into_iter()
        .map(|review| review_record(repo_id, pull_number, review))
        .collect();
    (records, reviewers.into_records())
}

pub(super) fn commit_record(repo_id: i64, c: GhCommit) -> CommitRecord {
    CommitRecord {
        repo_id,
        sha: c.sha,
        message: c.commit.message,
        author_login: c.author.map(|a| a.login),
        committer_login: c.committer.map(|a| a.login),
        authored_at: c.commit.author.and_then(|p| p.date),
        committed_at: c.commit.committer.and_then(|p| p.date),
        additions: 0,
        deletions: 0,
        html_url: c.html_url,
    }
}
