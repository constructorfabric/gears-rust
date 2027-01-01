use std::collections::BTreeSet;
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use construct_sdk::gts::{HAS_FACT_TYPE, PROFILE_ROOT_TYPE};
use construct_sdk::linked_schema::{OWNER, Schema, SchemaPrefix};
use futures::{TryStreamExt, stream};
use graph_storage_sdk::GraphStorageClientV1;
use graph_storage_sdk::models::{
    EdgeSpec, IngestOptions, IngestOutcome, IngestRequest, NodeSpec, NodeView,
};
use time::OffsetDateTime;
use tokio::time::{Instant, timeout_at};
use tokio_retry::strategy::{ExponentialBackoff, jitter};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::fact::{
    UNKNOWN_ENTITY_KIND, fact_node, fact_of, forgotten_node, learned_of, link_payload, link_record,
    of_removed_kind, restated_node,
};
use super::reader::{MAX_FACTS, Stored, read_generation, read_stored};
use super::root::{MAX_CANDIDATES, MAX_MARKS, ProfileVersion, Root};
use super::types::GraphTypes;
use super::{
    CAS_CONFLICT, ContextSubject, DEFAULT_CALL_TIMEOUT, bounded, graph_error, subject_in_context,
};
use crate::domain::deletion::{KnownTenants, ProfileGenerations, ProfileRoots, RootRemoval};
use crate::domain::error::DomainError;
use crate::domain::plan::{Change, NodeKey, Origin, Plan};
use crate::domain::planner::processing::{PlanWriter, Written};
use crate::domain::profile::{Candidate, Mark};
use crate::domain::profile::{FactCount, FullProfile};
use crate::domain::profile_schema::{DefaultSchemas, ProfileSchemas};
use crate::domain::subject_settings::SubjectKey;

/// The reason graph storage gives a write that lost a serialization race; it
/// committed nothing and can be sent again.
const SERIALIZATION: &str = "SERIALIZATION";

/// How many times one write is sent in all, the send that checks a refusal
/// after an unknown result included.
pub const DEFAULT_ATTEMPTS: NonZeroU32 = NonZeroU32::MIN.saturating_add(2);

/// The pauses between sends of one write: 100 ms before the second, doubling
/// for every later one. A random share of each is added, so writers that
/// failed together do not come back together.
///
/// `ExponentialBackoff` raises its base to the power of the send, so the base
/// is 2 and the factor scales it to 100 ms.
pub(super) fn pauses() -> ExponentialBackoff {
    ExponentialBackoff::from_millis(2).factor(50)
}

/// Removes a fact from graph storage once the write that dropped it has
/// committed. Soft delete until graph storage ships a hard delete (#5194);
/// that swap stays inside this interface.
#[async_trait]
pub trait FactRemoval: Send + Sync {
    /// Remove the fact under `key`. A fact already removed is removed.
    ///
    /// # Errors
    ///
    /// When graph storage cannot remove it now, does not answer in time, or
    /// finds no fact under `key`; the key stays listed on the root and a
    /// later write tries again.
    // cancel-safe: the writer drops a removal that runs past its timeout. A
    // dropped removal has either tombstoned the fact or not; its key stays
    // listed on the root either way, and removing it again is safe.
    async fn remove(&self, ctx: &SecurityContext, key: &NodeKey) -> Result<(), DomainError>;
}

/// [`FactRemoval`] as graph storage's soft delete, which tombstones the node
/// and its edges.
pub struct SoftDelete {
    client: Arc<dyn GraphStorageClientV1>,
    timeout: Duration,
}

impl SoftDelete {
    #[must_use]
    pub fn new(client: Arc<dyn GraphStorageClientV1>) -> Self {
        Self {
            client,
            timeout: DEFAULT_CALL_TIMEOUT,
        }
    }

    /// Replace [`DEFAULT_CALL_TIMEOUT`] for one delete.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait]
impl FactRemoval for SoftDelete {
    async fn remove(&self, ctx: &SecurityContext, key: &NodeKey) -> Result<(), DomainError> {
        // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-remove
        // A fact already tombstoned answers with nothing deleted. Not found
        // means graph storage holds no such fact for this context, which a
        // listed key of a live fact never is, so it is no success.
        bounded(
            self.timeout,
            &format!("removal of fact {}", key.0),
            self.client.delete_node(ctx, &key.0),
        )
        .await?;
        Ok(())
        // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-remove
    }
}

/// The collaborators of the writer.
pub struct WriterPorts {
    pub client: Arc<dyn GraphStorageClientV1>,
    pub types: Arc<GraphTypes>,
    pub version: Arc<dyn ProfileVersion>,
    pub removal: Arc<dyn FactRemoval>,
    /// Where each subject's profile generation is kept; the reader of the
    /// same profiles takes the same source.
    pub generations: Arc<dyn ProfileGenerations>,
    /// Where the writer notes the tenant of every write, so
    /// retention sweeps a tenant whose only data is in graph storage.
    pub tenants: Arc<dyn KnownTenants>,
}

/// [`PlanWriter`] over graph storage: one ingest per plan, with the root's
/// expected version as the compare-and-set of the whole profile.
///
/// @cpt-dod:cpt-cf-construct-dod-profile-writer-write:p1
pub struct GraphPlanWriter {
    ports: WriterPorts,
    attempts: NonZeroU32,
    timeout: Duration,
    max_facts: usize,
    /// Where each person's schema comes from.
    schemas: Arc<dyn ProfileSchemas>,
}

impl GraphPlanWriter {
    #[must_use]
    pub fn new(ports: WriterPorts) -> Self {
        Self {
            ports,
            attempts: DEFAULT_ATTEMPTS,
            timeout: DEFAULT_CALL_TIMEOUT,
            max_facts: MAX_FACTS,
            schemas: Arc::new(DefaultSchemas::new()),
        }
    }

