use std::sync::Arc;

use async_trait::async_trait;
use construct_sdk::linked_schema::Schema;
use toolkit_security::AccessScope;

use crate::domain::error::DomainError;
use crate::domain::plan::NodeKey;
use crate::domain::profile_schema::SchemaEffects;
use crate::domain::profile_writes::{ProfileWrites, WriteError};
use crate::domain::review_queue::{
    OutsideChange, ReviewOutcome, ReviewQueueEvents, ReviewRequests, Sweep, close_on_change,
    close_orphaned,
};
use crate::domain::subject_settings::SubjectKey;
use crate::infra::storage::graph::types::GraphTypes;

/// [`SchemaEffects`] in graph storage: the types are registered as Construct, and the nodes of a removed kind are
/// removed the way the person's own forget removes them.
pub struct GraphSchemaEffects {
    types: Arc<GraphTypes>,
    writes: Arc<ProfileWrites>,
    requests: Arc<dyn ReviewRequests>,
    events: Arc<dyn ReviewQueueEvents>,
}

impl GraphSchemaEffects {
    #[must_use]
    pub fn new(
        types: Arc<GraphTypes>,
        writes: Arc<ProfileWrites>,
        requests: Arc<dyn ReviewRequests>,
        events: Arc<dyn ReviewQueueEvents>,
    ) -> Self {
        Self {
            types,
            writes,
            requests,
            events,
        }
    }
}

#[async_trait]
impl SchemaEffects for GraphSchemaEffects {
    async fn register(&self, key: SubjectKey, schema: &Schema) -> Result<(), DomainError> {
        let (construct, _) = self.writes.construct(key.tenant_id).await?;
        self.types
            .ensure(&construct, key.subject_id, schema)
            .await
            .map_err(|error| match error {
                // A refusal is the answer to the host; the reason is graph storage's.
                DomainError::Internal(reason) => DomainError::InvalidValue {
                    field: "schema",
                    rule: reason,
                },
                other => other,
            })
    }

    async fn forget(&self, key: SubjectKey) -> Result<usize, DomainError> {
        let (construct, _) = self.writes.construct(key.tenant_id).await?;
        // The open review requests on the nodes the schema has no kind for close first, as after the person's own
        // delete: a request left open would keep listing the flagged value to the tenant's reviewers. Those nodes
        // are hidden from every read already, so they are not live and their requests are found. Done before the
        // nodes are forgotten, a failed close leaves the nodes in place: the next change finds them again, closes,
        // forgets and counts them, so the count is not lost. The close also reaches the requests on nodes an
        // earlier removal left hidden. Read as the gear, for the person: the owner has been checked.
        let scope = AccessScope::allow_all();
        // The nodes the removal takes with the orphans, however deep, are live nodes of kinds the schema still has,
        // owned by an orphan: they go with it, so their requests close too. The set follows the owner relation the
        // writer deletes by.
        let facts = self.writes.facts(key).await?;
        let mut going: Vec<NodeKey> = facts
            .orphans
            .iter()
            .map(|orphan| orphan.node_key.clone())
            .collect();
        let orphans = going.len();
        let mut at = 0;
        while at < going.len() {
            let parent = going[at].clone();
            for child in facts
                .facts
                .iter()
                .filter(|fact| fact.owner.as_ref() == Some(&parent))
            {
                if !going.contains(&child.node_key) {
                    going.push(child.node_key.clone());
                }
            }
            at += 1;
        }
        let mut failed = None;
        for node in going.iter().skip(orphans) {
            let change = OutsideChange {
                by: key.subject_id,
                outcome: ReviewOutcome::Deleted,
                changed: true,
            };
            if let Err(error) = close_on_change(
                self.requests.as_ref(),
                self.events.as_ref(),
                &self.writes,
                &scope,
                key,
                node,
                change,
            )
            .await
            {
                tracing::warn!(%error, node = %node.0, "construct: a request on a node the removal takes was not closed");
                failed.get_or_insert(error);
            }
        }
        let swept = close_orphaned(
            self.requests.as_ref(),
            self.events.as_ref(),
            &self.writes,
            &scope,
            key,
            Sweep {
                by: key.subject_id,
                except: None,
                removed_now: &[],
            },
        )
        .await;
        if let Some(error) = failed {
            return Err(error);
        }
        swept?;
        self.writes
            .forget_orphans(&construct, key, self.writes.deadline())
            .await
            .map_err(|error| match error {
                WriteError::NotWritten(error) | WriteError::MaybeWritten(error) => error,
            })
    }
}
