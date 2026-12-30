#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
//! Marks the fields of a type that are personal or secret, and hides their
//! values from readers who may not see them.
//!
//! - [`SecretString`], [`PiiString`], [`Secret`], and [`Pii`] hide themselves
//!   wherever they are printed, and they cannot be serialized by accident: a
//!   struct with such a field does not compile with `#[derive(Serialize)]`. Their
//!   class becomes the keyword [`KEYWORD`] in the JSON Schema of the type.
//!   [`Exposed`] writes a value on purpose.
//! - [`classify`] adds the class to a field whose type cannot change. It hides
//!   nothing by itself.
//! - [`SchemaClassification`] reads the marks from a schema and hides values in
//!   a JSON document.
//! - [`Redacted`] prints and serializes a Rust value without its personal and
//!   secret fields, for logs, errors, and answers of an API.
//! - [`lint_schema`] finds mistakes in a schema that is written by hand.
//!
//! The crate does not decide who may see a class.
//!
//! # Rules
//!
//! - A field without a class is `public`.
//! - The classes are ordered: `public` < `pii` < `secret`. If a field has
//!   several, the strictest one wins. In a chain of types, a derived type can
//!   hide a field of its base type but cannot make it visible.
//! - A class on an object or a list also counts for everything inside it.
//! - A property that the schema does not declare has no class, so it is `public`.
//!   It is hidden if the schema forbids it (`"additionalProperties": false`).
//!   [`Redacted`] also hides it if the schema does not say that there can be more
//!   properties.
//! - If a value has another JSON type than the schema says, for example a text
//!   instead of an object, it is hidden when a part of it has a class that the
//!   reader may not see. `null` is never hidden for this reason.
//! - A mark that cannot be understood counts as `secret`: an unknown class, a
//!   misspelled keyword, any other keyword that starts with `x-cf-`, a `$ref`
//!   that cannot be followed, or another value in the place of a schema.
//! - A class of the names of the properties (`propertyNames`) or of the content of a
//!   text (`contentSchema`) counts for the whole object or text.
//! - `opaque` lists the personal parts of a value that has no schema, as JSON
//!   Pointers relative to the value. In a list, an index selects one element;
//!   without an index, the rest of the pointer applies to each element. If the
//!   value has another structure than the pointer expects, it is hidden from that
//!   point on.
//!
//! Only values are hidden, not the names of properties.
//!
//! # Example
//!
//! ```
//! use serde::Serialize;
//! use serde_json::{Value, json};
//! use toolkit_data_classification::{
//!     DataClass, Exposed, Pii, PiiString, Redacted, SchemaClassification, SecretString,
//! };
//!
//! #[derive(Serialize, schemars::JsonSchema)]
//! struct User {
//!     id: u32,
//!     email: Exposed<PiiString>,
//!     birth_year: Exposed<Pii<u16>>,
//!     api_key: Exposed<SecretString>,
//! }
//!
//! let user = User {
//!     id: 1,
//!     email: "maria@example.com".into(),
//!     birth_year: 1990.into(),
//!     api_key: "k-123".into(),
//! };
//!
//! let log: Value = serde_json::from_str(&format!("{:?}", Redacted::new(&user)))?;
//! assert_eq!(
//!     log,
//!     json!({
//!         "id": 1, "email": "[REDACTED]", "birth_year": "[REDACTED]", "api_key": "[REDACTED]"
//!     })
//! );
//!
//! // A document, for example one that is stored as JSON
//! let mut document = json!({ "id": 1, "email": "maria@example.com", "api_key": "k-123" });
//! let hidden = SchemaClassification::of::<User>()
//!     .redact("", &mut document, DataClass::Pii, &Value::Null).unwrap();
//! assert_eq!(document, json!({ "id": 1, "email": "maria@example.com", "api_key": null }));
//! assert_eq!(hidden, ["/api_key"]);
//! # Ok::<(), serde_json::Error>(())
//! ```

/// Compiles and runs the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

/// Compiles and runs the examples of the guide.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/toolkit_unified_system/18_data_classification.md")]
struct GuideExamples;

pub mod classify;
mod exposed;
mod lint;
mod redacted;
mod schema;
mod text;
mod value;

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use exposed::Exposed;
pub use lint::lint_schema;
pub use redacted::Redacted;
pub use schema::{Inspection, SchemaClassification};
pub use text::{PiiString, SecretString};
pub use value::{Pii, Secret};

/// The JSON Schema keyword that holds the class of a field.
pub const KEYWORD: &str = "x-cf-data-classification";

/// What stands in place of a hidden value.
///
/// It is a constant, so it does not tell how long the value is.
pub const REDACTED: &str = "[REDACTED]";

/// The value of `class` in the mark of an opaque value.
const OPAQUE: &str = "opaque";

