//! A field that is written with its plain value, see [`Exposed`].

#[cfg(doc)]
use crate::{Pii, PiiString, REDACTED, Secret, SecretString};

/// A field that is serialized with its plain value.
///
/// [`SecretString`], [`PiiString`], [`Secret`], and [`Pii`] cannot be serialized:
/// a struct with such a field does not compile with `#[derive(Serialize)]`. So the
/// developer must decide what happens with the value. Wrap the type of a field that
/// must contain it, for example in an event, in a request to another service, in a
/// row of a database, or in an answer to a reader who may see it:
///
/// ```
/// use toolkit_data_classification::{Exposed, PiiString};
///
/// #[derive(Debug, serde::Serialize)]
/// struct Invitation {
///     #[serde(skip_serializing)]
///     sender: PiiString,
///     recipients: Vec<Exposed<PiiString>>,
/// }
/// let invitation = Invitation {
///     sender: "maria@example.com".into(),
///     recipients: vec!["tom@example.com".into()],
/// };
///
/// assert_eq!(
///     serde_json::to_value(&invitation).unwrap(),
///     serde_json::json!({ "recipients": ["tom@example.com"] })
/// );
/// assert_eq!(
///     format!("{invitation:?}"),
///     "Invitation { sender: [REDACTED], recipients: [[REDACTED]] }"
/// );
/// ```
///
/// Only `Serialize` changes. `Debug` still hides the value, and the JSON Schema
/// still has the class, so [`Redacted`](crate::Redacted) and
/// [`SchemaClassification`](crate::SchemaClassification) can hide the value from a
/// reader. [`REDACTED`] is what they write.
///
/// Do not give such a field a default value in `#[serde(default)]`: the default is
/// also in the JSON Schema, as plain text.
///
/// It is a type and not a `serialize_with` function, because GTS does not use
/// `serialize_with` in a type that is derived from another one.
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct Exposed<T>(pub T);

impl<T> std::ops::Deref for Exposed<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Exposed<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Exposed<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self)
    }
}

impl<T: schemars::JsonSchema> schemars::JsonSchema for Exposed<T> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        T::schema_name()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        T::schema_id()
    }

    fn inline_schema() -> bool {
        T::inline_schema()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        T::json_schema(generator)
    }
}
