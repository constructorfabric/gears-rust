//! A connector forgets records it sent. A fact whose value one of them wrote, or that came only from them and that no
//! person wrote, leaves the subject's profile with the facts it owns; any other fact that names them, and a fact under
//! review, stays without them.
//! The links the records made go, and so do the records' identities, so the same record sent again is processed
//! again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::models::TenantMode;
use authz_resolver_sdk::pep::AccessRequest;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext, pep_properties};
use uuid::Uuid;

use super::deletion::{DeletionEvent, DeletionEvents};
use super::error::DomainError;
use super::plan::{Forgetting, NodeKey, Origin};
use super::planner::processing::Written;
use super::profile::{owned_by, owners};
use super::profile_read::{SourceRecord, StoredFact};
use super::profile_writes::{Attempt, ProfileWrites, WriteError, removals};
use super::record_intake::{IdentityParts, RECORD_RESOURCE, RecordKey, actions};
use super::review_queue::FactsUnderReview;
use super::subject_settings::SubjectKey;

/// The most records one call forgets.
pub const MAX_FORGOTTEN_RECORDS: usize = 100;
/// The longest provenance a record has, in characters, as the record base type takes it.
pub const PROVENANCE_LIMIT: usize = 1024;
/// The longest version a record has, in characters, as the record base type takes it.
pub const VERSION_LIMIT: usize = 256;

/// One record a connector forgets: the subject it was about, and its provenance and version as the connector sent
/// them.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgottenRecord {
    pub subject_id: Uuid,
    pub provenance: String,
    pub version: String,
}

/// What forgetting records did to the facts: how many were removed, how many stayed without the records, and how many
/// facts under review stayed without them.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Forgotten {
    pub removed: usize,
    pub kept: usize,
    pub under_review: usize,
}

/// Where the identities of received records are kept.
#[async_trait]
pub trait RecordIdRemoval: Send + Sync {
    /// Removes the identities `keys` of records sent for the subject `key`; how many there were. An identity sent
    /// for another subject stays.
    async fn remove_ids(
        &self,
        scope: &AccessScope,
        key: SubjectKey,
        keys: &[RecordKey],
    ) -> Result<u64, DomainError>;
}

/// What one subject's facts do when records are forgotten.
#[domain_model]
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Decision {
    /// The facts to remove whose owner stays; each takes the facts it owns with it.
    pub removed: Vec<StoredFact>,
    /// The facts removed, the owned ones included.
    pub removed_count: usize,
    /// The facts that name a forgotten record and stay, to be written without it.
    pub pruned: Vec<NodeKey>,
    /// The pruned facts not under review.
    pub kept: usize,
    /// The pruned facts under review.
    pub under_review: usize,
}

