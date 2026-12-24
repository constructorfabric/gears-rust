//! Values of any type that hide themselves, see [`Pii`] and [`Secret`].

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::DataClass;

/// Defines what [`Pii`] and [`Secret`] have in common.
macro_rules! redacted_value {
    ($name:ident $(: $bound:ident)?, class = $class:expr, noun = $noun:literal) => {
        impl<T $(: $bound)?> $name<T> {
            /// Wraps a plain value.
            pub fn new(value: T) -> Self {
                Self(value)
            }

            /// Gives read access to the plain value.
            ///
            /// Do not log the result, and do not put it into the text of an error.
            #[must_use]
            pub fn expose(&self) -> &T {
                &self.0
            }
        }

        impl<T $(: $bound)?> From<T> for $name<T> {
            fn from(value: T) -> Self {
                Self(value)
            }
        }

        impl<T $(: $bound)?> From<T> for crate::Exposed<$name<T>> {
            fn from(value: T) -> Self {
                Self($name(value))
            }
        }

        impl<T $(: $bound)?> std::fmt::Debug for $name<T> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(crate::REDACTED)
            }
        }

        /// Writes the text [`REDACTED`](crate::REDACTED), never the value.
        ///
        /// Use [`Exposed`](crate::Exposed) for a field that must contain the value.
        impl<T $(: $bound)?> serde::Serialize for $name<T> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(crate::REDACTED)
            }
        }

        impl<T: serde::Serialize $(+ $bound)?> serde::Serialize for crate::Exposed<$name<T>> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.expose().serialize(serializer)
            }
        }

        /// Reads a value. The error never contains it.
        ///
        /// The text [`REDACTED`](crate::REDACTED) is an error, because then the value
        /// was lost when it was written. To recognize it, `T` must be `Serialize` too.
        impl<'de, T> serde::Deserialize<'de> for $name<T>
        where
            T: serde::Deserialize<'de> + serde::Serialize $(+ $bound)?,
        {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                use serde::de::Error;

                // The error of `T` can quote the value, so it is replaced.
                let value = T::deserialize(deserializer).map(Self).map_err(|_| {
                    D::Error::custom(concat!("invalid ", $noun, " (details withheld)"))
                })?;
                if is_redacted_form(&value.0) {
                    return Err(D::Error::custom(concat!(
                        "invalid ", $noun, ": it is the redacted form, not the value"
                    )));
                }
                Ok(value)
            }
        }

        impl<T: schemars::JsonSchema $(+ $bound)?> schemars::JsonSchema for $name<T> {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                format!(concat!(stringify!($name), "_{}"), T::schema_name()).into()
            }

            fn schema_id() -> std::borrow::Cow<'static, str> {
                format!(concat!(module_path!(), "::", stringify!($name), "<{}>"), T::schema_id())
                    .into()
            }

            // The class then stands in the field itself, like a mark.
            fn inline_schema() -> bool {
                true
            }

            fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                let mut schema = generator.subschema_for::<T>();
                crate::classify::mark_class(&mut schema, $class);
                schema
            }
        }

        // `#[derive(ToSchema)]` cannot add an extension to a wrapper. The code that
        // it generates for a field with a generic type calls this trait. The trait is
        // hidden in `utoipa`, so `Cargo.toml` accepts only patch releases of it.
        #[cfg(feature = "utoipa")]
        impl<T: utoipa::__dev::ComposeSchema $(+ $bound)?> utoipa::__dev::ComposeSchema
            for $name<T>
        {
            fn compose(
                generics: Vec<utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>>,
            ) -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
                let inner = generics
                    .first()
                    .cloned()
                    .unwrap_or_else(|| T::compose(Vec::new()));
                utoipa::openapi::AllOfBuilder::new()
                    .item(inner)
                    .extensions(Some(
                        utoipa::openapi::extensions::ExtensionsBuilder::new()
                            .add(crate::KEYWORD, $class.as_str())
                            .build(),
                    ))
                    .into()
            }
        }

        #[cfg(feature = "utoipa")]
        impl<T: utoipa::ToSchema + utoipa::__dev::ComposeSchema $(+ $bound)?> utoipa::ToSchema
            for $name<T>
        {
            fn schemas(
                schemas: &mut Vec<(
                    String,
                    utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
                )>,
            ) {
                T::schemas(schemas);
            }
        }
    };
}

