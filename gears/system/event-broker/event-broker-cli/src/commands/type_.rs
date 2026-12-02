//! `eventctl type ...`: the broker's event types and the registry's schemas.

use std::collections::HashSet;

use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::EventBrokerError;
use event_broker_sdk::EventTypeQuery;
use event_broker_sdk::GtsInstanceId;
use event_broker_sdk::GtsTypeId;
use event_broker_sdk::Topic;
use event_broker_sdk::TopicQuery;
use event_broker_sdk::models::EventType;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::SecurityContext;
use types_registry_sdk::FieldSelection;
use types_registry_sdk::ListEntitiesRequest;
use types_registry_sdk::Projection;
use types_registry_sdk::ReadOptions;
use types_registry_sdk::TypesRegistryApiExt;
use types_registry_sdk::TypesRegistryApiRestClient;

use crate::cli::{TypeDescribeSource, TypeListSource, TypeVerb};
use crate::context::ResolveError;
use crate::context::ResolvedContext;
use crate::exit::{BrokerFailure, CliError, StdoutWriteError};
use crate::output::{
    JoinedListing, JoinedRow, RegistryDetail, RegistryListing, TypeDetail, TypeListing, TypeRow,
};
use crate::transport::CallLog;

/// The `type` commands, run against one resolved context.
#[derive(Debug, Clone)]
pub struct TypeCommand {
    context: ResolvedContext,
    log: CallLog,
    debug: bool,
}

impl TypeCommand {
    /// The commands for `type`, logging each call when `debug` is on.
    #[must_use]
    pub fn new(context: ResolvedContext, debug: bool) -> Self {
        let log = CallLog::new(debug, context.broker());
        Self {
            context,
            log,
            debug,
        }
    }

    /// Runs one `type` verb against the resolved context, writing its result
    /// to `out` in the context's format and flushed.
    ///
    /// # Errors
    ///
    /// [`CliError`] as the verb's own [`Self::list`] or [`Self::describe`].
    pub async fn run(
        self,
        verb: TypeVerb,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        match verb {
            TypeVerb::List { topic, source } => {
                let source = source.unwrap_or(TypeListSource::Broker);
                self.list(TopicFilter::from(topic), source, out).await
            }
            TypeVerb::Describe { id, source } => {
                let source = source.unwrap_or(TypeDescribeSource::Broker);
                self.describe(&id, source, out).await
            }
        }
    }

    /// `type list`: the event types the broker lists for the caller, all
    /// pages, filtered to one topic when the filter names one; or, with
    /// `--source registry`, the schemas registered in the types registry; or,
    /// with `--source both`, the registered schemas each marked with whether
    /// the broker serves the type. Written to `out` in the context's format
    /// and flushed. A topic the filter names with no listed type is an empty
    /// list.
    ///
    /// # Errors
    ///
    /// [`CliError::Broker`] when the broker or the registry refuses or cannot
    /// be reached; [`CliError::Resolve`] when `--topic` meets a registry
    /// source, or no source set a registry; [`CliError::Output`] when `out`
    /// cannot be written.
    async fn list(
        &self,
        filter: TopicFilter,
        source: TypeListSource,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        if source != TypeListSource::Broker && filter != TopicFilter::All {
            return Err(ResolveError::TopicWithRegistrySource.into());
        }
        match source {
            TypeListSource::Broker => {
                let types = match filter.query() {
                    Some(query) => self.broker_types(query).await?,
                    // A `--topic` that names no GTS instance id selects the
                    // empty list an unknown topic string selects, with no
                    // request.
                    None => Vec::new(),
                };
                let rows: Vec<TypeRow> = types.iter().map(TypeRow::from).collect();
                let text = TypeListing::from(rows.as_slice()).render(self.context.output())?;
                write_out(text, out).await
            }
            TypeListSource::Registry => {
                let (client, log) = self.registry()?;
                let ctx = self.security_context()?;
                let schemas = log
                    .call("list_type_schemas", async {
                        client
                            .list_type_schemas(&ctx, ListEntitiesRequest::new())
                            .await
                            .map_err(EventBrokerError::from)
                    })
                    .await?;
                let text =
                    RegistryListing::from(schemas.as_slice()).render(self.context.output())?;
                write_out(text, out).await
            }
            TypeListSource::Both => {
                let (client, log) = self.registry()?;
                let ctx = self.security_context()?;
                let schemas = log
                    .call("list_type_schemas", async {
                        client
                            .list_type_schemas(&ctx, ListEntitiesRequest::new())
                            .await
                            .map_err(EventBrokerError::from)
                    })
                    .await?;
                let types = self.broker_types(EventTypeQuery::new()).await?;
                let served: HashSet<String> = types.iter().map(|t| t.id.to_string()).collect();
                let rows = schemas
                    .iter()
                    .map(|schema| {
                        JoinedRow::new(schema, served.contains(&schema.type_id.to_string()))
                    })
                    .collect();
                let text = JoinedListing::new(rows).render(self.context.output())?;
                write_out(text, out).await
            }
        }
    }