    /// Read each person's schema from `schemas` rather than using the default schema for everyone.
    #[must_use]
    pub fn with_schemas(mut self, schemas: Arc<dyn ProfileSchemas>) -> Self {
        self.schemas = schemas;
        self
    }

    /// Replace [`DEFAULT_ATTEMPTS`].
    #[must_use]
    pub fn with_attempts(mut self, attempts: NonZeroU32) -> Self {
        self.attempts = attempts;
        self
    }

    /// Replace [`DEFAULT_CALL_TIMEOUT`] for the profile read, each send, and
    /// the whole cleanup of removed facts after a write.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Replace [`MAX_FACTS`], the most facts one profile may hold.
    ///
    /// # Errors
    ///
    /// When `max_facts` is more than one read takes, [`MAX_FACTS`]: such a
    /// profile could not be read whole.
    pub fn with_max_facts(mut self, max_facts: usize) -> Result<Self, DomainError> {
        if max_facts > MAX_FACTS {
            return Err(DomainError::internal(format!(
                "a profile of {max_facts} facts is more than one read takes ({MAX_FACTS})"
            )));
        }
        self.max_facts = max_facts;
        Ok(self)
    }

    /// Remove the facts under `keys`, one after another, within one call
    /// timeout and by `deadline`. The first that fails ends the cleanup: it
    /// and the rest stay listed on the root, and a later write finishes them.
    async fn remove(&self, ctx: &SecurityContext, keys: &BTreeSet<NodeKey>, deadline: Instant) {
        if keys.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                left = keys.len(),
                "removed facts stay listed on the root until a later write finishes them: \
                 the write is out of time"
            );
            return;
        }
        // Outside the cleanup, so the timeout can still tell how far it got.
        let done = AtomicUsize::new(0);
        let cleanup = async {
            for key in keys {
                if let Err(err) = self.ports.removal.remove(ctx, key).await {
                    return Err((key, err));
                }
                done.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        };
        let call_end = Instant::now() + self.timeout;
        let finished = timeout_at(deadline.min(call_end), cleanup).await;
        let left = keys.len() - done.load(Ordering::Relaxed);
        match finished {
            Ok(Ok(())) => {}
            Ok(Err((key, err))) => unfinished(key, &err, left),
            Err(_) => cut_short(left, deadline <= call_end, self.timeout),
        }
    }

    /// Delete the link edges under `edge_keys`, one after another, by `deadline`; whether every one went. A link whose
    /// delete fails stays, and is read again, so the person or the model can remove it once more.
    async fn unlink(
        &self,
        ctx: &SecurityContext,
        edge_keys: &BTreeSet<String>,
        deadline: Instant,
    ) -> bool {
        let mut all_gone = true;
        for edge_key in edge_keys {
            match self.unlink_one(ctx, edge_key, deadline).await {
                Unlinked::Gone => {}
                Unlinked::Stays => all_gone = false,
                Unlinked::OutOfTime => return false,
            }
        }
        all_gone
    }

    /// Delete one link edge by `deadline`.
    async fn unlink_one(
        &self,
        ctx: &SecurityContext,
        edge_key: &str,
        deadline: Instant,
    ) -> Unlinked {
        if Instant::now() >= deadline {
            link_stays("the write is out of time");
            return Unlinked::OutOfTime;
        }
        let cut = deadline.min(Instant::now() + self.timeout);
        let edge_key = edge_key.to_owned();
        let sent = self.ports.client.delete_edge(ctx, &edge_key);
        match timeout_at(cut, sent).await {
            Ok(Ok(_)) => Unlinked::Gone,
            Ok(Err(err)) => {
                link_stays(&format!("its delete failed: {err}"));
                Unlinked::Stays
            }
            Err(_) => {
                link_stays("its delete did not answer in time");
                Unlinked::OutOfTime
            }
        }
    }

