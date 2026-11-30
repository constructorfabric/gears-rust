use std::sync::Arc;

use async_trait::async_trait;
use construct_sdk::linked_schema::Schema;
use toolkit_security::AccessScope;

use crate::domain::error::DomainError;
use crate::domain::profile_schema::SchemaEffects;
use crate::domain::profile_writes::{ProfileWrites, WriteError};
use crate::domain::review_queue::{ReviewQueueEvents, ReviewRequests, Sweep, close_orphaned};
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
        let forgotten = self
            .writes
            .forget_orphans(&construct, key, self.writes.deadline())
            .await
            .map_err(|error| match error {
                WriteError::NotWritten(error) | WriteError::MaybeWritten(error) => error,
            })?;
        // The nodes are gone as after the person's own delete, which closes the open review requests on every node
        // it removes: a request left open would keep listing the flagged value to the tenant's reviewers. This also
        // closes the requests on nodes an earlier removal left hidden, and it runs again with every change, so a
        // failed close is finished by the empty change that finishes the removal. Read as the gear, for the person:
        // the owner has been checked.
        close_orphaned(
            self.requests.as_ref(),
            self.events.as_ref(),
            &self.writes,
            &AccessScope::allow_all(),
            key,
            Sweep {
                by: key.subject_id,
                except: None,
                removed_now: &[],
            },
        )
        .await?;
        Ok(forgotten)
    }
}