    /// `type describe`: one event type by id, with its payload schema, from
    /// the broker; or, with `--source registry`, the registered schema with
    /// its admission metadata. Written to `out` in the context's format and
    /// flushed. A broker id the broker does not list is the SDK's not-found,
    /// which exits 5; a registry id that is absent exits 5 and one that is
    /// not a GTS id exits 7, both the registry's own contract.
    ///
    /// # Errors
    ///
    /// [`CliError::Broker`] when the broker or the registry refuses or cannot
    /// be reached, a not-found id included; [`CliError::Resolve`] when no
    /// source set a registry; [`CliError::Output`] when `out` cannot be
    /// written.
    async fn describe(
        &self,
        id: &str,
        source: TypeDescribeSource,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        match source {
            TypeDescribeSource::Broker => {
                let Some(query) = event_type_query(id) else {
                    // Not a type id at all: the not-found the broker's own
                    // list would produce for it.
                    return Err(EventBrokerError::unknown_event_type(id).into());
                };
                let broker = self.context.broker().connect()?;
                let ctx = self.security_context()?;
                let page = self
                    .log
                    .call("list_event_types", broker.list_event_types(&ctx, query))
                    .await?;
                let Some(event_type) = page.items.first() else {
                    return Err(EventBrokerError::unknown_event_type(id).into());
                };
                let text = TypeDetail::from(event_type).render(self.context.output())?;
                write_out(text, out).await
            }
            TypeDescribeSource::Registry => {
                let (client, log) = self.registry()?;
                let ctx = self.security_context()?;
                let type_id = GtsTypeId::new(id);
                let options =
                    ReadOptions::new().with_projection(Projection::Select(FieldSelection::full()));
                let schema = log
                    .call("get_type_schema", async {
                        client
                            .get_type_schema(&ctx, &type_id, options)
                            .await
                            .map_err(EventBrokerError::from)
                    })
                    .await?;
                let text = RegistryDetail::from(&schema).render(self.context.output())?;
                write_out(text, out).await
            }
        }
    }

    /// The event types the broker lists for `query`, all pages, in page
    /// order: one `list_event_types` call per page, each page's cursor
    /// carried on the next request with the same filter.
    ///
    /// # Errors
    ///
    /// [`CliError::Broker`] when the broker refuses or cannot be reached, or
    /// [`CliError::SecurityContext`] when the caller's context cannot be
    /// built.
    async fn broker_types(&self, query: EventTypeQuery) -> Result<Vec<EventType>, CliError> {
        let broker = self.context.broker().connect()?;
        let ctx = self.security_context()?;
        let mut types = Vec::new();
        let mut query = query;
        loop {
            let page = self
                .log
                .call(
                    "list_event_types",
                    broker.list_event_types(&ctx, query.clone()),
                )
                .await?;
            types.extend(page.items);
            let Some(cursor) = page.next_cursor else {
                break;
            };
            query.cursor = Some(cursor);
        }
        Ok(types)
    }

