//! The macros of `ToolKit` with the types of `toolkit-data-classification`.
//!
//! These are also the two examples of the guide that need `ToolKit`. They cannot be
//! documentation tests of the crate, so a test below compares them with the guide.

use serde_json::{Value, json};
use toolkit::var_expand::ExpandVars;
use toolkit_data_classification::{DataClass, Exposed, Pii, PiiString, Redacted, SecretString};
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
    pub email: Exposed<PiiString>,
    pub birth_year: Option<Exposed<Pii<u16>>>, // `.mask(Value::Null)` hides it as `null`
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
    let user = UserDto {
        id: Uuid::nil(),
        email: "maria@example.com".into(),
        birth_year: Some(Exposed(Pii::new(1990))),
    };
    let answer = |class| {
        serde_json::to_value(Redacted::new(&user).visible_to(class).mask(Value::Null)).unwrap()
    };

    assert_eq!(
        answer(DataClass::Pii),
        json!({ "id": Uuid::nil(), "email": "maria@example.com", "birth_year": 1990 })
    );
    assert_eq!(
        answer(DataClass::Public),
        json!({ "id": Uuid::nil(), "email": null, "birth_year": null })
    );
}

#[test]
fn the_openapi_schema_of_a_dto_has_the_classes() {
    // The fields refer to components, and the class is in the component.
    let mut components = Vec::new();
    <UserDto as utoipa::ToSchema>::schemas(&mut components);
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
