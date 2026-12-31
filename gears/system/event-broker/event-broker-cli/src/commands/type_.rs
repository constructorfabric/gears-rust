//! `eventctl type ...`: the broker's event types and the registry's schemas.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::EventBrokerError;
use event_broker_sdk::EventTypeQuery;
use event_broker_sdk::GtsInstanceId;
use event_broker_sdk::GtsTypeId;
use event_broker_sdk::Topic;
use event_broker_sdk::TopicQuery;
use event_broker_sdk::models::EventType;
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::SecurityContext;
use types_registry_sdk::FieldSelection;
use types_registry_sdk::ListEntitiesRequest;
use types_registry_sdk::Projection;
use types_registry_sdk::ReadOptions;
use types_registry_sdk::TypesRegistryApiExt;
use types_registry_sdk::TypesRegistryApiRestClient;

use crate::cli::{TypeDescribeSource, TypeListSource, TypeVerb, ValidateArgs};
use crate::context::{ReadCappedError, ResolveError, ResolvedContext, read_capped};
use crate::exit::{BrokerFailure, CliError, StdoutWriteError};
use crate::output::{
    JoinedListing, JoinedRow, RegistryDetail, RegistryListing, TypeDetail, TypeListing, TypeRow,
    escape_del_and_c1,
};
use crate::produce::event_input::{EventDefaults, EventInput, InputError, ProduceScope};
use crate::produce::line_reader::{LineItem, LineReader, MAX_LINE_BYTES};
use crate::produce::type_directory::TypeDirectory;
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
    /// [`CliError`] as the verb's own [`Self::list`], [`Self::describe`] or
    /// [`Self::validate`].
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
            TypeVerb::Validate { args } => self.validate(&args, out).await,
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
                            .map_err(registry_error)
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
                            .map_err(registry_error)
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
                            .map_err(registry_error)
                    })
                    .await?;
                let text = RegistryDetail::from(&schema).render(self.context.output())?;
                write_out(text, out).await
            }
        }
    }

    /// `type validate`: one event body, or stdin lines one body per line,
    /// checked the way `produce` checks it locally, with each event's `data`
    /// validated against its type's `data_schema` the way the SDK producer
    /// validates it. Nothing is published. One row per event on `out`,
    /// written and flushed as it is decided. The run exits 7 when any row
    /// reported a failing event.
    ///
    /// # Errors
    ///
    /// [`CliError::Input`] when a body is refused (the run stops there, rows
    /// already written stand); [`CliError::Broker`] when the type read fails
    /// or a schema does not compile; [`CliError::ValidateMismatch`] when any
    /// row reported a failing event; [`CliError::Output`] when `out` cannot
    /// be written.
    async fn validate(
        &self,
        args: &ValidateArgs,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), CliError> {
        let broker: Arc<dyn EventBrokerApi> = Arc::new(self.context.broker().connect()?);
        let run = ValidateRun::new(
            broker,
            self.security_context()?,
            EventDefaults {
                subject_tenant: self.context.identity().tenant(),
                subject_owner: self.context.identity().subject(),
                scope: ProduceScope::AsGiven,
            },
        );
        match args.data.as_deref() {
            Some(data) => validate_one(&body_text(data)?, out, run).await?,
            None => validate_lines(tokio::io::stdin(), out, run).await?,
        }
        Ok(())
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

/// One row of `type validate` output, in wire order: the line, whether the
/// event passed, and the pointer and keyword of the failure when it did not.
#[derive(Debug, Serialize)]
struct ValidateRow<'a> {
    line: u64,
    valid: bool,
    pointer: &'a str,
    keyword: Option<&'a str>,
}

/// The state one `type validate` run carries between events: the type
/// directory, the principal its reads run as, the defaults the bodies'
/// absent members are filled from, and whether any row failed.
struct ValidateRun {
    directory: TypeDirectory,
    ctx: SecurityContext,
    defaults: EventDefaults,
    failed: bool,
}

impl ValidateRun {
    /// Builds a run over `broker`, checking as `ctx` and filling absent body
    /// members from `defaults`.
    fn new(broker: Arc<dyn EventBrokerApi>, ctx: SecurityContext, defaults: EventDefaults) -> Self {
        Self {
            directory: TypeDirectory::new(broker),
            ctx,
            defaults,
            failed: false,
        }
    }