    /// The principal the SDK calls run as.
    fn security_context(&self) -> Result<SecurityContext, CliError> {
        Ok(self
            .context
            .identity()
            .security_context(self.context.credential().bearer())?)
    }

    /// A registry client over the resolved registry endpoint, with the log
    /// the registry's calls write. A run with no registry setting cannot read
    /// one: that is a missing setting, a usage error.
    ///
    /// # Errors
    ///
    /// [`CliError::Resolve`] when no source set a registry; [`CliError::Broker`]
    /// when the HTTP client cannot be built.
    fn registry(&self) -> Result<(TypesRegistryApiRestClient, CallLog), CliError> {
        let registry = self
            .context
            .registry()
            .ok_or(CliError::Resolve(ResolveError::NoRegistry))?;
        let client = TypesRegistryApiRestClient::new(ClientConfig::new(registry.url())).map_err(
            |error| {
                CliError::Broker(BrokerFailure::from(EventBrokerError::from(
                    CanonicalError::service_unavailable()
                        .with_detail(format!("cannot build the registry client: {error}"))
                        .create(),
                )))
            },
        )?;
        Ok((client, CallLog::new(self.debug, registry)))
    }
}

/// Writes `text` to `out` and flushes.
async fn write_out(text: String, out: &mut (impl AsyncWrite + Unpin)) -> Result<(), CliError> {
    out.write_all(text.as_bytes())
        .await
        .map_err(StdoutWriteError::new)?;
    out.flush().await.map_err(StdoutWriteError::new)?;
    Ok(())
}

/// The topic filter of `type list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TopicFilter {
    /// Every type the broker lists.
    All,
    /// Only the types of one topic, named by the id form the broker reports.
    Topic(String),
}

impl From<Option<String>> for TopicFilter {
    fn from(topic: Option<String>) -> Self {
        match topic {
            Some(topic) => Self::Topic(topic),
            None => Self::All,
        }
    }
}

impl TopicFilter {
    /// The event-type query `type list` sends the broker for this filter:
    /// every listed type when no `--topic` is set, one topic's types
    /// otherwise. `None` when `--topic` is no GTS instance id: the run
    /// prints the empty list an unknown topic string selects, with no
    /// request.
    fn query(&self) -> Option<EventTypeQuery> {
        match self {
            Self::All => Some(EventTypeQuery::new()),
            Self::Topic(topic) => {
                Some(EventTypeQuery::new().topic(GtsInstanceId::try_new(topic).ok()?))
            }
        }
    }
}

/// The event-type query that selects one event type by id, the one request
/// `type describe` sends the broker. `None` when `id` is no GTS type id: the
/// run answers with the not-found the broker's own list would produce.
pub(super) fn event_type_query(id: &str) -> Option<EventTypeQuery> {
    Some(EventTypeQuery::new().id(GtsTypeId::try_new(id).ok()?))
}

/// The topic query that selects one topic by id, the one request `topic
/// describe` sends the broker. `None` when `id` is no GTS instance id.
pub(super) fn topic_query(id: &str) -> Option<TopicQuery> {
    Some(TopicQuery::new().id(GtsInstanceId::try_new(id).ok()?))
}

/// The rows of the types declared on `topic`, in broker order. A row carries
/// the REST field names and no `data_schema`; `describe` shows the schema.
pub(super) fn rows_of_topic(types: &[EventType], topic: &Topic) -> Vec<TypeRow> {
    types
        .iter()
        .filter(|event_type| event_type.topic == topic.id)
        .map(TypeRow::from)
        .collect()
}

#[cfg(test)]
#[path = "type_tests.rs"]
mod tests;