    /// Send the ingest, again with the same idempotency key while its result
    /// is unknown, with a growing, jittered pause between sends, at most
    /// `attempts` sends in all, and by `deadline`: no send starts once it
    /// passed or when the pause before it would pass it, and a send still
    /// running then is cut. Once a send started, running out leaves the
    /// result unknown.
    ///
    /// A send without an answer keeps running in graph storage, which cannot
    /// cut off a statement it has started. A later send of the same request
    /// can miss that send's receipt, wait for the root, and lose the
    /// compare-and-set to it. So once a result was unknown, a refused
    /// compare-and-set is sent once more with the same key: when the earlier
    /// send committed, its receipt now answers stored. That send counts
    /// toward `attempts`; with none left, the result stays unknown.
    async fn ingest(
        &self,
        ctx: &SecurityContext,
        request: IngestRequest,
        deadline: Instant,
    ) -> Result<Written, DomainError> {
        let mut attempt = 1;
        let mut pauses = pauses();
        let mut unknown = false;
        let mut replayed = false;
        loop {
            // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-ingest
            let started = Instant::now();
            if started >= deadline {
                return Err(if attempt == 1 {
                    out_of_time()
                } else {
                    DomainError::WriteUnknown(format!(
                        "graph storage profile write: result unknown after {} sends: out of time",
                        attempt - 1
                    ))
                });
            }
            let cut = deadline.min(started + self.timeout);
            let sent = timeout_at(cut, self.ports.client.ingest(ctx, request.clone())).await;
            let failed = match classify(sent, cut - started) {
                Sent::Stored => return Ok(Written::Stored),
                Sent::Failed(DomainError::Unavailable(failed)) if unknown => {
                    return Err(DomainError::WriteUnknown(format!(
                        "graph storage profile write: result unknown after {attempt} sends: {failed}"
                    )));
                }
                Sent::Failed(err) => return Err(err),
                Sent::Refused if unknown && !replayed => {
                    if attempt >= self.attempts.get() {
                        return Err(DomainError::WriteUnknown(format!(
                            "graph storage profile write: result unknown after {attempt} \
                             sends: refused after a send without an answer"
                        )));
                    }
                    attempt += 1;
                    replayed = true;
                    tracing::warn!(
                        idempotency_key = ?request.idempotency_key,
                        "profile write refused after a send without an answer; sent once more \
                         in case that send committed"
                    );
                    continue;
                }
                Sent::Refused => return Ok(Written::Conflict),
                Sent::Unknown(failed) => failed,
            };
            unknown = true;
            if attempt >= self.attempts.get() {
                return Err(DomainError::WriteUnknown(format!(
                    "graph storage profile write: result unknown after {attempt} sends: {failed}"
                )));
            }
            let pause = pauses.next().unwrap_or(Duration::MAX);
            let pause = pause.saturating_add(jitter(pause));
            if Instant::now() + pause >= deadline {
                return Err(DomainError::WriteUnknown(format!(
                    "graph storage profile write: result unknown after {attempt} sends: {failed}; \
                     no time is left to send it again"
                )));
            }
            tracing::warn!(
                attempt,
                idempotency_key = ?request.idempotency_key,
                error = %failed,
                "profile write sent again with its idempotency key"
            );
            tokio::time::sleep(pause).await;
            attempt += 1;
            // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-ingest
        }
    }
}

/// A write that ran out of time before graph storage could have received it.
fn out_of_time() -> DomainError {
    DomainError::Unavailable(
        "graph storage profile write ran out of time; nothing was written".to_owned(),
    )
}

/// `call`, a step of the write that sends no plan, by `deadline`: not started
/// once it passed, and cut at it. Running out writes nothing.
async fn by<T>(
    deadline: Instant,
    call: impl Future<Output = Result<T, DomainError>>,
) -> Result<T, DomainError> {
    if Instant::now() >= deadline {
        return Err(out_of_time());
    }
    timeout_at(deadline, call)
        .await
        .unwrap_or_else(|_| Err(out_of_time()))
}

/// Log a cleanup cut by the write's deadline (`by_deadline`) or by the call
/// `timeout`, with `left` removals not done.
fn cut_short(left: usize, by_deadline: bool, timeout: Duration) {
    if by_deadline {
        tracing::warn!(
            left,
            "removed facts stay listed on the root until a later write finishes them: \
             the cleanup ran out of the write's deadline"
        );
    } else {
        tracing::warn!(
            left,
            timeout = ?timeout,
            "removed facts stay listed on the root until a later write finishes them: \
             the cleanup ran out of the call timeout"
        );
    }
}

/// Log a cleanup that stopped at `key`, with `left` removals not done.
fn unfinished(key: &NodeKey, err: &DomainError, left: usize) {
    if matches!(err, DomainError::Internal(_)) {
        // A defect, such as a missing grant for the delete, is not cured by a
        // later write, and the listed facts keep counting toward the limit
        // until it is mended.
        tracing::error!(
            key = %key.0,
            error = %err,
            left,
            "removed facts stay listed on the root: their delete fails"
        );
    } else {
        tracing::warn!(
            key = %key.0,
            error = %err,
            left,
            "removed facts stay listed on the root until a later write finishes them"
        );
    }
}

