use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use crate::domain::error::DomainError;
use crate::domain::ports::github::{DeclaredCounts, PullBatchEntry, RepoRef};
use crate::domain::repo::PullRequestCommitRecord;

use super::github_json::{GhActor, GhReview, review_records, review_thread_record};
use super::graphql_refused;

const WEB_FLOW_LOGIN: &str = "web-flow";

const PULL_FIELDS: &str = "
fragment Person on Actor {
  __typename login avatarUrl url
  ... on User { databaseId }
  ... on Bot { databaseId }
  ... on Organization { databaseId }
  ... on Mannequin { databaseId }
}
fragment Pull on PullRequest {
  number updatedAt additions deletions changedFiles
  comments { totalCount }
  reviews(first: 100) {
    pageInfo { hasNextPage }
    nodes { fullDatabaseId author { ...Person } state body commit { oid } submittedAt url }
  }
  commits(first: 100) {
    totalCount
    pageInfo { hasNextPage }
    nodes {
      commit {
        oid message url authoredDate committedDate
        author { name email user { login } }
        committer { name email user { login } }
      }
    }
  }
  reviewThreads(first: 50) {
    pageInfo { hasNextPage }
    nodes {
      id isResolved isOutdated path line
      resolvedBy { login }
      comments(first: 1) { totalCount }
    }
  }
}";

pub(super) fn pull_batch_query(pulls: usize) -> String {
    let variables: Vec<String> = (0..pulls).map(|i| format!("$n{i}: Int!")).collect();
    let fields: Vec<String> = (0..pulls)
        .map(|i| format!("p{i}: pullRequest(number: $n{i}) {{ ...Pull }}"))
        .collect();
    format!(
        "query($owner: String!, $name: String!, {}) {{ rateLimit {{ cost }} \
         repository(owner: $owner, name: $name) {{ {} }} }}{PULL_FIELDS}",
        variables.join(", "),
        fields.join(" "),
    )
}

pub(super) fn pull_batch_variables(owner: &str, name: &str, numbers: &[i64]) -> serde_json::Value {
    let mut variables = serde_json::Map::new();
    variables.insert("owner".to_owned(), owner.into());
    variables.insert("name".to_owned(), name.into());
    for (i, number) in numbers.iter().enumerate() {
        variables.insert(format!("n{i}"), (*number).into());
    }
    serde_json::Value::Object(variables)
}

#[derive(Debug, Deserialize)]
struct Count {
    #[serde(rename = "totalCount")]
    total: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    #[serde(default)]
    total_count: Option<i64>,
    page_info: PageInfo,
    nodes: Vec<T>,
}