    /// Checks one event body against its type's schema and writes its row to
    /// `out`: the local checks `produce` runs first (a refusal ends the run
    /// through `?`), then the event's `data` against the type's
    /// `data_schema`. A body with no `data` member is valid with nothing to
    /// validate; a type the broker does not report is a failing row the run
    /// goes on from.
    ///
    /// # Errors
    ///
    /// [`CliError::Input`] when the body is refused; [`CliError::Broker`]
    /// when the type read fails or the schema does not compile;
    /// [`CliError::Output`] when `out` cannot be written.
    async fn event<W: AsyncWrite + Unpin>(
        &mut self,
        line: u64,
        body: &str,
        out: &mut W,
    ) -> Result<(), CliError> {
        let input = EventInput::parse(body)?;
        let event = input.into_event(&self.defaults)?;
        let Some(data) = event.data() else {
            return self.row(line, true, "", None, out).await;
        };
        let Some(event_type) = self
            .directory
            .schema_of(&self.ctx, event.event_type())
            .await?
        else {
            self.failed = true;
            return self
                .row(line, false, "", Some("unresolved_type"), out)
                .await;
        };
        let validator = jsonschema::validator_for(&event_type.data_schema).map_err(|error| {
            EventBrokerError::Internal(format!("compile schema for {}: {error}", event_type.id))
        })?;
        let Some(failure) = validator.iter_errors(data).next() else {
            return self.row(line, true, "", None, out).await;
        };
        self.failed = true;
        // The pointer is the jsonschema instance path inside `data`, prefixed
        // with `/data`; the raw error text is never used, since it carries
        // the value.
        let pointer = format!("/data{}", failure.instance_path().as_str());
        let keyword = failure.kind().keyword();
        self.row(line, false, &pointer, Some(keyword), out).await
    }

    /// Writes one row to `out` and flushes it.
    ///
    /// # Errors
    ///
    /// [`CliError::Render`] when the row does not serialize, which no
    /// four-field struct does: a broken internal invariant;
    /// [`CliError::Output`] when `out` cannot be written.
    async fn row<W: AsyncWrite + Unpin>(
        &self,
        line: u64,
        valid: bool,
        pointer: &str,
        keyword: Option<&str>,
        out: &mut W,
    ) -> Result<(), CliError> {
        let rendered = serde_json::to_string(&ValidateRow {
            line,
            valid,
            pointer,
            keyword,
        })
        .map_err(CliError::Render)?;
        write_out(format!("{}\n", escape_del_and_c1(&rendered)), out).await
    }
}

/// The run's end from its rows: the mismatch error when any row failed.
fn end_of(run: &ValidateRun) -> Result<(), CliError> {
    if run.failed {
        return Err(CliError::ValidateMismatch);
    }
    Ok(())
}

/// The single form: the whole `--data` body is one event, line 1.
///
/// # Errors
///
/// [`CliError`] as [`ValidateRun::event`], then [`CliError::ValidateMismatch`]
/// when the row failed.
async fn validate_one<W: AsyncWrite + Unpin>(
    body: &str,
    out: &mut W,
    mut run: ValidateRun,
) -> Result<(), CliError> {
    run.event(1, body, out).await?;
    end_of(&run)
}

/// The stdin form: one event body per line, the reader the produce pipe
/// uses. A refused line ends the run; rows already written stand.
///
/// # Errors
///
/// [`CliError::Input`] when a line is refused or over the cap;
/// [`CliError::Reader`] when the read from stdin fails; [`CliError`] as
/// [`ValidateRun::event`]; [`CliError::ValidateMismatch`] when any row
/// failed.
async fn validate_lines<R: tokio::io::AsyncRead + Unpin + Send + 'static, W: AsyncWrite + Unpin>(
    input: R,
    out: &mut W,
    mut run: ValidateRun,
) -> Result<(), CliError> {
    let (mailbox, mut items) = mpsc::channel(1);
    let reader = tokio::spawn(LineReader::new(input, mailbox).run());
    while let Some(item) = items.recv().await {
        match item {
            LineItem::Line { number, text } => run.event(number, &text, out).await?,
            LineItem::TooLong { number } => {
                return Err(CliError::Input(InputError::LineTooLong {
                    line: number,
                    max: MAX_LINE_BYTES,
                }));
            }
            LineItem::NotUtf8 { number } => {
                return Err(CliError::Input(InputError::LineNotUtf8 { line: number }));
            }
            LineItem::ReadFailed { number } => {
                return Err(CliError::Reader(format!(
                    "line {number}: the read from stdin failed"
                )));
            }
        }
    }
    // End of input: a reader that died without posting its line never reads
    // as one.
    match reader.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(CliError::Reader(format!(
                "the read from stdin failed ({})",
                error.kind()
            )));
        }
        Err(_) => {
            return Err(CliError::Reader(
                "the reader reading stdin failed".to_owned(),
            ));
        }
    }
    end_of(&run)
}

/// The event body of one `type validate --data`: the value, or the contents
/// of the file an `@FILE` value names, capped like every local read.
///
/// # Errors
///
/// [`CliError::Usage`] when the file cannot be read or is over the cap.
fn body_text(data: &str) -> Result<String, CliError> {
    let Some(path) = data.strip_prefix('@') else {
        return Ok(data.to_owned());
    };
    read_capped(Path::new(path)).map_err(|error| match error {
        ReadCappedError::Io(error) => CliError::Usage(format!(
            "cannot read the event body file {path}: {}",
            error.kind()
        )),
        ReadCappedError::TooLarge => CliError::Usage(format!(
            "the event body file {path} is larger than the 1 MiB cap"
        )),
    })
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

/// A registry failure as the broker error a [`BrokerFailure`] carries: kept
/// whole, never read as a broker answer, so a registry's throttling does not
/// name a broker resource or lose its retry hint on the way out.
fn registry_error(canonical: CanonicalError) -> EventBrokerError {
    EventBrokerError::Other { canonical }
}