/// What one send of the ingest gave.
enum Sent {
    Stored,
    /// Graph storage refused the compare-and-set.
    Refused,
    /// The write may or may not have committed, or certainly did not and
    /// can be sent as it is; the reason, for the log.
    Unknown(String),
    Failed(DomainError),
}

fn classify(
    sent: Result<Result<IngestOutcome, CanonicalError>, tokio::time::error::Elapsed>,
    timeout: Duration,
) -> Sent {
    match sent {
        Ok(Ok(_)) => Sent::Stored,
        Ok(Err(CanonicalError::Aborted { ctx: aborted, .. })) if aborted.reason == CAS_CONFLICT => {
            Sent::Refused
        }
        Ok(Err(err)) if resendable(&err) => Sent::Unknown(err.to_string()),
        Ok(Err(err)) => Sent::Failed(graph_error("profile write", &err)),
        // No answer in time: the write may or may not have committed.
        Err(_) => Sent::Unknown(format!("no answer within {timeout:?}")),
    }
}

/// Whether a failed send can be sent again as it is, with its key: graph
/// storage was unavailable or out of time, so the write may or may not have
/// committed, or it lost a serialization race and certainly did not. An
/// unknown error is not among them: it says nothing about the write, so it is
/// a defect to report, not a state to wait out.
pub(super) fn resendable(err: &CanonicalError) -> bool {
    match err {
        CanonicalError::Aborted { ctx, .. } => ctx.reason == SERIALIZATION,
        CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. } => true,
        _ => false,
    }
}

/// What a plan's steps write: the new fact nodes, their edges from the root, the links, the keys of the facts they
/// remove and the keys of the link edges they remove.
#[derive(Default)]
struct Changes {
    nodes: Vec<NodeSpec>,
    /// The nodes among `nodes` that are new: the rest change a stored node where it stands.
    added: usize,
    edges: Vec<EdgeSpec>,
    removals: BTreeSet<NodeKey>,
    unlinks: BTreeSet<String>,
}

/// The changes of a plan's steps.
fn changes(
    plan: &Plan,
    stored: &Stored,
    now: OffsetDateTime,
    schema: &Schema,
    prefix: &SchemaPrefix,
) -> Result<Changes, DomainError> {
    let root = &stored.key;
    let mut changes = Changes::default();
    for step in &plan.steps {
        let old_node = |key: &NodeKey| stored.facts.iter().find(|node| node.node_key == key.0);
        let previous = match &step.change {
            Change::ReplaceEntity { old, .. } => old_node(old),
            _ => None,
        };
        if let Some(node) = fact_node(plan, step, now, schema, prefix, previous)? {
            let in_place =
                matches!(&step.change, Change::ReplaceEntity { old, key, .. } if old == key);
            if !in_place {
                changes.added += 1;
                changes.edges.push(EdgeSpec {
                    type_id: HAS_FACT_TYPE.to_owned(),
                    src_node_key: root.0.clone(),
                    dst_node_key: node.node_key.clone(),
                    discriminator: None,
                    payload: None,
                    expected_version: None,
                });
            }
            changes.nodes.push(node);
        }
        match &step.change {
            Change::ReplaceEntity { old, key, .. } if old != key => {
                changes.removals.insert(old.clone());
            }
            Change::RemoveEntity { entity: old } => {
                // A node goes with the nodes it owns, however deep; its links go with each of them, as graph
                // storage deletes a node with its edges.
                changes.removals.extend(with_owned(stored, old));
            }
            Change::AddLink { kind, from, to, .. } => {
                if schema.link(kind).is_none() {
                    return Err(DomainError::internal(format!(
                        "{UNKNOWN_LINK_KIND} `{kind}`"
                    )));
                }
                changes.edges.push(EdgeSpec {
                    type_id: Schema::link_type_id(prefix, kind),
                    src_node_key: from.0.clone(),
                    dst_node_key: to.0.clone(),
                    discriminator: None,
                    payload: Some(link_payload(plan, step, now)?),
                    expected_version: None,
                });
            }
            Change::RemoveLink { kind, from, to } => {
                let held = stored.links.iter().find(|held| {
                    held.link.kind == *kind && held.link.from == *from && held.link.to == *to
                });
                // A link already gone is gone: its node was removed with it.
                if let Some(held) = held {
                    changes.unlinks.insert(held.edge_key.clone());
                }
            }
            Change::ReplaceEntity { .. }
            | Change::AddEntity { .. }
            | Change::AddProperty { .. }
            | Change::ReplaceProperty { .. }
            | Change::RemoveProperty { .. } => {}
        }
    }
    let (nodes, unlinks) = side_writes(plan, stored, &changes);
    changes.nodes.extend(nodes);
    changes.unlinks.extend(unlinks);
    // A link this plan removes and adds again stays: the ingest stores its edge, and the delete must not follow.
    let added: Vec<(&str, &NodeKey, &NodeKey)> = plan
        .steps
        .iter()
        .filter_map(|step| match &step.change {
            Change::AddLink { kind, from, to, .. } => Some((kind.as_str(), from, to)),
            _ => None,
        })
        .collect();
    for step in &plan.steps {
        let Change::RemoveLink { kind, from, to } = &step.change else {
            continue;
        };
        if added.contains(&(kind.as_str(), from, to)) {
            for held in stored.links.iter().filter(|held| {
                held.link.kind == *kind && held.link.from == *from && held.link.to == *to
            }) {
                changes.unlinks.remove(&held.edge_key);
            }
        }
    }
    Ok(changes)
}