impl<T> Connection<T> {
    fn whole(self) -> Option<Vec<T>> {
        (!self.page_info.has_next_page).then_some(self.nodes)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchedPerson {
    #[serde(rename = "__typename")]
    typename: String,
    login: String,
    avatar_url: Option<String>,
    url: Option<String>,
    #[serde(default)]
    database_id: Option<i64>,
}

impl From<BatchedPerson> for GhActor {
    fn from(person: BatchedPerson) -> Self {
        let login = if person.typename == "Bot" {
            format!("{}[bot]", person.login)
        } else {
            person.login
        };
        Self {
            id: person.database_id,
            login,
            node_id: None,
            user_type: Some(person.typename),
            avatar_url: person.avatar_url,
            html_url: person.url,
            site_admin: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CommitRef {
    oid: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchedReview {
    full_database_id: String,
    author: Option<BatchedPerson>,
    state: String,
    body: Option<String>,
    commit: Option<CommitRef>,
    submitted_at: Option<String>,
    url: Option<String>,
}

impl BatchedReview {
    fn into_review(self) -> Option<GhReview> {
        Some(GhReview {
            id: self.full_database_id.parse().ok()?,
            user: self.author.map(Into::into),
            state: self.state,
            body: self.body,
            commit_id: self.commit.map(|commit| commit.oid),
            submitted_at: self.submitted_at,
            html_url: self.url,
        })
    }
}

#[derive(Debug, Deserialize)]
struct LinkedUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct CommitPerson {
    name: Option<String>,
    email: Option<String>,
    user: Option<LinkedUser>,
}

impl CommitPerson {
    fn into_login(self) -> Option<String> {
        if let Some(user) = self.user {
            return Some(user.login);
        }
        let web_flow = self.name.as_deref() == Some("GitHub")
            && self.email.as_deref() == Some("noreply@github.com");
        web_flow.then(|| WEB_FLOW_LOGIN.to_owned())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchedCommit {
    oid: String,
    message: String,
    url: Option<String>,
    authored_date: Option<String>,
    committed_date: Option<String>,
    author: Option<CommitPerson>,
    committer: Option<CommitPerson>,
}

impl BatchedCommit {
    fn into_record(self, repo_id: i64, pull_number: i64) -> Option<PullRequestCommitRecord> {
        Some(PullRequestCommitRecord {
            repo_id,
            pull_number,
            sha: self.oid,
            message: self.message,
            author_login: Some(self.author?.into_login()?),
            committer_login: Some(self.committer?.into_login()?),
            authored_at: self.authored_date,
            committed_at: self.committed_date,
            html_url: self.url,
        })
    }
}

#[derive(Debug, Deserialize)]
struct BatchedPullCommit {
    commit: BatchedCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchedPull {
    number: i64,
    updated_at: String,
    additions: i64,
    deletions: i64,
    changed_files: i64,
    comments: Count,
    reviews: Connection<BatchedReview>,
    commits: Connection<BatchedPullCommit>,
    review_threads: Connection<serde_json::Value>,
}

impl BatchedPull {
    fn into_entry(self, repo_id: i64) -> PullBatchEntry {
        let number = self.number;
        let declared = DeclaredCounts {
            commits: self.commits.total_count,
            files: Some(self.changed_files),
            review_comments: None,
        };
        let reviews: Option<Vec<GhReview>> = self.reviews.whole().and_then(|reviews| {
            reviews
                .into_iter()
                .map(BatchedReview::into_review)
                .collect()
        });
        let commits = self.commits.whole().and_then(|commits| {
            commits
                .into_iter()
                .map(|node| node.commit.into_record(repo_id, number))
                .collect()
        });
        let review_threads = self.review_threads.whole().and_then(|threads| {
            threads
                .iter()
                .map(|thread| review_thread_record(repo_id, number, thread))
                .collect()
        });
        PullBatchEntry {
            updated_at: self.updated_at,
            lines_added: self.additions,
            lines_removed: self.deletions,
            comments_count: self.comments.total,
            declared,
            reviews: reviews.map(|reviews| review_records(repo_id, number, reviews)),
            commits,
            review_threads,
        }
    }
}

pub(super) fn pull_batch_entries(
    repo: RepoRef<'_>,
    numbers: &[i64],
    answer: &serde_json::Value,
) -> Result<HashMap<i64, PullBatchEntry>, DomainError> {
    let errors = answer["errors"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut refused: HashSet<&str> = HashSet::new();
    for error in errors {
        let Some(alias) = error["path"][1].as_str() else {
            return Err(graphql_refused(errors));
        };
        refused.insert(alias);
    }
    let mut entries = HashMap::new();
    for (i, number) in numbers.iter().enumerate() {
        let alias = format!("p{i}");
        let pull = &answer["data"]["repository"][&alias];
        if refused.contains(alias.as_str()) || pull.is_null() {
            continue;
        }
        match BatchedPull::deserialize(pull) {
            Ok(pull) => {
                entries.insert(pull.number, pull.into_entry(repo.repo_id));
            }
            Err(e) => {
                tracing::warn!(
                    repository = %format!("{}/{}", repo.owner, repo.name),
                    pull = number,
                    error = %e,
                    "a pull request in a batched answer did not decode"
                );
            }
        }
    }
    Ok(entries)
}