/// What forgetting `records` does to `facts`. A fact that names one of them goes when one of them wrote its value, or
/// when every record it came from is forgotten and no person wrote it; it is not under review; and every fact it owns
/// goes too. Otherwise it stays without them. A fact an earlier forget left without sources, because a fact it owns
/// stayed, goes the same way once this forget takes a fact it owns.
///
/// @cpt-dod:cpt-cf-construct-dod-record-intake-forget:p1
pub(crate) fn decide(
    facts: &[StoredFact],
    records: &[SourceRecord],
    under_review: &BTreeSet<NodeKey>,
) -> Decision {
    // @cpt-begin:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-names
    let names = |fact: &StoredFact| records.iter().any(|r| fact.sources.names(r));
    // @cpt-end:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-names
    let ownership = owners(
        facts
            .iter()
            .map(|fact| (&fact.node_key, fact.owner.as_ref())),
    );
    let by_key = |key: &NodeKey| facts.iter().find(|fact| &fact.node_key == key);
    // @cpt-begin:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-sourceless
    let owns_one_named = |fact: &StoredFact| {
        owned_by(&ownership, &fact.node_key)
            .iter()
            .any(|owned| by_key(owned).is_some_and(names))
    };
    // @cpt-end:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-sourceless
    // @cpt-begin:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-goes
    let goes = |fact: &StoredFact| {
        let value_forgotten = fact
            .sources
            .value_from
            .as_ref()
            .is_some_and(|r| records.contains(r));
        (names(fact) || (fact.sources.is_empty() && owns_one_named(fact)))
            && (value_forgotten || (fact.sources.only_from(records) && !fact.sources.person_mark))
            && !under_review.contains(&fact.node_key)
    };
    // @cpt-end:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-goes
    // @cpt-begin:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-owned
    let removable: BTreeSet<&NodeKey> = facts
        .iter()
        .filter(|fact| {
            goes(fact)
                && owned_by(&ownership, &fact.node_key)
                    .iter()
                    .all(|owned| by_key(owned).is_some_and(goes))
        })
        .map(|fact| &fact.node_key)
        .collect();
    // @cpt-end:cpt-cf-construct-algo-record-intake-forget-decide:p1:inst-decide-owned
    let pruned: Vec<&StoredFact> = facts
        .iter()
        .filter(|fact| names(fact) && !removable.contains(&fact.node_key))
        .collect();
    let under_review_count = pruned
        .iter()
        .filter(|fact| under_review.contains(&fact.node_key))
        .count();
    Decision {
        removed: facts
            .iter()
            .filter(|fact| {
                removable.contains(&fact.node_key)
                    && fact
                        .owner
                        .as_ref()
                        .is_none_or(|owner| !removable.contains(owner))
            })
            .cloned()
            .collect(),
        removed_count: removable.len(),
        pruned: pruned.iter().map(|fact| fact.node_key.clone()).collect(),
        kept: pruned.len() - under_review_count,
        under_review: under_review_count,
    }
}

/// The record forget: authorizes the connector, forgets its records in each subject's profile, removes their
/// identities and logs an audit event for the subject.
#[domain_model]
pub struct RecordForgetService {
    writes: Arc<ProfileWrites>,
    reviews: Arc<dyn FactsUnderReview>,
    ids: Arc<dyn RecordIdRemoval>,
    events: Arc<dyn DeletionEvents>,
    policy_enforcer: PolicyEnforcer,
}

impl RecordForgetService {
    #[must_use]
    pub fn new(
        writes: Arc<ProfileWrites>,
        reviews: Arc<dyn FactsUnderReview>,
        ids: Arc<dyn RecordIdRemoval>,
        events: Arc<dyn DeletionEvents>,
        policy_enforcer: PolicyEnforcer,
    ) -> Self {
        Self {
            writes,
            reviews,
            ids,
            events,
            policy_enforcer,
        }
    }