/// What the plan writes besides its steps: each node its record names again, with the record added to its sources;
/// each node that stays while records are forgotten, with them taken out; and the edges of the links that came from
/// a forgotten record. A node a step writes or removes is left to the step, and a node that would not change is not
/// written.
fn side_writes(
    plan: &Plan,
    stored: &Stored,
    stepped: &Changes,
) -> (Vec<NodeSpec>, BTreeSet<String>) {
    let free = |key: &NodeKey| {
        let written = stepped.nodes.iter().any(|node| node.node_key == key.0);
        (!written && !stepped.removals.contains(key))
            .then(|| stored.facts.iter().find(|node| node.node_key == key.0))
            .flatten()
    };
    let forgotten = &plan.forgetting.records;
    let nodes = plan
        .restated
        .iter()
        .filter_map(|key| restated_node(plan, free(key)?))
        .chain(
            plan.forgetting
                .nodes
                .iter()
                .filter_map(|key| forgotten_node(free(key)?, forgotten)),
        )
        .collect();
    // @cpt-begin:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-links
    let unlinks = stored
        .links
        .iter()
        .filter(|held| {
            held.payload
                .as_ref()
                .and_then(link_record)
                .is_some_and(|record| forgotten.contains(&record))
        })
        .map(|held| held.edge_key.clone())
        .collect();
    // @cpt-end:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-links
    (nodes, unlinks)
}

/// What came of one link delete.
enum Unlinked {
    Gone,
    Stays,
    /// No more deletes are tried.
    OutOfTime,
}

/// Say why a removed link is still there: it is removed again by a later write or by the person.
fn link_stays(why: &str) {
    tracing::warn!(why, "a removed link stays until it is removed again");
}

/// `node` and the nodes it owns, however deep.
/// Whether `plan` removes, as an orphan (a step that names no kind), a node of a kind that `schema`, the schema of
/// the write, has: the kind was added back, so the node is a live fact and is not removed.
fn removes_a_live_orphan(plan: &Plan, stored: &Stored, schema: &Schema) -> bool {
    plan.steps.iter().any(|step| {
        step.entity_kind.is_empty()
            && matches!(
                &step.change,
                Change::RemoveEntity { entity }
                    if stored
                        .facts
                        .iter()
                        .any(|node| node.node_key == entity.0 && !of_removed_kind(schema, node))
            )
    })
}

/// What the error of a plan that adds a link of a kind the schema lacks starts with. The planner offers only the
/// kinds of its catalog, so the plan was built on a schema in which the person's host has removed the kind since.
const UNKNOWN_LINK_KIND: &str = "unknown link kind";

fn with_owned(stored: &Stored, node: &NodeKey) -> Vec<NodeKey> {
    let mut gone = vec![node.clone()];
    let mut at = 0;
    while at < gone.len() {
        let parent = gone[at].clone();
        for child in stored.facts.iter().filter(|candidate| {
            candidate
                .payload
                .as_ref()
                .and_then(|payload| payload.get(OWNER))
                .and_then(serde_json::Value::as_str)
                == Some(parent.0.as_str())
        }) {
            let key = NodeKey(child.node_key.clone());
            if !gone.contains(&key) {
                gone.push(key);
            }
        }
        at += 1;
    }
    gone
}

/// The marks the root holds after `plan`: what it held, and, for a person's own forget, a mark for each node it
/// removes and each message the node was learned from, so neither that message nor any fact candidate or screen
/// text creates the node again. The
/// newest [`MAX_MARKS`].
fn marks_after(schema: &Schema, stored: &Stored, plan: &Plan) -> Vec<Mark> {
    let mut marks = stored.root.marks.clone();
    if matches!(plan.origin, Origin::Subject { .. }) {
        for step in &plan.steps {
            let Change::RemoveEntity { entity } = &step.change else {
                continue;
            };
            // The nodes it owns go with it, and so do their messages.
            for removed in with_owned(stored, entity) {
                if let Some(node) = stored.facts.iter().find(|node| node.node_key == removed.0) {
                    marks_of(schema, node, &mut marks);
                }
            }
        }
    }
    let skip = marks.len().saturating_sub(MAX_MARKS);
    marks.split_off(skip)
}

