//! Validation rules for the text values event-broker accepts.
//!
//! One public function per field, each taking only the value. A call site names
//! the rule it wants and cannot pass the wrong bound, because it passes no
//! bound; the primitives and the per-field bounds below stay private so a
//! field's contract is written down exactly once.
//!
//! Naming follows the field rather than the underlying grammar - `client_agent`
//! rather than `user_agent` - because a rejection has to name the field that
//! carried the value, and one grammar serves several fields.
//!
//! The bounds mirror the committed schemas under
//! `gears/system/event-broker/docs/schemas/`, which remain the authority: a
//! bound that changes there changes here, and the two are cross-checked by
//! test.
//!
//! `trace_parent` has a format rule rather than a text rule, so it exposes a
//! predicate and the rule text, and each caller builds its own error.
//!
//! The envelope's members - the tenant, the text fields, the subject type, the
//! owner and the trace parent - are validated together by [`Envelope`], so
//! every publish path refuses the same values in the same order and the
//! broker's refusals never surprise a client that validated locally.

use uuid::Uuid;

use crate::error::reasons;

/// Printable ASCII, the only range any event-broker text field admits. The
/// event `data` payload is the sole exception and is not validated here - it is
/// the producer's own body, governed by its event type's schema.
const PRINTABLE_ASCII: std::ops::RangeInclusive<u8> = 0x20..=0x7E;

/// Inclusive byte bounds for a text value. Named fields rather than a
/// positional constructor, so a minimum and a maximum cannot be transposed.
struct Bounds {
    min: usize,
    max: usize,
}

/// One field's complete contract: the name a rejection reports, and its bounds.
struct Field {
    name: &'static str,
    bounds: Bounds,
}

const CLIENT_AGENT: Field = Field {
    name: "client_agent",
    bounds: Bounds { min: 1, max: 256 },
};

/// Empty is admitted deliberately: `description` is optional everywhere it
/// appears, so rejecting `""` would make an empty string and an absent field
/// behave differently for no gain.
const DESCRIPTION: Field = Field {
    name: "description",
    bounds: Bounds { min: 0, max: 1024 },
};

const SOURCE: Field = Field {
    name: "source",
    bounds: Bounds { min: 1, max: 256 },
};

const SUBJECT: Field = Field {
    name: "subject",
    bounds: Bounds { min: 1, max: 1024 },
};

/// Which rule a value broke, so a caller can tell a value it must re-encode
/// from one it must shorten or one it must reshape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Carried a byte outside printable ASCII.
    Encoding,
    /// Fell outside the field's byte bounds.
    Length,
    /// Broke the field's grammar (only `client_agent` has one).
    Grammar,
}

impl Rule {
    /// The machine-readable reason this rule reports on the wire.
    #[must_use]
    pub fn as_reason(self) -> &'static str {
        match self {
            Rule::Encoding => reasons::ASCII_ONLY,
            Rule::Length => reasons::FIELD_TOO_LONG,
            Rule::Grammar => reasons::USER_AGENT_GRAMMAR,
        }
    }
}

/// A text value that does not satisfy its field's contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextFieldError {
    field: &'static str,
    rule: Rule,
    detail: String,
}

impl TextFieldError {
    /// The field that carried the offending value.
    #[must_use]
    pub fn field(&self) -> &'static str {
        self.field
    }

    /// Which rule the value broke.
    #[must_use]
    pub fn rule(&self) -> Rule {
        self.rule
    }

    /// What was wrong, phrased for a caller reading a problem body.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for TextFieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.detail)
    }
}

impl std::error::Error for TextFieldError {}

fn printable_ascii(value: &str) -> bool {
    value.bytes().all(|byte| PRINTABLE_ASCII.contains(&byte))
}

/// Encoding is checked before length, which is what makes the reason
/// actionable: a value that is both mis-encoded and over-long reports the
/// encoding failure, because shortening it would not make it acceptable.
fn check(field: &Field, value: &str) -> Result<(), TextFieldError> {
    if !printable_ascii(value) {
        return Err(TextFieldError {
            field: field.name,
            rule: Rule::Encoding,
            detail: "must contain only printable ASCII (0x20-0x7E)".to_owned(),
        });
    }

    let len = value.len();
    if len < field.bounds.min || len > field.bounds.max {
        let (min, max) = (field.bounds.min, field.bounds.max);
        return Err(TextFieldError {
            field: field.name,
            rule: Rule::Length,
            detail: format!("must be {min}-{max} bytes, got {len}"),
        });
    }

    Ok(())
}

