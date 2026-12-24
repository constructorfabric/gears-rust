//! Prints and serializes values without the parts that are not for everybody.

use std::any::type_name;
use std::fmt;

use schemars::JsonSchema;
use serde::ser::Error;
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::{DataClass, REDACTED, SchemaClassification};

/// A value without its personal and secret fields, for a log, an error, or an
/// answer of an API.
///
/// By default it shows only public fields and writes [`REDACTED`] instead of the
/// others. It can be printed with `{}` and `{:?}`, and it can be serialized.
///
/// ```
/// use serde_json::{Value, json};
/// use toolkit_data_classification::{DataClass, Exposed, PiiString, Redacted};
///
/// #[derive(serde::Serialize, schemars::JsonSchema)]
/// struct User {
///     email: Exposed<PiiString>,
///     id: u32,
/// }
/// let user = User { email: "maria@example.com".into(), id: 1 };
///
/// // For a log
/// assert_eq!(Redacted::new(&user).to_string(), r#"{"email":"[REDACTED]","id":1}"#);
///
/// // For a reader who may see personal data
/// let answer = Redacted::new(&user).visible_to(DataClass::Pii);
/// assert_eq!(serde_json::to_value(answer)?, json!({ "id": 1, "email": "maria@example.com" }));
/// # Ok::<(), serde_json::Error>(())
/// ```
///
/// A field that is serialized but is not in the schema, such as one with
/// `#[schemars(skip)]`, is hidden too, because nobody could classify it. This is
/// not possible if the schema allows any other property, for example because the
/// struct also has a flattened map.
///
/// `schemars` keeps the value type of only one flattened map. Do not flatten two of
/// them if one has personal values: they can be visible.
///
/// Prefer [`SecretString`](crate::SecretString) and
/// [`PiiString`](crate::PiiString) for the fields: this wrapper protects only
/// where it is used.
pub struct Redacted<'a, T: ?Sized> {
    value: &'a T,
    visible: DataClass,
    mask: Value,
}

impl<'a, T: ?Sized> Redacted<'a, T> {
    /// Shows only the public fields of `value`.
    #[must_use]
    pub fn new(value: &'a T) -> Self {
        Self {
            value,
            visible: DataClass::Public,
            mask: Value::from(REDACTED),
        }
    }

    /// Shows every field up to the class `visible`.
    ///
    /// The caller must have checked that the reader may see this class. Do not use
    /// it for a log.
    #[must_use]
    pub fn visible_to(mut self, visible: DataClass) -> Self {
        self.visible = visible;
        self
    }

    /// Writes `mask` instead of a hidden value, for example `null`.
    #[must_use]
    pub fn mask(mut self, mask: Value) -> Self {
        self.mask = mask;
        self
    }
}

impl<T: Serialize + JsonSchema + ?Sized + 'static> Redacted<'_, T> {
    fn to_redacted_value(&self) -> Result<Value, CannotSerialize<T>> {
        // The text of the error can contain values.
        let mut value = serde_json::to_value(self.value).map_err(|_| CannotSerialize::new())?;
        SchemaClassification::of::<T>().redact_instance(&mut value, self.visible, &self.mask);
        Ok(value)
    }
}

impl<T: Serialize + JsonSchema + ?Sized + 'static> Serialize for Redacted<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_redacted_value()
            .map_err(S::Error::custom)?
            .serialize(serializer)
    }
}

impl<T: Serialize + JsonSchema + ?Sized + 'static> fmt::Display for Redacted<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.to_redacted_value() {
            Ok(value) => write!(f, "{value}"),
            Err(error) => write!(f, "<{error}>"),
        }
    }
}

impl<T: Serialize + JsonSchema + ?Sized + 'static> fmt::Debug for Redacted<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Names the type, but not the value.
struct CannotSerialize<T: ?Sized>(std::marker::PhantomData<T>);

impl<T: ?Sized> CannotSerialize<T> {
    const fn new() -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<T: ?Sized> fmt::Display for CannotSerialize<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} cannot be serialized", type_name::<T>())
    }
}