/// The candidates the root holds after `plan`: the plan's, when it changes them, else what the root held. A node the
/// plan removes takes the candidates it owned with it, whoever removes it. For a person's own forget it also takes
/// the candidate of the same kind, name and owner, as marks do: what a person deleted is not held for a later message
/// to bring back. A removal by another origin leaves the signals of a candidate alone. The newest [`MAX_CANDIDATES`].
fn candidates_after(schema: &Schema, stored: &Stored, plan: &Plan) -> Vec<Candidate> {
    let mut held = plan
        .candidates
        .clone()
        .unwrap_or_else(|| stored.root.candidates.clone());
    let forget = matches!(plan.origin, Origin::Subject { .. });
    for step in &plan.steps {
        let Change::RemoveEntity { entity } = &step.change else {
            continue;
        };
        for removed in with_owned(stored, entity) {
            held.retain(|candidate| candidate.owner.as_ref() != Some(&removed));
            if !forget {
                continue;
            }
            let Some(node) = stored.facts.iter().find(|node| node.node_key == removed.0) else {
                continue;
            };
            let Ok(fact) = fact_of(schema, node) else {
                continue;
            };
            let Some(kind) = fact.category.kind(schema) else {
                continue;
            };
            let Some(key) = Mark::identity(kind.key, &fact.value) else {
                continue;
            };
            let owner = node
                .payload
                .as_ref()
                .and_then(|payload| payload.get(OWNER))
                .and_then(serde_json::Value::as_str)
                .map(|owner| NodeKey(owner.to_owned()));
            held.retain(|candidate| {
                candidate.kind != fact.category.name()
                    || candidate.key != key
                    || candidate.owner != owner
            });
        }
    }
    let skip = held.len().saturating_sub(MAX_CANDIDATES);
    held.split_off(skip)
}

/// Add to `marks` one for each message the removed stored `node` was learned from.
fn marks_of(schema: &Schema, node: &NodeView, marks: &mut Vec<Mark>) {
    let Ok(fact) = fact_of(schema, node) else {
        return;
    };
    let Some(kind) = fact.category.kind(schema) else {
        return;
    };
    let Some(key) = Mark::identity(kind.key, &fact.value) else {
        return;
    };
    let learned = node
        .payload
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .map(learned_of)
        .unwrap_or_default();
    for place in learned {
        let Some(message) = place.message else {
            continue;
        };
        let mark = Mark {
            kind: fact.category.name().to_owned(),
            key: key.clone(),
            tool: place.tool,
            message,
        };
        if !marks.contains(&mark) {
            marks.push(mark);
        }
    }
}

/// One plan's ingest, and the removals the root lists after it.
struct Batch {
    request: IngestRequest,
    listed: BTreeSet<NodeKey>,
    /// The link edges to delete once the ingest has committed.
    unlinks: BTreeSet<String>,
}

/// How many facts a root's removal deletes at once.
const ROOT_DELETES: usize = 4;

/// How many call timeouts all the deletes of a root's removal may take.
const ROOT_DELETE_CALLS: u32 = 6;

/// The removals the root still lists whose fact is live. One whose fact is
/// gone is done and drops off the list. Only a live fact of this root is
/// ever removed, so a key that is not one of its facts is never deleted.
fn pending(stored: &Stored) -> BTreeSet<NodeKey> {
    stored
        .facts
        .iter()
        .filter(|node| stored.root.removals.contains(node.node_key.as_str()))
        .map(|node| NodeKey(node.node_key.clone()))
        .collect()
}

/// The ingest of `plan` on the profile it was built on: its fact nodes, their
/// edges from the root, and the root with the next version and every removal
/// still to run.
///
/// # Errors
///
/// [`DomainError::ProfileFull`] when the new facts would pass `max_facts`;
/// internal when the plan removes a key that is no live fact of the profile,
/// or a fact or the root cannot be built.
fn batch(
    stored: &Stored,
    subject: &SubjectKey,
    plan: &Plan,
    versions: &dyn ProfileVersion,
    max_facts: usize,
    now: OffsetDateTime,
    schema: &Schema,
) -> Result<Batch, DomainError> {
    let live: BTreeSet<&str> = stored
        .facts
        .iter()
        .map(|node| node.node_key.as_str())
        .collect();

    // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-pending
    let mut listed = pending(stored);
    // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-pending

    // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-batch
    let root = stored.key.clone();
    let prefix = SchemaPrefix::of(subject.subject_id);
    let Changes {
        mut nodes,
        added,
        edges,
        removals,
        unlinks,
    } = changes(plan, stored, now, schema, &prefix)?;
    if let Some(key) = removals.iter().find(|key| !live.contains(key.0.as_str())) {
        return Err(DomainError::internal(format!(
            "the plan removes {}, which is not a fact of the profile it was built on",
            key.0
        )));
    }
    // A fact listed for removal still counts until its delete has run, so a
    // profile never grows past what one read takes, even when deletes fail.
    let facts = live.len() + added;
    if facts > max_facts {
        return Err(DomainError::ProfileFull(FullProfile {
            subject: *subject,
            facts: FactCount::WouldHold(facts),
            limit: max_facts,
        }));
    }
    listed.extend(removals);
    let root_now = Root {
        removals: listed,
        marks: marks_after(schema, stored, plan),
        candidates: candidates_after(schema, stored, plan),
    };
    let payload = root_now.payload(subject.subject_id, versions, versions.next(stored.version)?)?;
    nodes.push(NodeSpec {
        node_key: root.0,
        type_id: PROFILE_ROOT_TYPE.to_owned(),
        name: None,
        payload: Some(payload),
        expected_version: Some(versions.expected(stored.version)?),
    });
    Ok(Batch {
        request: IngestRequest {
            nodes,
            edges,
            options: IngestOptions::default(),
            replace_scope: None,
            idempotency_key: Some(Uuid::now_v7().to_string()),
        },
        listed: root_now.removals,
        unlinks,
    })
    // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-batch
}