/// The RFC 9110 User-Agent grammar (section 10.1.5, with token from 5.6.2, RWS
/// from 5.6.3 and comment from 5.6.5):
///
/// ```text
/// User-Agent = product *( RWS ( product / comment ) )
/// product    = token [ "/" token ]
/// comment    = "(" *( ctext / quoted-pair / comment ) ")"
/// ```
///
/// It judges only a value [`check`] has already admitted, so every byte is
/// printable ASCII: HTAB and obs-text cannot occur, RWS is a run of SP, and a
/// quoted-pair is a backslash and any one byte. A hand-written parser rather
/// than a pattern, because comments nest.
struct UserAgentGrammar;

impl UserAgentGrammar {
    const DETAIL: &str =
        "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )";

    /// Whether `value` is a product followed by any number of products and
    /// comments, each after at least one SP.
    fn admits(value: &[u8]) -> bool {
        let Some(mut at) = Self::product_end(value, 0) else {
            return false;
        };
        while at < value.len() {
            let element = Self::spaces_end(value, at);
            if element == at {
                return false;
            }
            let end = if value.get(element) == Some(&b'(') {
                Self::comment_end(value, element)
            } else {
                Self::product_end(value, element)
            };
            let Some(end) = end else {
                return false;
            };
            at = end;
        }
        true
    }

    fn spaces_end(value: &[u8], from: usize) -> usize {
        from + value
            .get(from..)
            .map_or(0, |rest| rest.iter().take_while(|&&b| b == b' ').count())
    }

    /// The end of the run of tchar bytes at `from`; `from` itself when there
    /// is none.
    fn token_end(value: &[u8], from: usize) -> usize {
        from + value.get(from..).map_or(0, |rest| {
            rest.iter().take_while(|&&b| Self::is_tchar(b)).count()
        })
    }

    fn is_tchar(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
    }

    /// The end of the product at `from`: a non-empty token, optionally
    /// followed by `/` and a non-empty version token.
    fn product_end(value: &[u8], from: usize) -> Option<usize> {
        let name_end = Self::token_end(value, from);
        if name_end == from {
            return None;
        }
        if value.get(name_end) != Some(&b'/') {
            return Some(name_end);
        }
        let version_end = Self::token_end(value, name_end + 1);
        (version_end > name_end + 1).then_some(version_end)
    }

    /// The end of the comment opening at `from`, or `None` when it never
    /// closes. Nesting is tracked by a depth counter rather than recursion, so
    /// no input can exhaust the stack; depth never exceeds the value's length.
    fn comment_end(value: &[u8], from: usize) -> Option<usize> {
        let mut depth = 0_usize;
        let mut at = from;
        while let Some(&byte) = value.get(at) {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at + 1);
                    }
                }
                // A quoted-pair: the next byte, whatever it is, is taken
                // literally. A backslash that ends the value leaves the
                // comment unclosed.
                b'\\' => at += 1,
                _ => {}
            }
            at += 1;
        }
        None
    }
}

/// Validates a `client_agent` against the RFC 9110 User-Agent contract the
/// consumer-group, subscription and producer schemas all declare. Three rules,
/// in order: printable ASCII, then 1-256 bytes, then the User-Agent grammar
/// `product *( SP ( product / comment ) )`. The grammar is judged last, so a
/// value that also breaks an earlier rule reports that rule.
///
/// # Errors
///
/// Returns [`TextFieldError`] naming `client_agent` when the value carries a
/// byte outside printable ASCII ([`Rule::Encoding`]), is empty or exceeds 256
/// bytes ([`Rule::Length`]), or breaks the User-Agent grammar
/// ([`Rule::Grammar`]).
pub fn client_agent(value: &str) -> Result<(), TextFieldError> {
    check(&CLIENT_AGENT, value)?;
    if !UserAgentGrammar::admits(value.as_bytes()) {
        return Err(TextFieldError {
            field: CLIENT_AGENT.name,
            rule: Rule::Grammar,
            detail: UserAgentGrammar::DETAIL.to_owned(),
        });
    }
    Ok(())
}

/// Validates a resource `description`: printable ASCII, up to 1024 bytes, empty
/// permitted.
///
/// # Errors
/// Returns [`TextFieldError`] naming `description` when the value carries a
/// byte outside printable ASCII or exceeds 1024 bytes.
pub fn description(value: &str) -> Result<(), TextFieldError> {
    check(&DESCRIPTION, value)
}

