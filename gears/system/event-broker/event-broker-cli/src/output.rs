//! How command results are written to stdout.

use event_broker_sdk::Topic;
use event_broker_sdk::models::EventType;
use serde::Serialize;
use time::OffsetDateTime;
use types_registry_sdk::LifecycleStatus;
use types_registry_sdk::Origin;
use types_registry_sdk::Ownership;
use types_registry_sdk::TypeSchema;
use unicode_width::UnicodeWidthStr;

use crate::context::{ContextFile, ResolvedContext};
use crate::signin::TokenSource;
use crate::transport::{BrokerEndpoint, RawBrokerUrl};

/// The stdout format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    /// Aligned columns for a person at a terminal.
    Table,
    /// One JSON document for a script.
    Json,
}

/// One topic as the CLI prints it, with the REST field names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopicRow {
    id: String,
    description: String,
    retention: Option<String>,
}

impl From<&Topic> for TopicRow {
    fn from(topic: &Topic) -> Self {
        Self {
            id: topic.id.to_string(),
            description: topic.description.clone(),
            retention: topic.retention.as_ref().map(ToString::to_string),
        }
    }
}

/// A list of topics in the order the broker returned them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicListing(Vec<TopicRow>);

impl From<&[Topic]> for TopicListing {
    fn from(topics: &[Topic]) -> Self {
        Self(topics.iter().map(TopicRow::from).collect())
    }
}

impl TopicListing {
    /// The listing in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the rows cannot be serialized, a broken
    /// internal invariant: every field is a string or null.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(&self.0)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// Columns `ID`, `DESCRIPTION`, `RETENTION`, `-` for no retention.
    fn table(&self) -> String {
        Self::table_of(&self.0)
    }

    /// The table of `rows`: columns `ID`, `DESCRIPTION`, `RETENTION`, `-` for
    /// no retention.
    fn table_of(rows: &[TopicRow]) -> String {
        let cells: Vec<[&str; 3]> = rows
            .iter()
            .map(|row| {
                [
                    row.id.as_str(),
                    row.description.as_str(),
                    row.retention.as_deref().unwrap_or("-"),
                ]
            })
            .collect();
        Table::new(["ID", "DESCRIPTION", "RETENTION"], &cells).render()
    }
}

/// One event type as the CLI prints it, with the REST field names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TypeRow {
    id: String,
    topic: String,
    description: Option<String>,
    partition_key: String,
    allowed_subject_types: Vec<String>,
}

impl From<&EventType> for TypeRow {
    fn from(event_type: &EventType) -> Self {
        Self {
            id: event_type.id.to_string(),
            topic: event_type.topic.to_string(),
            description: event_type.description.clone(),
            partition_key: event_type.partition_key.clone(),
            allowed_subject_types: event_type
                .allowed_subject_types
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

/// A list of event types in the order the broker returned them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeListing(Vec<TypeRow>);

impl From<&[TypeRow]> for TypeListing {
    fn from(rows: &[TypeRow]) -> Self {
        Self(rows.to_vec())
    }
}

impl TypeListing {
    /// The listing in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the rows cannot be serialized, a
    /// broken internal invariant: every field is a string or null.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(&self.0)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(Self::table_of(&self.0)),
        }
    }

    /// Columns `ID`, `TOPIC`, `DESCRIPTION`, `PARTITION_KEY`, `-` for no
    /// description.
    fn table_of(rows: &[TypeRow]) -> String {
        let cells: Vec<[&str; 4]> = rows
            .iter()
            .map(|row| {
                [
                    row.id.as_str(),
                    row.topic.as_str(),
                    row.description.as_deref().unwrap_or("-"),
                    row.partition_key.as_str(),
                ]
            })
            .collect();
        Table::new(["ID", "TOPIC", "DESCRIPTION", "PARTITION_KEY"], &cells).render()
    }
}

/// One event type with its payload schema, as `type describe` prints it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TypeDetail {
    #[serde(flatten)]
    row: TypeRow,
    data_schema: serde_json::Value,
}

impl From<&EventType> for TypeDetail {
    fn from(event_type: &EventType) -> Self {
        Self {
            row: TypeRow::from(event_type),
            data_schema: event_type.data_schema.clone(),
        }
    }
}