impl GraphPlanWriter {
    /// The profile as graph storage holds it now.
    async fn read(
        &self,
        ctx: &SecurityContext,
        subject: &ContextSubject,
        schema: &Schema,
    ) -> Result<Stored, DomainError> {
        read_stored(
            self.ports.client.as_ref(),
            self.ports.version.as_ref(),
            self.ports.generations.as_ref(),
            self.timeout,
            ctx,
            subject,
            schema,
        )
        .await
    }

    /// A compare-and-set refused after a read that matched the plan. Every
    /// write of Construct's moves the counter, so a moved counter is another
    /// write, a conflict. A counter that has not moved is a defect: the root
    /// was written outside Construct, so every later write is refused too, or a
    /// key a new fact claims is already held. A key held by a removed node
    /// has a reason of its own (`NODE_KEY_TOMBSTONED`) and does not come here.
    async fn refused(
        &self,
        ctx: &SecurityContext,
        subject: &ContextSubject,
        schema: &Schema,
        expected: Option<u64>,
    ) -> Result<Written, DomainError> {
        let now = self.read(ctx, subject, schema).await?;
        if now.version == expected {
            return Err(DomainError::internal(format!(
                "graph storage refused the write of profile root {} while its counter \
                 {expected:?} did not move: the root was written outside Construct, or a key a new fact \
                 claims is already held",
                now.key.0
            )));
        }
        let now = now.version;
        tracing::warn!(
            expected = ?expected,
            stored = ?now,
            "the profile changed between its read and its write"
        );
        Ok(Written::Conflict)
    }
}

#[async_trait]
impl PlanWriter for GraphPlanWriter {
    /// Reads the profile, builds the plan's one ingest, reads the person's schema once more and answers a conflict
    /// when it changed since the write began, sends the ingest and runs the cleanup, every graph storage call by
    /// `deadline`.
    #[tracing::instrument(skip_all, fields(tenant_id = %plan.tenant_id, subject_id = %plan.subject_id))]
    async fn write_by(
        &self,
        ctx: &SecurityContext,
        plan: &Plan,
        deadline: Instant,
    ) -> Result<Written, DomainError> {
        if plan.stores_nothing() {
            return Ok(Written::Stored);
        }
        let subject = subject_in_context(
            ctx,
            SubjectKey {
                tenant_id: plan.tenant_id,
                subject_id: plan.subject_id,
            },
        )?;
        let schema = by(deadline, self.schemas.schema(*subject.key())).await?;
        by(
            deadline,
            self.ports.types.ensure(ctx, plan.subject_id, &schema),
        )
        .await?;

        // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-read-root
        let stored = by(deadline, self.read(ctx, &subject, &schema)).await?;
        let expected = stored.version;
        if expected != plan.profile_version {
            tracing::debug!(
                stored = ?expected,
                planned = ?plan.profile_version,
                "the plan was built on an older profile"
            );
            return Ok(Written::Conflict);
        }
        if removes_a_live_orphan(plan, &stored, &schema) {
            tracing::debug!(
                "a node the plan removes as an orphan is live again: its kind was added back"
            );
            return Ok(Written::Conflict);
        }
        // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-read-root
        // A plan without steps and candidates whose other writes would change nothing has nothing to store.
        if plan.steps.is_empty() && plan.candidates.is_none() {
            let (nodes, unlinks) = side_writes(plan, &stored, &Changes::default());
            if nodes.is_empty() && unlinks.is_empty() {
                return Ok(Written::Stored);
            }
        }
        // A profile may be the tenant's only data: every write notes the
        // tenant before it stores, so retention sweeps whatever any caller
        // stores, a profile created before tenants were noted included. The
        // store keeps the tenants it noted, so this costs one insert per
        // tenant and process.
        by(deadline, self.ports.tenants.note(plan.tenant_id)).await?;

        let build = |stored: &Stored| {
            batch(
                stored,
                subject.key(),
                plan,
                self.ports.version.as_ref(),
                self.max_facts,
                OffsetDateTime::now_utc(),
                &schema,
            )
        };
        let Batch {
            request,
            listed,
            unlinks,
        } = match build(&stored) {
            // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-full
            // Facts listed for removal count until their delete has run, and
            // only a stored write runs it. Run those deletes now and build
            // once more, so failed deletes do not keep the profile full.
            Err(DomainError::ProfileFull(full)) => {
                let waiting = pending(&stored);
                if waiting.is_empty() {
                    return Err(DomainError::ProfileFull(full));
                }
                self.remove(ctx, &waiting, deadline).await;
                let stored = by(deadline, self.read(ctx, &subject, &schema)).await?;
                if stored.version != expected {
                    return Ok(Written::Conflict);
                }
                build(&stored)?
            }
            // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-full
            // A link or an entity of a kind the schema has lost since the plan was built: the caller plans again on
            // it. Other errors stay errors.
            Err(DomainError::Internal(reason))
                if reason.starts_with(UNKNOWN_LINK_KIND)
                    || reason.starts_with(UNKNOWN_ENTITY_KIND) =>
            {
                tracing::debug!(%reason, "the plan was built on a schema that had the kind");
                return Ok(Written::Conflict);
            }
            built => built?,
        };
        // The schema the write was built on must still be the person's: a change that stored its schema meanwhile
        // may have removed a kind of this plan, and the write would keep a node that no read shows. The caller
        // plans again on the new schema. A change landing after this check leaves such a node hidden, as any
        // node of a removed kind is, until the next change, an erasure or the retention period sweeps it (a change that
        // adds the kind back first shows it again). The same window holds for a plan that removes orphans: once its
        // ingest has committed, the root lists the nodes as removed and no read shows them, so deleting them
        // afterwards only finishes what the commit declared. Graph storage's ingest has no schema condition to close
        // the window with.
        let current = by(deadline, self.schemas.schema(*subject.key())).await?;
        if *current != *schema {
            tracing::debug!("the person's schema changed while the write was built");
            return Ok(Written::Conflict);
        }
        match self.ingest(ctx, request, deadline).await? {
            Written::Stored => {
                // @cpt-begin:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-cleanup
                // Committed: every listed fact is already left out of reads, so
                // a removal that fails now is finished by a later write.
                self.remove(ctx, &listed, deadline).await;
                let unlinked = self.unlink(ctx, &unlinks, deadline).await;
                // @cpt-end:cpt-cf-construct-algo-profile-writer-write:p1:inst-write-cleanup
                if !unlinked && !plan.forgetting.records.is_empty() {
                    return Err(DomainError::Unavailable(
                        "the write landed, but links of the forgotten records stay".to_owned(),
                    ));
                }
                Ok(Written::Stored)
            }
            Written::Conflict => by(deadline, self.refused(ctx, &subject, &schema, expected)).await,
        }
    }
}

