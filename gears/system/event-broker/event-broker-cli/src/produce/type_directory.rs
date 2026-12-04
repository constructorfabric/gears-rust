//! The pipe form's topic resolution: maps each event type to the batch key
//! its `topic` trait names, once per type per run.

use std::collections::HashMap;
use std::sync::Arc;

use event_broker_sdk::api::EventBrokerApi;
use event_broker_sdk::models::EventType;
use event_broker_sdk::models::EventTypeQuery;
use event_broker_sdk::{EventBrokerError, GtsInstanceId, GtsTypeId};
use toolkit_security::SecurityContext;

/// What decides that two events may share a batch: the topic their type's
/// `topic` trait names, or the type itself when no topic resolved. A type
/// belongs to exactly one topic, so the topic is a sound key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchKey {
    /// The topic the event type's `topic` trait names.
    Topic(GtsInstanceId),
    /// The type id of a type the broker does not report: its events go out in
    /// their own batch, and the broker's publish answer is the outcome.
    Unresolved(GtsTypeId),
}

/// Resolves each event type to the topic its `topic` trait names, once per
/// type per run. It never decides the error for an unreported type: that
/// answer comes from the broker's publish.
pub struct TypeDirectory {
    broker: Arc<dyn EventBrokerApi>,
    types: HashMap<GtsTypeId, Option<EventType>>,
}

impl std::fmt::Debug for TypeDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypeDirectory")
            .field("broker", &format!("{:p}", Arc::as_ptr(&self.broker)))
            .field("resolved_types", &self.types.len())
            .finish()
    }
}

impl TypeDirectory {
    /// Builds a directory over `broker`.
    #[must_use]
    pub fn new(broker: Arc<dyn EventBrokerApi>) -> Self {
        Self {
            broker,
            types: HashMap::new(),
        }
    }

    /// The batch key of `event_type`: one `list_event_types` read filtered on
    /// the type id per distinct type, then cached for the run. A non-empty
    /// page names the type's topic; an empty page leaves the type unresolved.
    ///
    /// # Errors
    ///
    /// The broker's error when the read fails; the run ends.
    pub async fn batch_key(
        &mut self,
        ctx: &SecurityContext,
        event_type: &GtsTypeId,
    ) -> Result<BatchKey, EventBrokerError> {
        match self.schema_of(ctx, event_type).await? {
            Some(resolved) => Ok(BatchKey::Topic(resolved.topic)),
            None => Ok(BatchKey::Unresolved(event_type.clone())),
        }
    }

    /// The event type the broker reports for `event_type`, or `None` when its
    /// page came back empty: not registered, not loaded yet, or not visible to
    /// the caller. One `list_event_types` read filtered on the type id per
    /// distinct type, then cached for the run.
    ///
    /// # Errors
    ///
    /// The broker's error when the read fails; the run ends.
    pub async fn schema_of(
        &mut self,
        ctx: &SecurityContext,
        event_type: &GtsTypeId,
    ) -> Result<Option<EventType>, EventBrokerError> {
        if let Some(resolved) = self.types.get(event_type) {
            return Ok(resolved.clone());
        }
        // One filtered read per distinct type; walking pages is #6216's.
        let page = self
            .broker
            .list_event_types(ctx, EventTypeQuery::new().id(event_type.clone()))
            .await?;
        let resolved = page.items.into_iter().next();
        self.types.insert(event_type.clone(), resolved.clone());
        Ok(resolved)
    }
}

#[cfg(test)]
#[path = "type_directory_tests.rs"]
pub(crate) mod tests;