/// Personal data that is not a text: a date of birth, an IP address, the id of a
/// person, an address, a list of measurements.
///
/// For a text, use [`PiiString`](crate::PiiString).
///
/// - `{:?}` and `Serialize` write the text [`REDACTED`](crate::REDACTED).
/// - There is no `Display`.
/// - The JSON Schema is the one of `T` with the class `pii`.
/// - The memory is **not** wiped on drop: most types cannot do that.
///
/// The field of an answer is then a text, although the schema says, for example,
/// `integer`. If a client reads the field, leave it out, or use
/// [`Exposed<Pii<T>>`](crate::Exposed) and hide it as `null`.
///
/// Write `Option<Pii<T>>` and not `Pii<Option<T>>`, so that `None` is `null`. `T`
/// must not hide itself, such as a struct around a `PiiString`: it cannot be read.
///
/// ```
/// use toolkit_data_classification::Pii;
///
/// #[derive(Debug)]
/// struct Person {
///     id: u32,
///     birth_year: Pii<u16>,
/// }
/// let person = Person { id: 1, birth_year: 1990.into() };
///
/// assert_eq!(format!("{person:?}"), "Person { id: 1, birth_year: [REDACTED] }");
/// assert_eq!(*person.birth_year.expose(), 1990);
/// ```
///
/// ```compile_fail
/// let birth_year = toolkit_data_classification::Pii::new(1990);
/// let text = format!("born in {birth_year}");
/// ```
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Pii<T>(T);

redacted_value!(Pii, class = DataClass::Pii, noun = "personal data");

impl<T> Pii<T> {
    /// Returns the plain value, which can be printed. Prefer
    /// [`expose`](Self::expose).
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0
    }
}

/// A value that gives access to something and is not a text: the bytes of a key,
/// or a struct with credentials.
///
/// For a text, use [`SecretString`](crate::SecretString).
///
/// It works like [`Pii`], with these differences:
///
/// - The JSON Schema has the class `secret`.
/// - There is no `==`, because its duration tells how much of a guess is right.
/// - The memory is wiped on drop, so `T` must be [`Zeroize`]. A struct can derive it.
///
/// ```
/// use toolkit_data_classification::Secret;
///
/// let key = Secret::new([7_u8; 32]);
///
/// assert_eq!(format!("{key:?}"), "[REDACTED]");
/// assert_eq!(key.expose()[0], 7);
/// ```
///
/// ```compile_fail
/// let same = toolkit_data_classification::Secret::new([7_u8; 32]) == toolkit_data_classification::Secret::new([7_u8; 32]);
/// ```
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Secret<T: Zeroize>(T);

redacted_value!(Secret: Zeroize, class = DataClass::Secret, noun = "secret");

/// Whether `value` is written as [`REDACTED`](crate::REDACTED).
///
/// It does not copy the value, because the copy would not be wiped.
fn is_redacted_form(value: &impl serde::Serialize) -> bool {
    use std::fmt::{Display, Formatter, Result, Write, write};

    struct Written<'a, T>(&'a T);
    impl<T: serde::Serialize> Display for Written<'_, T> {
        fn fmt(&self, f: &mut Formatter<'_>) -> Result {
            // Fails for everything that is not one simple value.
            self.0.serialize(f)
        }
    }
    /// The part of the expected text that was not written yet.
    struct Expected(&'static str);
    impl Write for Expected {
        fn write_str(&mut self, part: &str) -> Result {
            self.0 = self.0.strip_prefix(part).ok_or(std::fmt::Error)?;
            Ok(())
        }
    }

    let mut expected = Expected(crate::REDACTED);
    write(&mut expected, format_args!("{}", Written(value))).is_ok() && expected.0.is_empty()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "value_tests.rs"]
mod value_tests;