/// @cpt-dod:cpt-cf-construct-dod-erasure-root:p1
#[async_trait]
impl ProfileRoots for GraphPlanWriter {
    #[tracing::instrument(skip_all, fields(tenant_id = %key.tenant_id, subject_id = %key.subject_id))]
    async fn remove_root(
        &self,
        ctx: &SecurityContext,
        key: SubjectKey,
        generation: u64,
    ) -> Result<RootRemoval, DomainError> {
        // @cpt-begin:cpt-cf-construct-algo-erasure-erase:p1:inst-erase-root
        let subject = subject_in_context(ctx, key)?;
        // The root of the generation asked for, not the current one: once
        // another run finished the erasure, the current root is a new
        // profile's.
        let schema = self.schemas.schema(key).await?;
        let stored = read_generation(
            self.ports.client.as_ref(),
            self.ports.version.as_ref(),
            generation,
            self.timeout,
            ctx,
            &subject,
            &schema,
        )
        .await?;
        if stored.version.is_none() {
            return Ok(RootRemoval::Gone);
        }
        // A fact the root does not list for removal is live: a write landed
        // after the facts were removed, and they are removed again first.
        let left = stored
            .facts
            .iter()
            .filter(|node| !stored.root.removals.contains(node.node_key.as_str()))
            .count();
        if left > 0 {
            return Ok(RootRemoval::FactsLeft(left));
        }
        // The root is the only record of the listed facts whose delete has
        // not run, so every one of them is deleted before the root is: a few
        // at once, and all within one bound, so a long list cannot hold the
        // erasure. What is deleted stays deleted; the next run does the rest.
        let listed = pending(&stored);
        let deletes = stream::iter(listed.iter().map(Ok))
            .try_for_each_concurrent(ROOT_DELETES, |key| self.ports.removal.remove(ctx, key));
        let limit = self.timeout.saturating_mul(ROOT_DELETE_CALLS);
        tokio::time::timeout(limit, deletes).await.map_err(|_| {
            DomainError::Unavailable(format!(
                "the {} facts profile root {} lists for removal were not deleted within \
                     {limit:?}; the erasure runs again",
                listed.len(),
                stored.key.0
            ))
        })??;
        bounded(
            self.timeout,
            &format!("removal of profile root {}", stored.key.0),
            self.ports.client.delete_node(ctx, &stored.key.0),
        )
        .await?;
        Ok(RootRemoval::Removed)
        // @cpt-end:cpt-cf-construct-algo-erasure-erase:p1:inst-erase-root
    }
}
