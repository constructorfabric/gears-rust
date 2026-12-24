//! The event body `produce` reads, and the event built from it.

use serde::de::DeserializeOwned;
use uuid::Uuid;

use event_broker_sdk::EventBrokerError;
use event_broker_sdk::EventV1;
use event_broker_sdk::GtsTypeId;

/// The source an absent `source` member is filled with: the body's absent
/// origin is the CLI itself.
pub const DEFAULT_SOURCE: &str = "eventctl";

/// The members a body may carry: the ones [`EventInput`] reads, plus the four
/// that are refused when present. Anything else is refused by name.
const MEMBERS: &[&str] = &[
    "type",
    "id",
    "subject_tenant",
    "source",
    "subject",
    "subject_type",
    "subject_owner",
    "occurred_at",
    "trace_parent",
    "data",
    "partition",
    "sequence",
    "sequence_time",
    "meta",
];

/// One event as a user writes it: the publish body, every member but `type`
/// optional. `partition`, `sequence`, `sequence_time` and `meta` are refused
/// by [`EventInput::parse`] before the body becomes an event.
#[derive(Debug, Clone, PartialEq)]
pub struct EventInput {
    r#type: GtsTypeId,
    id: Option<Uuid>,
    subject_tenant: Option<Uuid>,
    source: Option<String>,
    subject: Option<String>,
    subject_type: Option<GtsTypeId>,
    subject_owner: Option<Uuid>,
    occurred_at: Option<chrono::DateTime<chrono::Utc>>,
    trace_parent: Option<String>,
    data: Option<serde_json::Value>,
}

/// The `--scope` of a produce run: whose event a body with no `subject_owner`
/// is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProduceScope {
    /// The body as given; the flag's absence, never a `--scope` value.
    #[value(skip)]
    AsGiven,
    /// Tenant-wide: a present `subject_owner` is refused.
    Tenant,
    /// User-scoped: an absent `subject_owner` is filled with the caller.
    User,
}

/// The members a body's absent ones are filled from: the tenant the
/// `--tenant` flag names or the identity's, the caller's subject for
/// `--scope user`, and the run's scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventDefaults {
    /// The tenant an absent `subject_tenant` is filled with.
    pub subject_tenant: Uuid,
    /// The subject an absent `subject_owner` is filled with under
    /// `--scope user`.
    pub subject_owner: Uuid,
    /// The run's scope.
    pub scope: ProduceScope,
}

/// Why an event body was refused. A variant's `Display` names the member and
/// the rule, never a value from the body: serde and the GTS id parser quote
/// input, so their messages stay off the line. The one exception,
/// `UnknownMember`'s member name, renders through `escape_debug`, so no
/// control character from the body reaches the line.
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("the event body is not valid JSON")]
    NotJson,
    #[error("the event body is not a JSON object")]
    NotAnObject,
    #[error("the event body has no `{member}`")]
    MissingMember {
        /// The member the body must carry.
        member: &'static str,
    },
    #[error("the event body has no member `{}`", .member.escape_debug())]
    UnknownMember {
        /// The member the body may not carry, rendered `escape_debug`-escaped
        /// in the refusal.
        member: String,
    },
    #[error("`{member}` is filled by the broker on publish; remove it from the body")]
    ReadOnly {
        /// The broker-stamped member the body carries.
        member: &'static str,
    },
    #[error(
        "`meta` is stamped by a registered producer; eventctl publishes stateless, remove it from the body"
    )]
    Meta,
    #[error("the member `{member}` is not the shape the event body needs")]
    Member {
        /// The member whose value broke its rule.
        member: &'static str,
        /// The parse error, kept as the source: its text quotes the value,
        /// the `Display` does not.
        #[source]
        source: serde_json::Error,
    },
    #[error("the member `type` is not a GTS type id")]
    NotAType,
    #[error(
        "`subject_owner` is present, but --scope tenant refuses one; remove it or drop the flag"
    )]
    OwnerWithTenantScope,
    #[error("the member `{field}` {detail}")]
    Rejected {
        /// The member whose value broke a value rule.
        field: &'static str,
        /// The rule the value broke.
        detail: String,
    },
    #[error("the event encodes to {bytes} bytes, past the {max} limit")]
    TooLarge {
        /// The event's encoded size.
        bytes: usize,
        /// The size limit.
        max: usize,
    },
    /// A line of the pipe carried a body that was refused. The line and the
    /// rule are named, never a value from the line, and the line to re-run
    /// from follows.
    #[error("line {line}: {refusal}; re-run from line {line}")]
    LineRefused {
        /// The line the body came from.
        line: u64,
        /// The refusal the body met.
        refusal: Box<InputError>,
    },
    /// A line of the pipe is longer than the line cap.
    #[error("line {line} is longer than the {max}-byte line cap; re-run from line {line}")]
    LineTooLong {
        /// The line's number.
        line: u64,
        /// The line cap, in bytes.
        max: usize,
    },
    /// A line of the pipe is not valid UTF-8.
    #[error("line {line} is not valid UTF-8; re-run from line {line}")]
    LineNotUtf8 {
        /// The line's number.
        line: u64,
    },
}