impl TypeDetail {
    /// The detail in `format`; the JSON line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the detail cannot be serialized, a
    /// broken internal invariant: every field is a string, an array or a JSON
    /// value.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(self)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => {
                let schema = serde_json::to_string(&self.data_schema)?;
                Ok(self.table(&schema))
            }
        }
    }

    /// Rows `SETTING`, `VALUE`: the row's fields, with the subject-type
    /// patterns joined and the schema as compact JSON on one line.
    fn table(&self, schema: &str) -> String {
        let subjects = self.row.allowed_subject_types.join(", ");
        let rows: Vec<[&str; 2]> = vec![
            ["id", self.row.id.as_str()],
            ["topic", self.row.topic.as_str()],
            [
                "description",
                self.row.description.as_deref().unwrap_or("-"),
            ],
            ["partition_key", self.row.partition_key.as_str()],
            ["allowed_subject_types", subjects.as_str()],
            ["data_schema", schema],
        ];
        Table::new(["SETTING", "VALUE"], &rows).render()
    }
}

/// One registered schema as the CLI prints it: the registry's field names and
/// its JSON documents as served.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegistryRow {
    type_id: String,
    lifecycle_status: String,
    ownership: String,
    content: Option<serde_json::Value>,
    resolved_schema: Option<serde_json::Value>,
    effective_traits: Option<serde_json::Value>,
}

impl From<&TypeSchema> for RegistryRow {
    fn from(schema: &TypeSchema) -> Self {
        Self {
            type_id: schema.type_id.to_string(),
            lifecycle_status: lifecycle_value(schema.lifecycle_status).to_owned(),
            ownership: ownership_value(schema.ownership).to_owned(),
            content: schema.content.clone(),
            resolved_schema: schema.resolved_schema.clone(),
            effective_traits: schema.effective_traits.clone(),
        }
    }
}

/// The lifecycle status, as the registry's wire spells it.
fn lifecycle_value(status: LifecycleStatus) -> &'static str {
    match status {
        LifecycleStatus::Active => "active",
        LifecycleStatus::Deleted => "deleted",
    }
}

/// The ownership, as the registry's wire spells it.
fn ownership_value(ownership: Ownership) -> &'static str {
    match ownership {
        Ownership::Global => "global",
        Ownership::ContextTenant => "context_tenant",
        Ownership::AncestorTenant => "ancestor_tenant",
    }
}

/// The registered schemas in the order the registry returned them.
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryListing(Vec<RegistryRow>);

impl From<&[TypeSchema]> for RegistryListing {
    fn from(schemas: &[TypeSchema]) -> Self {
        Self(schemas.iter().map(RegistryRow::from).collect())
    }
}

impl RegistryListing {
    /// The listing in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the rows cannot be serialized, a
    /// broken internal invariant: every field is a string or a JSON value.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(&self.0)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(Self::table_of(&self.0)),
        }
    }

    /// Columns `TYPE_ID`, `LIFECYCLE`, `OWNERSHIP`.
    fn table_of(rows: &[RegistryRow]) -> String {
        let cells: Vec<[&str; 3]> = rows
            .iter()
            .map(|row| {
                [
                    row.type_id.as_str(),
                    row.lifecycle_status.as_str(),
                    row.ownership.as_str(),
                ]
            })
            .collect();
        Table::new(["TYPE_ID", "LIFECYCLE", "OWNERSHIP"], &cells).render()
    }
}

/// One registered schema as `type list --source both` prints it: a registry
/// row marked with whether the broker serves the type to the caller.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinedRow {
    #[serde(flatten)]
    registry: RegistryRow,
    in_broker: bool,
}

impl JoinedRow {
    /// The row of `schema`, marked with the broker's view.
    #[must_use]
    pub fn new(schema: &TypeSchema, in_broker: bool) -> Self {
        Self {
            registry: RegistryRow::from(schema),
            in_broker,
        }
    }
}

/// The joined listing, in the order the registry returned the schemas.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinedListing(Vec<JoinedRow>);

impl JoinedListing {
    /// The listing of `rows`.
    #[must_use]
    pub fn new(rows: Vec<JoinedRow>) -> Self {
        Self(rows)
    }