/// Validates an event's `source`: printable ASCII, 1-256 bytes.
///
/// # Errors
/// Returns [`TextFieldError`] naming `source` when the value carries a byte
/// outside printable ASCII, is empty, or exceeds 256 bytes.
pub fn source(value: &str) -> Result<(), TextFieldError> {
    check(&SOURCE, value)
}

/// Validates an event's `subject`: printable ASCII, 1-1024 bytes.
///
/// # Errors
/// Returns [`TextFieldError`] naming `subject` when the value carries a byte
/// outside printable ASCII, is empty, or exceeds 1024 bytes.
pub fn subject(value: &str) -> Result<(), TextFieldError> {
    check(&SUBJECT, value)
}

/// What a rejected `trace_parent` is told: the rule, never the value.
pub const TRACE_PARENT_RULE: &str =
    "must be a W3C traceparent: four lowercase hex groups of 2, 32, 16 and 2 digits joined by '-'";

/// Whether `value` matches the base event schema's `trace_parent` pattern,
/// `^[0-9a-f]{2}-[0-9a-f]{32}-[0-9a-f]{16}-[0-9a-f]{2}$`.
#[must_use]
pub fn is_trace_parent(value: &str) -> bool {
    const GROUP_LENGTHS: [usize; 4] = [2, 32, 16, 2];
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == GROUP_LENGTHS.len()
        && groups
            .iter()
            .zip(GROUP_LENGTHS)
            .all(|(group, len)| group.len() == len)
        && groups.iter().all(|group| {
            group
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

// -- Envelope: the whole envelope's values, checked in one order --------------

use ::gts::{GtsId, GtsIdPattern, GtsTypeId};

/// The rule a `subject_type` that is not a GTS id breaks: the id does not parse.
const SUBJECT_TYPE_ID_RULE: &str = "must be a valid GTS id";

/// The rule a `subject_type` that parses but carries no trailing `~` breaks: it names
/// one instance where a kind of entity is required.
const SUBJECT_TYPE_TYPE_RULE: &str = "must be a GTS type id (trailing '~') - subject_type names a kind of entity, \
     not one instance of it";

/// A borrowed view of an event's envelope: the members a producer sets, as the
/// broker reads them off the wire. Built from an [`crate::gts::EventV1`], from a
/// builder's assembled values, or from a wire body, so every publish path checks
/// the same values with [`Envelope::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Envelope<'a> {
    /// The tenant of the subject the event is about; the nil UUID is refused.
    pub subject_tenant: Uuid,
    /// The event's origin, when the producer sets it.
    pub source: Option<&'a str>,
    /// The subject entity identifier.
    pub subject: &'a str,
    /// The kind of entity the event is about, spelled as a GTS id.
    pub subject_type: &'a str,
    /// The principal that owns the event within the tenant, when there is one;
    /// the nil UUID is refused.
    pub subject_owner: Option<Uuid>,
    /// The W3C Trace Context parent, when the producer runs under one.
    pub trace_parent: Option<&'a str>,
}

impl Envelope<'_> {
    /// Checks the four index-less value rules in one order - the `source` text,
    /// the `subject` text, the `subject_type` id syntax, the `trace_parent`
    /// format - and ignores the tenant and owner members: their refusals name
    /// the event's position in its request, which the envelope does not know,
    /// so each publish path keeps its own indexed check beside this one.
    ///
    /// # Errors
    ///
    /// [`EnvelopeError`], for the first failure in that order.
    pub fn check_values(&self) -> Result<(), EnvelopeError> {
        if let Some(origin) = self.source {
            source(origin)?;
        }
        subject(self.subject)?;
        parse_subject_type(self.subject_type)?;
        if let Some(trace_parent) = self.trace_parent
            && !is_trace_parent(trace_parent)
        {
            return Err(EnvelopeError::InvalidTraceParent);
        }
        Ok(())
    }

    /// Checks the envelope's values in one order - the tenant, the `source` text,
    /// the `subject` text, the `subject_type` id syntax, the owner, the
    /// `trace_parent` format - and returns the parsed `subject_type`, so a caller
    /// that needs the typed id does not parse it twice.
    ///
    /// # Errors
    ///
    /// [`EnvelopeError`], for the first failure in that order.
    pub fn check(&self) -> Result<GtsTypeId, EnvelopeError> {
        if self.subject_tenant.is_nil() {
            return Err(EnvelopeError::InvalidTenant);
        }
        if let Some(origin) = self.source {
            source(origin)?;
        }
        subject(self.subject)?;
        let parsed = parse_subject_type(self.subject_type)?;
        if self.subject_owner.is_some_and(|owner| owner.is_nil()) {
            return Err(EnvelopeError::InvalidSubjectOwner);
        }
        if let Some(trace_parent) = self.trace_parent
            && !is_trace_parent(trace_parent)
        {
            return Err(EnvelopeError::InvalidTraceParent);
        }
        Ok(GtsTypeId::new(parsed.as_ref()))
    }

    /// Checks the `subject_type` against an event type's `allowed_subject_types`
    /// patterns, with the broker's refusals: a value that is not a GTS id or not a
    /// type id is [`EnvelopeError::InvalidSubjectType`], and a type id no pattern
    /// covers is [`EnvelopeError::SubjectTypeNotAllowed`]. Call it after
    /// [`Envelope::check`], or alone: it parses the `subject_type` itself.
    ///
    /// # Errors
    ///
    /// [`EnvelopeError::InvalidSubjectType`] or
    /// [`EnvelopeError::SubjectTypeNotAllowed`], in that order.
    pub fn check_subject_type_allowed(
        &self,
        event_type: &GtsTypeId,
        allowed: &[GtsIdPattern],
    ) -> Result<(), EnvelopeError> {
        let candidate = parse_subject_type(self.subject_type)?;
        if allowed
            .iter()
            .any(|pattern| candidate.matches_pattern(pattern))
        {
            Ok(())
        } else {
            Err(EnvelopeError::SubjectTypeNotAllowed {
                event_type: event_type.as_ref().to_owned(),
            })
        }
    }
}

/// Parses a `subject_type` the way the broker does: a GTS id first, then a type id.
fn parse_subject_type(subject_type: &str) -> Result<GtsId, EnvelopeError> {
    let parsed = GtsId::try_new(subject_type).map_err(|_| EnvelopeError::InvalidSubjectType {
        detail: SUBJECT_TYPE_ID_RULE.to_owned(),
    })?;
    if !parsed.is_type() {
        return Err(EnvelopeError::InvalidSubjectType {
            detail: SUBJECT_TYPE_TYPE_RULE.to_owned(),
        });
    }
    Ok(parsed)
}

/// An envelope value the broker refuses, in the shape its publish paths map onto
/// their own error forms. Carries no part of a submitted value: the text detail
/// states the rule, and the `subject_type` failures name only the event type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvelopeError {
    /// A text field broke its encoding or length rule.
    #[error(transparent)]
    Text(#[from] TextFieldError),
    /// The tenant is the nil UUID.
    #[error("subject_tenant must not be the nil UUID")]
    InvalidTenant,
    /// The owner is the nil UUID.
    #[error("subject_owner must not be the nil UUID")]
    InvalidSubjectOwner,
    /// The `subject_type` is not a GTS type id; the detail states which rule broke.
    #[error("subject_type {detail}")]
    InvalidSubjectType { detail: String },
    /// The `subject_type` is a type id no `allowed_subject_types` pattern covers.
    #[error("subject_type is not in event type '{event_type}'s allowed_subject_types")]
    SubjectTypeNotAllowed { event_type: String },
    /// The `trace_parent` is set and is not a W3C traceparent.
    #[error("trace_parent {}", TRACE_PARENT_RULE)]
    InvalidTraceParent,
}

impl From<EnvelopeError> for crate::error::EventBrokerError {
    fn from(error: EnvelopeError) -> Self {
        match error {
            EnvelopeError::Text(text) => crate::error::EventBrokerError::invalid_text_field(&text),
            EnvelopeError::InvalidTenant => crate::error::EventBrokerError::InvalidEventField {
                field: "subject_tenant",
                detail: "must not be the nil UUID".to_owned(),
            },
            EnvelopeError::InvalidSubjectOwner => {
                crate::error::EventBrokerError::InvalidEventField {
                    field: "subject_owner",
                    detail: "must not be the nil UUID".to_owned(),
                }
            }
            EnvelopeError::InvalidSubjectType { detail } => {
                crate::error::EventBrokerError::InvalidEventField {
                    field: "subject_type",
                    detail,
                }
            }
            EnvelopeError::SubjectTypeNotAllowed { event_type } => {
                crate::error::EventBrokerError::SubjectTypeNotAllowed { event_type }
            }
            EnvelopeError::InvalidTraceParent => {
                crate::error::EventBrokerError::InvalidEventField {
                    field: "trace_parent",
                    detail: TRACE_PARENT_RULE.to_owned(),
                }
            }
        }
    }
}