/// How sensitive a value is. The order is the strictness.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DataClass {
    /// Every reader of the object may see the value.
    #[default]
    Public,
    /// Personal data: it describes or identifies a person.
    Pii,
    /// It gives access to something, such as a password, a token, or a key.
    Secret,
}

impl DataClass {
    /// The class as it is written in a schema.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Pii => "pii",
            Self::Secret => "secret",
        }
    }
}

impl fmt::Display for DataClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The text is not the name of a [`DataClass`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDataClass(pub String);

impl fmt::Display for UnknownDataClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown data class `{}`", self.0)
    }
}

impl std::error::Error for UnknownDataClass {}

impl FromStr for DataClass {
    type Err = UnknownDataClass;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "public" => Ok(Self::Public),
            "pii" => Ok(Self::Pii),
            "secret" => Ok(Self::Secret),
            other => Err(UnknownDataClass(other.to_owned())),
        }
    }
}

/// Why [`SchemaClassification::redact`] replaced the whole value instead of its
/// hidden parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedactError {
    /// The schema does not declare the root, so the call is wrong.
    RootNotFound,
    /// The paths of the hidden parts need more than 64 MiB: their texts, and the
    /// list that keeps them.
    TooManyPaths,
}

impl fmt::Display for RedactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RootNotFound => "the schema does not declare the root, so everything is hidden",
            Self::TooManyPaths => "too many paths of hidden parts, so everything is hidden",
        })
    }
}

impl std::error::Error for RedactError {}

/// A mistake in the marks of a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// Where the mistake is.
    pub location: IssueLocation,
    /// What is wrong.
    pub kind: IssueKind,
}

/// Where an [`Issue`] is. The two kinds of paths look alike, and `/properties/a`
/// is valid as both.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IssueLocation {
    /// A JSON Pointer into the schema document, from [`lint_schema`].
    Schema(String),
    /// The path of the field from the inspected root, with `*` for any list
    /// element or map key, from [`SchemaClassification::inspect`].
    Field(String),
}

impl IssueLocation {
    /// The path, without its kind.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Schema(path) | Self::Field(path) => path,
        }
    }
}

/// What is wrong with a mark.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IssueKind {
    /// The mark is not one that this crate knows.
    InvalidMark(String),
    /// A keyword looks like a misprint of [`KEYWORD`].
    MisspelledKeyword(String),
    /// A keyword of the platform (`x-cf-`) that this crate does not know. It can
    /// be a wrong mark, so it hides the field.
    UnknownKeyword(String),
    /// The mark is one of the `properties` of an object, so it looks like a
    /// field. It must stand next to `properties`.
    MarkAmongProperties(String),
    /// The keyword is directly next to a `$ref`. Tools that replace a `$ref`
    /// with its target, such as GTS, lose the keyword there. Put the `$ref` into
    /// an `allOf`.
    BesideRef,
    /// The `default` contains a value for a field with the class `pii` or `secret`, so
    /// everybody who can read the schema can read it.
    DefaultWithValue,
    /// A `$ref` leads out of the document or to nothing, or it is a dynamic
    /// reference (`$dynamicRef`, `$recursiveRef`).
    UnresolvedRef(String),
    /// The value of this keyword must be a list or an object, and is not.
    MalformedKeyword(String),
    /// This value stands in the place of a schema. It can be a class that somebody
    /// wrote without the keyword.
    NotASchema(String),
    /// The schema describes so many fields, or they need so much memory, that not
    /// all of them were inspected. A field needs much memory if its path is very
    /// long, or if very many schemas describe it.
    TooManyFields,
    /// The schema does not declare the inspected root.
    RootNotFound,
    /// This pattern of `patternProperties` cannot be used, for the given reason.
    /// Its class counts for every property of the object. Only [`lint_schema`]
    /// reports it.
    UnusablePattern(String, PatternProblem),
}

impl IssueKind {
    /// How much memory the issue needs, in bytes.
    fn size(&self) -> usize {
        let text = match self {
            Self::InvalidMark(text)
            | Self::MisspelledKeyword(text)
            | Self::UnknownKeyword(text)
            | Self::MarkAmongProperties(text)
            | Self::UnresolvedRef(text)
            | Self::MalformedKeyword(text)
            | Self::NotASchema(text)
            | Self::UnusablePattern(text, _) => text.len(),
            Self::BesideRef | Self::DefaultWithValue | Self::TooManyFields | Self::RootNotFound => {
                0
            }
        };
        size_of::<Self>().saturating_add(text)
    }
}

/// Why a pattern of `patternProperties` cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PatternProblem {
    /// Rust cannot compile the pattern, or it needs too much memory.
    NotCompiled,
    /// The pattern has syntax that Rust reads differently than a JSON Schema does,
    /// or does not have at all, such as a flag or a look-around.
    ReadDifferently,
    /// The schema has more patterns than are compiled.
    TooManyPatterns,
}