impl InputError {
    /// The refusal for a value rule the built event broke: the member and the
    /// rule, never the value.
    fn rejected(error: EventBrokerError) -> Self {
        match error {
            EventBrokerError::InvalidEventField { field, detail }
            | EventBrokerError::InvalidTextField { field, detail, .. } => {
                Self::Rejected { field, detail }
            }
            EventBrokerError::EventTooLarge { bytes, max } => Self::TooLarge { bytes, max },
            // `build()` and `check_size()` return only the errors above; any
            // other one names its kind, since its own text may quote a value.
            other => Self::Rejected {
                field: "the event body",
                detail: format!("was refused ({})", other.kind()),
            },
        }
    }
}

impl EventInput {
    /// Parses one event body: a JSON object the caller wrote, every member
    /// checked by name. A refusal names the member and the rule, never a
    /// value from the body.
    ///
    /// # Errors
    ///
    /// [`InputError`] when the body is not valid JSON, not an object, or
    /// carries a member that is unknown, read-only, a `meta`, or of the wrong
    /// shape.
    pub fn parse(text: &str) -> Result<Self, InputError> {
        let Ok(body) = serde_json::from_str::<serde_json::Value>(text) else {
            return Err(InputError::NotJson);
        };
        let Some(members) = body.as_object() else {
            return Err(InputError::NotAnObject);
        };
        for name in members.keys() {
            if !MEMBERS.contains(&name.as_str()) {
                return Err(InputError::UnknownMember {
                    member: name.clone(),
                });
            }
        }
        // The broker stamps these on publish; a body that carries one is
        // refused before the event is built.
        for member in ["partition", "sequence", "sequence_time"] {
            if members.contains_key(member) {
                return Err(InputError::ReadOnly { member });
            }
        }
        if members.contains_key("meta") {
            return Err(InputError::Meta);
        }
        let Some(type_text) = Self::typed::<String>(members, "type")? else {
            return Err(InputError::MissingMember { member: "type" });
        };
        // The GTS id parser's own error quotes the input, so it is dropped
        // for a refusal that names `type` alone.
        let Ok(r#type) = GtsTypeId::try_new(&type_text) else {
            return Err(InputError::NotAType);
        };
        Ok(Self {
            r#type,
            id: Self::typed(members, "id")?,
            subject_tenant: Self::typed(members, "subject_tenant")?,
            source: Self::typed(members, "source")?,
            subject: Self::typed(members, "subject")?,
            subject_type: Self::typed(members, "subject_type")?,
            subject_owner: Self::typed(members, "subject_owner")?,
            occurred_at: Self::typed(members, "occurred_at")?,
            trace_parent: Self::typed(members, "trace_parent")?,
            data: Self::typed(members, "data")?,
        })
    }

    /// Builds the event, filling absent members from `defaults`; a member the
    /// body carries wins over its default. The event's size is checked last.
    ///
    /// # Errors
    ///
    /// [`InputError`] when `subject` or `subject_type` is absent, when
    /// `--scope tenant` refuses a present `subject_owner`, or when the built
    /// event breaks a value rule or the size limit.
    pub fn into_event(self, defaults: &EventDefaults) -> Result<EventV1, InputError> {
        let Some(subject) = self.subject else {
            return Err(InputError::MissingMember { member: "subject" });
        };
        let Some(subject_type) = self.subject_type else {
            return Err(InputError::MissingMember {
                member: "subject_type",
            });
        };
        let subject_owner = match defaults.scope {
            ProduceScope::Tenant if self.subject_owner.is_some() => {
                return Err(InputError::OwnerWithTenantScope);
            }
            ProduceScope::Tenant | ProduceScope::AsGiven => self.subject_owner,
            ProduceScope::User => Some(self.subject_owner.unwrap_or(defaults.subject_owner)),
        };
        let mut builder = match self.data {
            Some(data) => EventV1::builder_for(self.r#type, data),
            None => EventV1::builder_without_data(self.r#type),
        };
        if let Some(id) = self.id {
            builder = builder.id(id);
        }
        builder = builder
            .subject_tenant(self.subject_tenant.unwrap_or(defaults.subject_tenant))
            .source(self.source.unwrap_or_else(|| DEFAULT_SOURCE.to_owned()))
            .subject(subject)
            .subject_type_of(subject_type);
        if let Some(subject_owner) = subject_owner {
            builder = builder.subject_owner(subject_owner);
        }
        if let Some(occurred_at) = self.occurred_at {
            builder = builder.occurred_at(occurred_at);
        }
        if let Some(trace_parent) = self.trace_parent {
            builder = builder.trace_parent(trace_parent);
        }
        let event = builder.build().map_err(InputError::rejected)?;
        event.check_size().map_err(InputError::rejected)?;
        Ok(event)
    }

    /// Reads one optional member as `T`. An absent member and a `null` one
    /// are the same absence. The parse error is kept as the refusal's source
    /// and names `member`; its text quotes the value.
    fn typed<T: DeserializeOwned>(
        members: &serde_json::Map<String, serde_json::Value>,
        member: &'static str,
    ) -> Result<Option<T>, InputError> {
        match members.get(member) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|source| InputError::Member { member, source }),
        }
    }
}

#[cfg(test)]
#[path = "event_input_tests.rs"]
mod tests;
