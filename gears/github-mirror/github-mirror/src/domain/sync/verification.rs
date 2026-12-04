use toolkit_macros::domain_model;

use crate::domain::ports::github::{DeclaredCounts, PullDetail};

pub const MAX_REPAIR: u32 = 3;

pub const GITHUB_PULL_COMMITS_LIMIT: u64 = 250;

pub const GITHUB_PULL_FILES_LIMIT: u64 = 3000;

#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapOutcome {
    Complete,
    AcceptedDrift,
    Repair,
}

#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountGap {
    pub entity_type: String,
    pub expected: u64,
    pub stored: u64,
    pub repair_attempts: u32,
    pub previous_gap: Option<u64>,
    pub github_limit: u64,
}

impl CountGap {
    #[must_use]
    pub fn size(&self) -> u64 {
        self.expected.saturating_sub(self.stored)
    }

    #[must_use]
    pub fn outcome(&self) -> GapOutcome {
        if self.size() == 0 {
            return GapOutcome::Complete;
        }
        if self.stored >= self.github_limit {
            return GapOutcome::AcceptedDrift;
        }
        let stalled = self.previous_gap == Some(self.size());
        if stalled || self.repair_attempts >= MAX_REPAIR {
            return GapOutcome::AcceptedDrift;
        }
        GapOutcome::Repair
    }
}

#[must_use]
pub fn pull_gaps(detail: &PullDetail) -> Vec<CountGap> {
    let DeclaredCounts { commits, files, .. } = detail.declared;
    [
        (
            "pull_request_commits",
            commits,
            detail.commits.len(),
            GITHUB_PULL_COMMITS_LIMIT,
        ),
        (
            "pull_request_files",
            files,
            detail.files.len(),
            GITHUB_PULL_FILES_LIMIT,
        ),
    ]
    .into_iter()
    .filter_map(|(entity_type, declared, stored, github_limit)| {
        let expected = u64::try_from(declared?).ok()?;
        let stored = u64::try_from(stored).unwrap_or(u64::MAX);
        (expected > stored).then(|| CountGap {
            entity_type: entity_type.to_owned(),
            expected,
            stored,
            repair_attempts: 0,
            previous_gap: None,
            github_limit,
        })
    })
    .collect()
}

#[cfg(test)]
#[path = "verification_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a panic in these tests is the failure report"
)]
mod verification_tests;