    /// The listing in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the rows cannot be serialized, a
    /// broken internal invariant: every field is a string, a bool or a JSON
    /// value.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(&self.0)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// Columns `TYPE_ID`, `IN_BROKER`, `*` for a type the broker serves, `-`
    /// for the rest.
    fn table(&self) -> String {
        let rows: Vec<[&str; 2]> = self
            .0
            .iter()
            .map(|row| {
                [
                    row.registry.type_id.as_str(),
                    if row.in_broker { "*" } else { "-" },
                ]
            })
            .collect();
        Table::new(["TYPE_ID", "IN_BROKER"], &rows).render()
    }
}

/// One registered schema with its admission metadata, as
/// `type describe --source registry` prints it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegistryDetail {
    #[serde(flatten)]
    row: RegistryRow,
    type_uuid: String,
    origin: Option<serde_json::Value>,
    effective_traits_schema: Option<serde_json::Value>,
    provenance: Option<serde_json::Value>,
}

impl From<&TypeSchema> for RegistryDetail {
    fn from(schema: &TypeSchema) -> Self {
        Self {
            row: RegistryRow::from(schema),
            type_uuid: schema.type_uuid.to_string(),
            origin: schema.origin.map(origin_value),
            effective_traits_schema: schema.effective_traits_schema.clone(),
            provenance: schema
                .provenance
                .map(|provenance| serde_json::json!({ "compatibility_check_skipped": provenance.compatibility_check_skipped })),
        }
    }
}

/// The origin as compact JSON with its keys in alphabetical order, so the
/// origin renders the same whether or not the workspace build unifies
/// `serde_json/preserve_order` in; a variant this build does not know keeps
/// the row's `origin` key with `null`.
fn origin_value(origin: Origin) -> serde_json::Value {
    match origin {
        Origin::Managed {
            resource_version,
            created_at,
            updated_at,
        } => serde_json::json!({
            "created_at": rfc3339(created_at),
            "resource_version": resource_version,
            "type": "managed",
            "updated_at": rfc3339(updated_at),
        }),
        _ => serde_json::Value::Null,
    }
}

/// The timestamp as RFC 3339, the wire's spelling. The fallback keeps a
/// timestamp the formatter refuses renderable instead of failing the run.
fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| at.to_string())
}

impl RegistryDetail {
    /// The detail in `format`; the JSON line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the detail cannot be serialized, a
    /// broken internal invariant: every field is a string, a bool or a JSON
    /// value.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(self)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// Rows `SETTING`, `VALUE`: the row's fields, with the JSON documents and
    /// the origin as compact JSON on one line.
    fn table(&self) -> String {
        let to_cell =
            |value: &Option<serde_json::Value>| serde_json::to_string(value).unwrap_or_default();
        let content = to_cell(&self.row.content);
        let resolved_schema = to_cell(&self.row.resolved_schema);
        let effective_traits = to_cell(&self.row.effective_traits);
        let origin = to_cell(&self.origin);
        let effective_traits_schema = to_cell(&self.effective_traits_schema);
        let provenance = to_cell(&self.provenance);
        let rows: Vec<[&str; 2]> = vec![
            ["type_id", self.row.type_id.as_str()],
            ["lifecycle_status", self.row.lifecycle_status.as_str()],
            ["ownership", self.row.ownership.as_str()],
            ["content", content.as_str()],
            ["resolved_schema", resolved_schema.as_str()],
            ["effective_traits", effective_traits.as_str()],
            ["type_uuid", self.type_uuid.as_str()],
            ["origin", origin.as_str()],
            ["effective_traits_schema", effective_traits_schema.as_str()],
            ["provenance", provenance.as_str()],
        ];
        Table::new(["SETTING", "VALUE"], &rows).render()
    }
}

/// One topic and the event types declared on it, as `topic describe` prints
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopicDetail {
    topic: TopicRow,
    event_types: Vec<TypeRow>,
}

impl TopicDetail {
    /// The detail of one `topic` and the rows of its event types.
    #[must_use]
    pub fn new(topic: &Topic, event_types: Vec<TypeRow>) -> Self {
        Self {
            topic: TopicRow::from(topic),
            event_types,
        }
    }

