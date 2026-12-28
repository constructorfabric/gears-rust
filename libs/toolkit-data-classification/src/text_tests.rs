use zeroize::Zeroize;

use crate::{Exposed, PiiString, SecretString};

const VALUE: &str = "maria@example.com";

macro_rules! tests_for {
    ($module:ident, $name:ident, $class:literal) => {
        mod $module {
            use super::*;

            #[test]
            fn debug_hides_the_value_and_its_length() {
                for value in ["", VALUE] {
                    assert_eq!(format!("{:?}", $name::new(value)), "[REDACTED]");
                }
                assert_eq!(
                    format!("{:?}", Some($name::new(VALUE))),
                    "Some([REDACTED])"
                );
            }

            #[test]
            fn the_value_can_be_read_on_purpose() {
                let value = $name::from(VALUE);

                assert_eq!(value.expose(), VALUE);
                assert_eq!($name::from(VALUE.to_owned()).expose(), VALUE);
            }

            #[test]
            fn zeroize_clears_the_buffer() {
                fn is_wiped_on_drop<T: zeroize::ZeroizeOnDrop>(_: &T) {}
                let mut value = $name::new(VALUE);
                is_wiped_on_drop(&value);

                value.zeroize();

                assert_eq!(value.expose(), "");
            }

            /// The plain type has no `Serialize`: the documentation of the type has a
            /// `compile_fail` example. So a field is either exposed or skipped.
            #[test]
            fn a_field_is_serialized_with_the_value_or_not_at_all() {
                #[derive(serde::Serialize)]
                struct Holder {
                    #[serde(skip_serializing)]
                    skipped: $name,
                    exposed: Exposed<$name>,
                    exposed_option: Option<Exposed<$name>>,
                    exposed_list: Vec<Exposed<$name>>,
                }
                let value = || $name::new(VALUE);

                let holder = Holder {
                    skipped: value(),
                    exposed: value().into(),
                    exposed_option: Some(VALUE.into()),
                    exposed_list: vec![VALUE.into()],
                };

                assert_eq!(holder.skipped.expose(), VALUE);
                assert_eq!(
                    serde_json::to_value(holder).unwrap(),
                    serde_json::json!({
                        "exposed": VALUE,
                        "exposed_option": VALUE,
                        "exposed_list": [VALUE]
                    })
                );
            }

            #[test]
            fn an_exposed_field_differs_only_in_its_serialization() {
                let exposed = Exposed::<$name>::from(VALUE.to_owned());

                assert_eq!(format!("{exposed:?}"), "[REDACTED]");
                assert_eq!(exposed.expose(), VALUE);
                assert_eq!(
                    schemars::schema_for!(Exposed<$name>).to_value(),
                    schemars::schema_for!($name).to_value()
                );
                let written = serde_json::to_string(&exposed).unwrap();
                let read: Exposed<$name> = serde_json::from_str(&written).unwrap();
                assert_eq!(read.expose(), VALUE);
            }

            #[test]
            fn deserialize_reads_the_value_and_never_quotes_it() {
                let value: $name = serde_json::from_value(VALUE.into()).unwrap();
                assert_eq!(value.expose(), VALUE);

                let error = serde_json::from_str::<$name>("123456").unwrap_err();
                assert!(
                    error.to_string().contains("not a readable string"),
                    "{error}"
                );
                assert!(!error.to_string().contains("123456"), "{error}");
            }

            /// Otherwise a value that was lost would look like a real one. `Redacted`
            /// and a log write this text.
            #[test]
            fn the_redacted_form_cannot_be_read_back() {
                let written = serde_json::json!(crate::REDACTED);

                let error = serde_json::from_value::<$name>(written.clone()).unwrap_err();
                assert!(error.to_string().contains("redacted form"), "{error}");

                let error = serde_json::from_value::<Exposed<$name>>(written).unwrap_err();
                assert!(error.to_string().contains("redacted form"), "{error}");
            }

            #[test]
            fn the_json_schema_has_the_class() {
                assert_eq!(
                    schemars::schema_for!($name).to_value(),
                    serde_json::json!({
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "title": stringify!($name),
                        "type": "string",
                        "x-cf-data-classification": $class
                    })
                );
            }

            #[cfg(feature = "utoipa")]
            #[test]
            fn the_openapi_schema_has_the_class() {
                let schema = <$name as utoipa::PartialSchema>::schema();

                assert_eq!(
                    serde_json::to_value(schema).unwrap(),
                    serde_json::json!({
                        "type": "string",
                        "x-cf-data-classification": $class
                    })
                );
            }
        }
    };
}

tests_for!(secret_string, SecretString, "secret");
tests_for!(pii_string, PiiString, "pii");

#[test]
fn a_secret_converts_to_the_type_of_secrecy_and_back() {
    let theirs = secrecy::SecretString::from(SecretString::new(VALUE));
    assert_eq!(secrecy::ExposeSecret::expose_secret(&theirs), VALUE);

    assert_eq!(SecretString::from(theirs).expose(), VALUE);
}

/// As `secrecy::SecretString`, so that generic code for `secrecy` takes this type.
#[test]
fn a_secret_has_the_traits_of_secrecy() {
    use secrecy::{ExposeSecret, ExposeSecretMut};

    fn length(secret: &impl ExposeSecret<str>) -> usize {
        secret.expose_secret().len()
    }
    let mut token = SecretString::new("t-1");

    assert_eq!(length(&token), 3);
    token.expose_secret_mut().make_ascii_uppercase();
    assert_eq!(token.expose(), "T-1");
}

/// For a field with `#[serde(default)]`, as `secrecy::SecretString`.
#[test]
fn the_default_of_a_secret_is_empty() {
    #[derive(serde::Deserialize)]
    struct Config {
        #[serde(default)]
        client_secret: SecretString,
    }

    let config: Config = serde_json::from_str("{}").unwrap();

    assert_eq!(config.client_secret.expose(), "");
}

#[test]
fn personal_data_can_be_taken_out() {
    assert_eq!(PiiString::new(VALUE).into_inner(), VALUE);
}

#[test]
fn personal_data_can_be_compared() {
    assert_eq!(PiiString::new("a"), PiiString::new("a"));
    assert_ne!(PiiString::new("a"), PiiString::new("b"));
}

/// The names of two components must differ, and every `$ref` must have a target.
#[cfg(feature = "utoipa")]
#[test]
fn every_type_can_be_a_field_of_a_dto() {
    use utoipa::{PartialSchema, ToSchema};

    #[derive(ToSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Dto {
        token: SecretString,
        email: PiiString,
        phones: Vec<Exposed<PiiString>>,
        key: Option<Exposed<SecretString>>,
    }
    let mut components = Vec::new();
    Dto::schemas(&mut components);
    let components: std::collections::BTreeMap<_, _> = components
        .into_iter()
        .map(|(name, schema)| (name, serde_json::to_value(schema).unwrap()))
        .collect();
    let dto = serde_json::to_value(Dto::schema()).unwrap();

    for (field, class) in [
        ("/properties/token/$ref", "secret"),
        ("/properties/email/$ref", "pii"),
        ("/properties/phones/items/$ref", "pii"),
        ("/properties/key/oneOf/1/$ref", "secret"),
    ] {
        let target = dto.pointer(field).and_then(|name| name.as_str());
        let name = target.and_then(|name| name.strip_prefix("#/components/schemas/"));
        let component = name.and_then(|name| components.get(name));
        assert_eq!(
            component.map(|schema| &schema["x-cf-data-classification"]),
            Some(&serde_json::json!(class)),
            "{field} in {dto}, components: {components:?}"
        );
    }
}
