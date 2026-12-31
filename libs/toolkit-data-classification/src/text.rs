//! Texts that hide themselves, see [`SecretString`] and [`PiiString`].

/// Defines a text that hides itself wherever it is printed, and that cannot be
/// serialized by accident.
macro_rules! redacted_string {
    (
        $(#[$doc:meta])*
        $name:ident, class = $class:literal, noun = $noun:literal
    ) => {
        $(#[$doc])*
        #[derive(Clone, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
        pub struct $name(String);

        impl $name {
            /// Wraps a plain value.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Gives read access to the plain value.
            ///
            /// Do not log the result, and do not put it into the text of an error.
            #[must_use]
            pub fn expose(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<$name> for $crate::Exposed<$name> {
            fn from(value: $name) -> Self {
                Self(value)
            }
        }

        impl From<String> for $crate::Exposed<$name> {
            fn from(value: String) -> Self {
                Self(value.into())
            }
        }

        impl From<&str> for $crate::Exposed<$name> {
            fn from(value: &str) -> Self {
                Self(value.into())
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str($crate::REDACTED)
            }
        }

        // The plain type has no `Serialize`, see the documentation of the type.
        /// Writes the value.
        impl serde::Serialize for $crate::Exposed<$name> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.expose())
            }
        }

        /// Reads a text. The error never contains the value.
        ///
        /// [`REDACTED`](crate::REDACTED) is an error, because then the value was lost
        /// when it was written: somebody stored or sent what
        /// [`Redacted`](crate::Redacted) or a log shows.
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                use serde::de::Error;

                // serde's own type error quotes the offending value (a numeric password
                // is "invalid type: integer `123456`"), so it is replaced, not forwarded.
                let value = <String as serde::Deserialize>::deserialize(deserializer).map_err(|_| {
                    D::Error::custom(concat!(
                        "invalid ", $noun, ": not a readable string (details withheld)"
                    ))
                })?;
                if value == $crate::REDACTED {
                    return Err(D::Error::custom(concat!(
                        "invalid ", $noun, ": it is the redacted form, not the value"
                    )));
                }
                Ok(Self(value))
            }
        }

        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            // A generated GTS type schema must not have references into `$defs`.
            fn inline_schema() -> bool {
                true
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "string",
                    ($crate::KEYWORD): $class,
                })
            }
        }

        #[cfg(feature = "utoipa")]
        impl utoipa::PartialSchema for $name {
            fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
                utoipa::openapi::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::String)
                    .extensions(Some(
                        utoipa::openapi::extensions::ExtensionsBuilder::new()
                            .add($crate::KEYWORD, $class)
                            .build(),
                    ))
                    .into()
            }
        }

        #[cfg(feature = "utoipa")]
        impl utoipa::ToSchema for $name {}

    };
}

redacted_string! {
    /// A password, a token, a key, or another text that gives access to something.
    ///
    /// It works like `secrecy::SecretString`, and it also has a JSON Schema. The value
    /// cannot get out by accident:
    ///
    /// - `{:?}` writes [`REDACTED`](crate::REDACTED).
    /// - There is no `Display`, so `format!("Bearer {token}")` does not compile.
    /// - There is no `Serialize`, so a struct with such a field cannot be serialized
    ///   before somebody decides what happens with the value. Use
    ///   [`Exposed<SecretString>`](crate::Exposed) for a field that must contain it,
    ///   or `#[serde(skip_serializing)]` for a field that must not be written.
    /// - There is no `==`, because its duration tells how much of a guess is right.
    ///   Compare with a constant-time function, for example from the crate `subtle`.
    /// - The JSON Schema has the class `secret`.
    /// - The memory is wiped on drop.
    ///
    /// [`expose`](Self::expose) gives the value, for example to build an HTTP header.
    /// The traits `ExposeSecret` and `ExposeSecretMut` of `secrecy` are implemented
    /// too, so generic code for `secrecy` takes this type.
    ///
    /// ```compile_fail
    /// let token = toolkit_data_classification::SecretString::new("t-1");
    /// let header = format!("Bearer {token}");
    /// ```
    ///
    /// ```compile_fail
    /// use toolkit_data_classification::SecretString;
    ///
    /// let is_equal = SecretString::new("t-1") == SecretString::new("t-1");
    /// ```
    ///
    /// ```compile_fail
    /// use toolkit_data_classification::SecretString;
    ///
    /// #[derive(serde::Serialize)]
    /// struct TokenIssued {
    ///     token: SecretString,
    /// }
    /// ```
    SecretString, class = "secret", noun = "secret"
}

redacted_string! {
    /// An email address, a name, a phone number, or another text about a person.
    ///
    /// It works like [`SecretString`]:
    ///
    /// - `{:?}` writes [`REDACTED`](crate::REDACTED).
    /// - There is no `Display`, so `format!("Hello {name}")` does not compile.
    /// - There is no `Serialize`. Personal data must usually arrive in a database, in
    ///   an event, or in an answer, so the normal type of such a field is
    ///   [`Exposed<PiiString>`](crate::Exposed). [`Redacted`](crate::Redacted) then
    ///   hides it from a reader who may not see it.
    /// - The JSON Schema has the class `pii`.
    /// - The memory is wiped on drop.
    ///
    /// Two values can be compared. A value cannot be the key of a `HashMap`: the
    /// class of a key is not in the JSON Schema, so nothing would hide it.
    ///
    /// [`expose`](Self::expose) gives the value.
    ///
    /// ```compile_fail
    /// let name = toolkit_data_classification::PiiString::new("Maria");
    /// let greeting = format!("Hello {name}");
    /// ```
    ///
    /// ```compile_fail
    /// use toolkit_data_classification::PiiString;
    ///
    /// #[derive(serde::Serialize)]
    /// struct Called {
    ///     phone: PiiString,
    /// }
    /// ```
    #[derive(PartialEq, Eq)]
    PiiString, class = "pii", noun = "personal data"
}

impl PiiString {
    /// Returns the plain value without a copy.
    ///
    /// The result is a normal `String`: it is not wiped from memory, and it can be
    /// printed. Prefer [`expose`](Self::expose).
    #[must_use]
    pub fn into_inner(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

/// An empty secret, as `secrecy::SecretString` has it, for a field with
/// `#[serde(default)]`.
impl Default for SecretString {
    fn default() -> Self {
        Self(String::new())
    }
}

/// So generic code for the `secrecy` crate takes this type.
impl secrecy::ExposeSecret<str> for SecretString {
    fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl secrecy::ExposeSecretMut<str> for SecretString {
    fn expose_secret_mut(&mut self) -> &mut str {
        &mut self.0
    }
}

/// So a value can be passed to an API that uses the type of the `secrecy` crate.
impl From<SecretString> for secrecy::SecretString {
    fn from(value: SecretString) -> Self {
        // From `&str`: a `String` can be reallocated, and its old memory is not wiped.
        value.expose().into()
    }
}

impl From<secrecy::SecretString> for SecretString {
    fn from(value: secrecy::SecretString) -> Self {
        secrecy::ExposeSecret::expose_secret(&value).into()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "text_tests.rs"]
mod text_tests;