    /// The detail in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the detail cannot be serialized, a
    /// broken internal invariant: every field is a string, an array or null.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(self)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// The topic's table, then the event-types table, separated by one blank
    /// line.
    fn table(&self) -> String {
        let mut text = TopicListing::table_of(std::slice::from_ref(&self.topic));
        text.push('\n');
        text.push_str(&TypeListing::table_of(&self.event_types));
        text
    }
}

/// One context as `context list` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextRow {
    name: String,
    current: bool,
    broker: Option<String>,
}

impl ContextRow {
    /// The broker's URL with its userinfo redacted, or `<invalid>` when the
    /// URL does not parse.
    fn broker_value(raw: &RawBrokerUrl) -> String {
        match BrokerEndpoint::parse(raw.as_str()) {
            Ok(endpoint) => endpoint.to_string(),
            Err(_) => "<invalid>".to_owned(),
        }
    }
}

/// Every context in the config file, in name order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextListing(Vec<ContextRow>);

impl From<&ContextFile> for ContextListing {
    fn from(file: &ContextFile) -> Self {
        let current = file.current_context();
        Self(
            file.contexts()
                .map(|(name, entry)| ContextRow {
                    name: name.to_owned(),
                    current: current == Some(name),
                    broker: entry.broker().map(ContextRow::broker_value),
                })
                .collect(),
        )
    }
}

impl ContextListing {
    /// The listing in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the rows cannot be serialized, a
    /// broken internal invariant: every field is a string, a bool or null.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(&self.0)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// Columns `CURRENT`, `NAME`, `BROKER`; `*` for the current context, `-`
    /// for the rest and for no broker.
    fn table(&self) -> String {
        let rows: Vec<[&str; 3]> = self
            .0
            .iter()
            .map(|row| {
                [
                    if row.current { "*" } else { "-" },
                    row.name.as_str(),
                    row.broker.as_deref().unwrap_or("-"),
                ]
            })
            .collect();
        Table::new(["CURRENT", "NAME", "BROKER"], &rows).render()
    }
}

/// One resolved setting as `context show` prints it: its value and where it
/// was read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingValue<T> {
    value: T,
    from: String,
}

/// The identity a resolved run acts as, as two ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentityValue {
    subject: String,
    tenant: String,
}

/// Everything `context show` prints about one resolved run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShowReport {
    context: Option<String>,
    config: Option<String>,
    broker: SettingValue<String>,
    credential: SettingValue<String>,
    identity: SettingValue<IdentityValue>,
    output: SettingValue<String>,
}

impl From<&ResolvedContext> for ShowReport {
    fn from(context: &ResolvedContext) -> Self {
        Self {
            context: context.context_name().map(str::to_owned),
            config: context.config_path().map(|path| path.display().to_string()),
            broker: SettingValue {
                value: context.broker().to_string(),
                from: context.broker_origin().to_string(),
            },
            credential: SettingValue {
                value: ShowReport::credential_value(context.credential_source()),
                from: context.credential_origin().to_string(),
            },
            identity: SettingValue {
                value: IdentityValue {
                    subject: context.identity().subject().to_string(),
                    tenant: context.identity().tenant().to_string(),
                },
                from: context.identity_origin().to_string(),
            },
            output: SettingValue {
                value: ShowReport::output_value(context.output()).to_owned(),
                from: context.output_origin().to_string(),
            },
        }
    }
}

impl ShowReport {
    /// The report in `format`; every line ends with `\n`.
    ///
    /// # Errors
    ///
    /// A [`serde_json::Error`] only if the report cannot be serialized, a
    /// broken internal invariant: every field is a string, an object or null.
    pub fn render(&self, format: OutputFormat) -> Result<String, serde_json::Error> {
        match format {
            OutputFormat::Json => {
                let mut text = serde_json::to_string(self)?;
                text.push('\n');
                Ok(text)
            }
            OutputFormat::Table => Ok(self.table()),
        }
    }

    /// The credential's value: its source, never the token.
    fn credential_value(source: &TokenSource) -> String {
        match source {
            TokenSource::Env(name) => format!("env:{name}"),
            TokenSource::File(path) => format!("file:{}", path.display()),
        }
    }