impl fmt::Display for PatternProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotCompiled => "Rust cannot compile it",
            Self::ReadDifferently => "Rust does not read it as a JSON Schema does",
            Self::TooManyPatterns => "the schema has too many patterns",
        })
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let location = match self.location.as_str() {
            "" => "/",
            location => location,
        };
        write!(f, "{location}: ")?;
        match &self.kind {
            IssueKind::InvalidMark(found) => write!(f, "invalid `{KEYWORD}`: {found}"),
            IssueKind::MisspelledKeyword(found) => {
                write!(f, "unknown keyword `{found}`, did you mean `{KEYWORD}`?")
            }
            IssueKind::UnknownKeyword(found) => {
                write!(f, "unknown keyword `{found}`, only `{KEYWORD}` is known")
            }
            IssueKind::MarkAmongProperties(found) => write!(
                f,
                "`{found}` is one of the `properties`, put it next to `properties`"
            ),
            IssueKind::BesideRef => write!(
                f,
                "`{KEYWORD}` next to a `$ref` can get lost, put the `$ref` into an `allOf`"
            ),
            IssueKind::DefaultWithValue => f.write_str(
                "the `default` of a personal or secret field is visible in the schema, remove it",
            ),
            IssueKind::UnresolvedRef(target) => write!(f, "cannot follow the `$ref` `{target}`"),
            IssueKind::MalformedKeyword(found) => {
                write!(f, "the value of `{found}` has a wrong JSON type")
            }
            IssueKind::NotASchema(found) => write!(f, "`{found}` is not a schema"),
            IssueKind::TooManyFields => f.write_str(
                "the schema has too many fields, or they need too much memory, to inspect",
            ),
            IssueKind::RootNotFound => f.write_str("the schema does not declare this path"),
            IssueKind::UnusablePattern(found, problem) => write!(
                f,
                "the pattern `{found}` cannot be used, because {problem}, so its class counts \
                 for every property"
            ),
        }
    }
}

/// A valid value of [`KEYWORD`].
enum Mark<'a> {
    Class(DataClass),
    Opaque(Vec<&'a str>),
}

/// Reads a mark strictly: whatever is not known is an error, so a later form of
/// the mark hides a value here instead of showing it.
fn parse_mark(value: &Value) -> Result<Mark<'_>, String> {
    let invalid = || value.to_string();
    match value {
        Value::String(class) => class
            .parse()
            .map(Mark::Class)
            .map_err(|_: UnknownDataClass| invalid()),
        Value::Object(map)
            if map.len() == 2 && map.get("class").and_then(Value::as_str) == Some(OPAQUE) =>
        {
            let paths = map
                .get("pii")
                .and_then(Value::as_array)
                .filter(|paths| !paths.is_empty())
                .ok_or_else(invalid)?;
            paths
                .iter()
                .map(|path| path.as_str().filter(|p| is_field_pointer(p)))
                .collect::<Option<Vec<_>>>()
                .map(Mark::Opaque)
                .ok_or_else(invalid)
        }
        _ => Err(invalid()),
    }
}

/// Whether an entry of `properties` is a mark and not the schema of a field.
fn is_mark_among_properties(entry: &Value) -> bool {
    match entry {
        Value::Bool(_) => false,
        // No keyword of a JSON Schema is called `class`, so the mark is meant, even if
        // its paths are wrong.
        Value::Object(map) => map.get("class").and_then(Value::as_str) == Some(OPAQUE),
        _ => true,
    }
}

/// A JSON Pointer to something inside a value: not empty, no empty segment,
/// and only the escapes `~0` and `~1`. `*` and `-` are not supported. They look
/// like "every element", so they must not be ignored.
fn is_field_pointer(pointer: &str) -> bool {
    pointer.strip_prefix('/').is_some_and(|rest| {
        rest.split('/').all(|segment| {
            !matches!(segment, "" | "*" | "-")
                && segment
                    .split('~')
                    .skip(1)
                    .all(|tail| tail.starts_with(['0', '1']))
        })
    })
}

/// The unescaped segments of a JSON Pointer.
fn pointer_segments(pointer: &str) -> impl Iterator<Item = String> + '_ {
    pointer
        .split('/')
        .skip(1)
        .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
}

/// `base` extended by one segment.
fn join_pointer(base: &str, segment: &str) -> String {
    let segment = escape_segment(segment);
    // Exactly as large as needed: a text that grows step by step can reserve twice
    // the size of a long `base`.
    let mut pointer = String::with_capacity(base.len() + 1 + segment.len());
    pointer.push_str(base);
    pointer.push('/');
    pointer.push_str(&segment);
    pointer
}

fn escape_segment(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}
