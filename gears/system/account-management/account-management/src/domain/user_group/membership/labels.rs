//! The names that a lookup adds to its links.
//!
//! AM stores ids only. The names are read for each answer and are not kept.
//! They never decide whether a link is in the answer: a name that the caller
//! may not read, or that cannot be read at the moment, is left out.
//!
//! The names of the users come from the identity provider, one read for each,
//! and the names of the groups from the database. The policy decides about
//! both. None of them may make a lookup fail or wait for long, so all names of
//! a page have one time budget, from the questions to the policy to the last
//! read. A provider that says that it cannot answer is not asked again.
//!
//! The name of a user is personal data. It goes into the answer of a caller who
//! may list the users of the tenant, and into no log line and no error. A page
//! without some of the names of its users leaves one line, with their number,
//! the kind of the failure and no id. The same holds for its groups.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use account_management_sdk::IdpUser;
use authz_resolver_sdk::PolicyEnforcer;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::{Instant, timeout_at};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::authz::authz_scope;
use crate::domain::error::DomainError;
use crate::domain::user::point_read::{PARALLEL_READS, UserPointRead};
use crate::domain::user::service::pep::actions as user_actions;
use crate::domain::user::viewer::{Failure, FailureKind, tenant_with_users};
use crate::domain::user_group::repo::UserGroupRepo;
use crate::domain::user_group::service::pep as group_pep;

/// The time for all names of one page, from the first question to the policy to
/// the last read.
const NAMES_BUDGET: Duration = Duration::from_secs(2);

/// Whose names are missing, in the log.
const USERS: &str = "users";
const GROUPS: &str = "user groups";

/// The time at which a page is answered with the names that are there. Everything
/// that reads names for the page gets the same one.
pub(super) fn deadline_of_page() -> Instant {
    Instant::now() + NAMES_BUDGET
}

/// The users with these ids that could be read before `deadline`, by id. Empty
/// for a caller who may not list the users of the tenant, and then nobody is
/// read.
pub(super) async fn read_users(
    users: &UserPointRead,
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    tenant_id: Uuid,
    user_ids: BTreeSet<Uuid>,
    deadline: Instant,
) -> HashMap<Uuid, IdpUser> {
    if user_ids.is_empty() {
        return HashMap::new();
    }
    let tenant = tenant_with_users(users, enforcer, ctx, user_actions::LIST, tenant_id);
    let tenant = match timeout_at(deadline, tenant).await {
        Ok(Ok(tenant)) => tenant,
        Ok(Err(failure)) => {
            report_none(USERS, tenant_id, user_ids.len(), &failure);
            return HashMap::new();
        }
        Err(_elapsed) => {
            report_missing(USERS, tenant_id, user_ids.len(), FailureKind::Budget, None);
            return HashMap::new();
        }
    };

    let tenant = &tenant;
    let read = |user_id| async move { (user_id, users.read(ctx, tenant, user_id).await) };
    let mut missing = user_ids.len();
    let mut found = HashMap::new();
    // What ended the reads, and the first failure that ended nothing.
    let (mut ended_by, mut bad_record) = (None, None);
    let mut waiting = user_ids.into_iter();
    let mut running: FuturesUnordered<_> =
        waiting.by_ref().take(PARALLEL_READS).map(read).collect();
    loop {
        let Ok(answer) = timeout_at(deadline, running.next()).await else {
            ended_by.get_or_insert(FailureKind::Budget);
            break;
        };
        match answer {
            None => break,
            Some((user_id, Ok(Some(user)))) => {
                found.insert(user_id, user);
                missing -= 1;
            }
            // The provider has no such user, so there is no name to miss.
            Some((_, Ok(None))) => missing -= 1,
            Some((_, Err(failure))) if failure.concerns_every_user() => {
                ended_by.get_or_insert(FailureKind::from(&failure));
            }
            Some((_, Err(failure))) => {
                bad_record.get_or_insert(FailureKind::from(&failure));
            }
        }
        if ended_by.is_none() {
            running.extend(waiting.next().map(read));
        }
    }
    if let Some(failure) = ended_by.or(bad_record) {
        report_missing(USERS, tenant_id, missing, failure, None);
    }
    found
}

/// The names of the groups with these ids that the caller may read, by id, if
/// they can be read before `deadline`. At most one page of groups.
pub(super) async fn read_group_names(
    groups: &dyn UserGroupRepo,
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    tenant_id: Uuid,
    group_ids: BTreeSet<Uuid>,
    deadline: Instant,
) -> HashMap<Uuid, String> {
    if group_ids.is_empty() {
        return HashMap::new();
    }
    let missing = group_ids.len();
    let names = try_read_group_names(groups, enforcer, ctx, tenant_id, &group_ids);
    match timeout_at(deadline, names).await {
        Ok(Ok(names)) => return names,
        Ok(Err(failure)) => report_none(GROUPS, tenant_id, missing, &failure),
        Err(_elapsed) => report_missing(GROUPS, tenant_id, missing, FailureKind::Budget, None),
    }
    HashMap::new()
}

async fn try_read_group_names(
    groups: &dyn UserGroupRepo,
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    tenant_id: Uuid,
    group_ids: &BTreeSet<Uuid>,
) -> Result<HashMap<Uuid, String>, Failure> {
    let action = group_pep::actions::READ;
    let scope = authz_scope(
        enforcer,
        ctx,
        &group_pep::USER_GROUP,
        action,
        tenant_id,
        None,
        |request| request,
    )
    .await
    .map_err(Failure::because(FailureKind::Policy))?;
    let groups = groups
        .find_many(&scope, tenant_id, group_ids)
        .await
        .map_err(Failure::because(FailureKind::Database))?;
    Ok(groups
        .into_iter()
        .map(|group| (group.id, group.name))
        .collect())
}

/// Leave a line for a page without any name, except when the caller has no right to
/// the names. The error comes from before any name was read, so it contains none.
fn report_none(names_of: &str, tenant_id: Uuid, missing: usize, failure: &Failure) {
    let Failure { kind, error } = failure;
    if matches!(
        **error,
        DomainError::CrossTenantDenied { .. } | DomainError::NotFound { .. }
    ) {
        return;
    }
    report_missing(names_of, tenant_id, missing, *kind, Some(error));
}

/// Leave a line for a page that has no names for some of its users or groups.
fn report_missing(
    names_of: &str,
    tenant_id: Uuid,
    missing: usize,
    failure: FailureKind,
    error: Option<&DomainError>,
) {
    tracing::warn!(
        target: "am.domain",
        tenant_id = %tenant_id,
        missing,
        failure = failure.as_str(),
        error = error.map(|err| tracing::field::display(err.for_log())),
        "a page of members is answered without the names of some {names_of}"
    );
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "labels_tests.rs"]
mod labels_tests;