    /// The format's name, as `-o` spells it.
    fn output_value(format: OutputFormat) -> &'static str {
        match format {
            OutputFormat::Table => "table",
            OutputFormat::Json => "json",
        }
    }

    /// Columns `SETTING`, `VALUE`, `FROM`; one row each for the broker, the
    /// credential, the identity's subject and tenant, and the output.
    fn table(&self) -> String {
        let rows: Vec<[&str; 3]> = vec![
            [
                "broker",
                self.broker.value.as_str(),
                self.broker.from.as_str(),
            ],
            [
                "credential",
                self.credential.value.as_str(),
                self.credential.from.as_str(),
            ],
            [
                "identity subject",
                self.identity.value.subject.as_str(),
                self.identity.from.as_str(),
            ],
            [
                "identity tenant",
                self.identity.value.tenant.as_str(),
                self.identity.from.as_str(),
            ],
            [
                "output",
                self.output.value.as_str(),
                self.output.from.as_str(),
            ],
        ];
        Table::new(["SETTING", "VALUE", "FROM"], &rows).render()
    }
}

/// The serialized JSON line as it goes to a terminal or a log pipeline: every
/// DEL (U+007F) and C1 control (U+0080-U+009F) character re-escaped as JSON's
/// own `\u00xx` form. `serde_json::to_string` escapes everything below U+0020
/// plus the quote and the backslash, so a raw character in this range can only
/// sit inside a string literal; replacing the character keeps the line's
/// decoded value identical and carries no control character to the reader.
pub(crate) fn escape_del_and_c1(line: &str) -> String {
    const HEX_DIGITS: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
    ];
    let mut escaped = String::with_capacity(line.len());
    for character in line.chars() {
        match character {
            '\u{7f}'..='\u{9f}' => {
                let code = character as u32;
                escaped.push('\\');
                escaped.push('u');
                escaped.push('0');
                escaped.push('0');
                escaped.push(HEX_DIGITS[((code >> 4) & 0xf) as usize]);
                escaped.push(HEX_DIGITS[(code & 0xf) as usize]);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Left-aligned columns, each as wide as its longest cell, two spaces apart;
/// the last column is not padded. A cell's control characters print in their
/// `escape_debug` form (`\n`, `\t`, `\u{..}`) so one cell stays one line and the
/// column width follows the escaped text.
struct Table<'a, const N: usize> {
    header: [&'a str; N],
    rows: &'a [[&'a str; N]],
}

impl<'a, const N: usize> Table<'a, N> {
    const fn new(header: [&'a str; N], rows: &'a [[&'a str; N]]) -> Self {
        Self { header, rows }
    }

    fn render(&self) -> String {
        let header: [String; N] = self.header.map(Self::escape);
        let rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|row| row.iter().map(|cell| Self::escape(cell)).collect())
            .collect();
        let mut widths = [0usize; N];
        for (width, cell) in widths.iter_mut().zip(&header) {
            *width = UnicodeWidthStr::width(cell.as_str());
        }
        for row in &rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(UnicodeWidthStr::width(cell.as_str()));
            }
        }
        let mut text = String::new();
        Self::render_line(&mut text, &header, &widths);
        for row in &rows {
            Self::render_line(&mut text, row, &widths);
        }
        text
    }

    fn render_line(text: &mut String, row: &[String], widths: &[usize; N]) {
        for (index, (cell, width)) in row.iter().zip(widths).enumerate() {
            text.push_str(cell);
            if index + 1 < N {
                let padding = width.saturating_sub(UnicodeWidthStr::width(cell.as_str())) + 2;
                text.extend(std::iter::repeat_n(' ', padding));
            }
        }
        text.push('\n');
    }

    /// The cell as the table prints it: control characters through
    /// `char::escape_debug`, every other character unchanged.
    fn escape(cell: &str) -> String {
        let mut escaped = String::with_capacity(cell.len());
        for c in cell.chars() {
            if c.is_control() {
                escaped.extend(c.escape_debug());
            } else {
                escaped.push(c);
            }
        }
        escaped
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
