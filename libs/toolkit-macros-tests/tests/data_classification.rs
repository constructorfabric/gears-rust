//! The macros of `ToolKit` with the types of `toolkit-data-classification`.
//!
//! These are also the two examples of the guide that need `ToolKit`. They cannot be
//! documentation tests of the crate, so a test below compares them with the guide.

use serde_json::{Value, json};
use toolkit::var_expand::ExpandVars;
use toolkit_data_classification::{DataClass, Exposed, Pii, PiiString, Redacted, SecretString};
use utoipa::{PartialSchema, ToSchema};
use uuid::Uuid;

#[derive(Debug, serde::Deserialize, toolkit_macros::ExpandVars)]
struct Config {
    #[expand_vars]
    client_secret: SecretString, // "${CLIENT_SECRET}" in the YAML file
}

#[toolkit_macros::api_dto(response)]
#[derive(schemars::JsonSchema)]
pub struct UserDto {
    pub id: Uuid,
    // `.mask(Value::Null)` hides both as `null`, so both can be `null` in the schema.
    pub email: Option<Exposed<PiiString>>,
    pub birth_year: Option<Exposed<Pii<u16>>>,
}

/// A config that is expanded and then written again, for example to merge it.
#[derive(Debug, serde::Serialize, serde::Deserialize, toolkit_macros::ExpandVars)]
struct DbConfig {
    host: String,
    #[expand_vars]
    #[serde(default)]
    password: Option<Exposed<SecretString>>,
}

#[test]
fn a_secret_in_a_config_is_expanded_and_stays_hidden() {
    let mut config: Config =
        serde_json::from_value(json!({ "client_secret": "${TOOLKIT_TEST_CLIENT_SECRET}" }))
            .unwrap();
    temp_env::with_var("TOOLKIT_TEST_CLIENT_SECRET", Some("s3cr3t"), || {
        config.expand_vars().unwrap();
    });

    assert_eq!(config.client_secret.expose(), "s3cr3t");
    assert_eq!(format!("{:?}", config.client_secret), "[REDACTED]");
    assert!(!format!("{config:?}").contains("s3cr3t"));
}

#[test]
fn a_dto_shows_personal_data_only_to_a_reader_who_may_see_it() {
    assert_eq!(
        answer(DataClass::Pii).unwrap(),
        json!({ "id": Uuid::nil(), "email": "maria@example.com", "birth_year": 1990 })
    );
    assert_eq!(
        answer(DataClass::Public).unwrap(),
        json!({ "id": Uuid::nil(), "email": null, "birth_year": null })
    );
}

/// What a reader with the class `visible` gets.
fn answer(visible: DataClass) -> serde_json::Result<Value> {
    let user = UserDto {
        id: Uuid::nil(),
        email: Some("maria@example.com".into()),
        birth_year: Some(Exposed(Pii::new(1990))),
    };
    serde_json::to_value(Redacted::new(&user).visible_to(visible).mask(Value::Null))
}

/// A client with a typed model reads both answers: a hidden field is `null`, and the
/// `OpenAPI` document says that it can be `null`.
#[test]
fn both_answers_of_a_dto_fit_its_openapi_schema() {
    let mut components = Vec::new();
    UserDto::schemas(&mut components);
    let mut schemas: serde_json::Map<String, Value> = components
        .into_iter()
        .map(|(name, schema)| (name, serde_json::to_value(schema).unwrap()))
        .collect();
    schemas.insert(
        "UserDto".to_owned(),
        serde_json::to_value(UserDto::schema()).unwrap(),
    );
    let document = json!({
        "$ref": "#/components/schemas/UserDto",
        "components": { "schemas": schemas }
    });
    let validator = jsonschema::validator_for(&document).unwrap();

    for visible in [DataClass::Pii, DataClass::Public] {
        let answer = answer(visible).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&answer)
            .map(|error| format!("{}: {error}", error.instance_path()))
            .collect();
        assert_eq!(
            errors, [""; 0],
            "{visible}: {answer} does not fit {document}"
        );
    }
    // The check is not empty: a field that cannot be `null` is refused.
    assert!(!validator.is_valid(&json!({ "id": null, "email": null, "birth_year": null })));
}

/// The way of `toolkit/src/bootstrap/oop.rs` and `toolkit-db`: the config is
/// expanded, written as JSON to merge it, and read again.
#[test]
fn a_config_with_a_secret_is_expanded_merged_and_read_again() {
    let mut config: DbConfig =
        serde_json::from_value(json!({ "host": "db", "password": "${TOOLKIT_TEST_DB_PASSWORD}" }))
            .unwrap();
    temp_env::with_var("TOOLKIT_TEST_DB_PASSWORD", Some("p4ss"), || {
        config.expand_vars().unwrap();
    });

    let mut merged = serde_json::to_value(&config).unwrap();
    assert_eq!(merged, json!({ "host": "db", "password": "p4ss" }));
    merged["host"] = json!("replica");
    let read: DbConfig = serde_json::from_value(merged).unwrap();

    assert_eq!(read.host, "replica");
    assert_eq!(read.password.as_ref().unwrap().expose(), "p4ss");
    assert!(!format!("{read:?}").contains("p4ss"), "{read:?}");
}

#[test]
fn the_openapi_schema_of_a_dto_has_the_classes() {
    // The fields refer to components, and the class is in the component.
    let mut components = Vec::new();
    UserDto::schemas(&mut components);
    let classes: Vec<(String, Value)> = components
        .into_iter()
        .map(|(name, schema)| {
            let schema = serde_json::to_value(schema).unwrap();
            (name, schema["x-cf-data-classification"].clone())
        })
        .filter(|(_, class)| !class.is_null())
        .collect();

    assert_eq!(classes.len(), 2, "{classes:?}");
    assert!(
        classes.iter().all(|(_, class)| class == "pii"),
        "{classes:?}"
    );
}

#[test]
fn the_guide_shows_these_examples() {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let guide = include_str!("../../../docs/toolkit_unified_system/17_data_classification.md");
    let source = words(include_str!("data_classification.rs"));

    for start in [
        "#[derive(Debug, serde::Deserialize, toolkit_macros::ExpandVars)]",
        "#[toolkit_macros::api_dto(response)]",
    ] {
        let (_, rest) = guide
            .split_once(&format!("```rust,ignore\n{start}"))
            .unwrap();
        let shown = format!("{start}{}", rest.split("```").next().unwrap());
        assert!(source.contains(&words(&shown)), "{shown}");
    }
}