    /// Forgets `records` the calling connector sent for `tenant_id`. The connector is the caller the platform
    /// authenticated, so a connector forgets only its own records. Safe to repeat.
    ///
    /// # Errors
    ///
    /// An invalid value for no records, more than [`MAX_FORGOTTEN_RECORDS`], or a provenance or version longer than
    /// a record has; a permission error for a caller the platform does not authorize; unavailable when a profile
    /// cannot be read or written because a store is unavailable, and then the identities of that subject and of every
    /// later one stay, so a repeat finishes the work; internal for a stored fact the reader cannot read, and the
    /// identities stay too.
    pub async fn forget(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        records: &[ForgottenRecord],
    ) -> Result<Forgotten, DomainError> {
        // @cpt-begin:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-authorize
        if records.is_empty() || records.len() > MAX_FORGOTTEN_RECORDS {
            return Err(DomainError::InvalidValue {
                field: "records",
                rule: format!("between 1 and {MAX_FORGOTTEN_RECORDS} records"),
            });
        }
        if records.iter().any(|record| {
            record.provenance.chars().count() > PROVENANCE_LIMIT
                || record.version.chars().count() > VERSION_LIMIT
        }) {
            return Err(DomainError::InvalidValue {
                field: "records",
                rule: format!(
                    "a provenance of at most {PROVENANCE_LIMIT} and a version of at most {VERSION_LIMIT} characters"
                ),
            });
        }
        let scope = self
            .policy_enforcer
            .access_scope_with(
                ctx,
                &RECORD_RESOURCE,
                actions::FORGET,
                None,
                &AccessRequest::new()
                    .context_tenant_id(tenant_id)
                    .tenant_mode(TenantMode::RootOnly)
                    .resource_property(pep_properties::OWNER_TENANT_ID, tenant_id),
            )
            .await?;
        let connector_id = ctx.subject_id();
        let connector = connector_id.to_string();
        // @cpt-end:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-authorize
        // @cpt-begin:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-group
        let mut by_subject: BTreeMap<Uuid, Vec<SourceRecord>> = BTreeMap::new();
        for record in records {
            by_subject
                .entry(record.subject_id)
                .or_default()
                .push(SourceRecord {
                    connector: connector.clone(),
                    provenance: record.provenance.clone(),
                    version: record.version.clone(),
                });
        }
        let deadline = self.writes.deadline();
        // @cpt-end:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-group
        let mut forgotten = Forgotten::default();
        for (subject_id, records) in &by_subject {
            let key = SubjectKey {
                tenant_id,
                subject_id: *subject_id,
            };
            let done = self.forget_in(key, &connector, records, deadline).await?;
            // @cpt-begin:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-identities
            self.events.record(DeletionEvent::RecordsForgotten {
                tenant_id,
                subject_id: *subject_id,
                connector: connector_id,
                removed: done.removed,
                kept: done.kept,
                under_review: done.under_review,
            });
            let keys: Vec<RecordKey> = records
                .iter()
                .map(|record| {
                    RecordKey::of(IdentityParts {
                        connector: &record.connector,
                        provenance: &record.provenance,
                        version: &record.version,
                    })
                })
                .collect();
            self.ids.remove_ids(&scope, key, &keys).await?;
            // @cpt-end:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-identities
            forgotten.removed += done.removed;
            forgotten.kept += done.kept;
            forgotten.under_review += done.under_review;
        }
        Ok(forgotten)
    }

    /// Forgets `records` in one subject's profile by `deadline`, the one deadline of the whole call, in one write read
    /// and written again after a conflict. A writer that fails is never taken as done, as the facts cannot show the
    /// links it had to delete: the call answers that it may have landed and keeps the identities.
    #[tracing::instrument(skip_all, fields(subject_id = %key.subject_id))]
    async fn forget_in(
        &self,
        key: SubjectKey,
        connector: &str,
        records: &[SourceRecord],
        deadline: tokio::time::Instant,
    ) -> Result<Forgotten, DomainError> {
        let (construct, scope) =
            ProfileWrites::before_write(deadline, "forget", self.writes.construct(key.tenant_id))
                .await?;
        let (construct, scope) = (&construct, &scope);
        // @cpt-begin:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-write
        let written = self
            .writes
            .with_reruns(deadline, "forget", move || async move {
                let current = ProfileWrites::before_write(
                    deadline,
                    "forget",
                    self.writes.read(construct, key),
                )
                .await?;
                let frozen = ProfileWrites::before_write(
                    deadline,
                    "forget",
                    self.reviews.under_review(scope, key),
                )
                .await?;
                let decision = decide(&current.facts, records, &frozen);
                let mut plan = removals(
                    key,
                    current.version,
                    &decision.removed,
                    Origin::Forget {
                        connector: connector.to_owned(),
                    },
                );
                plan.forgetting = Forgetting {
                    records: records.to_vec(),
                    nodes: decision.pruned.clone(),
                };
                let written = self.writes.write(construct, &plan, |_| false).await?;
                Ok(match written {
                    Written::Stored => Attempt::Done(Forgotten {
                        removed: decision.removed_count,
                        kept: decision.kept,
                        under_review: decision.under_review,
                    }),
                    Written::Conflict => Attempt::Conflict,
                })
            })
            .await
            .map_err(|err| match err {
                WriteError::NotWritten(err) => err,
                WriteError::MaybeWritten(err) => DomainError::Unavailable(format!(
                    "forgetting the records may have landed; send it again: {err}"
                )),
            });
        // @cpt-end:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-write
        written
    }
}
