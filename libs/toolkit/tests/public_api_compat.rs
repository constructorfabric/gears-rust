//! Source compatibility of public types whose shape a downstream crate can depend on: struct
//! literals and patterns name every field, and an enum is matched without a wildcard. A new
//! public field or variant stops this file from compiling, as it would the downstream crate.
#![allow(clippy::unwrap_used)]

use toolkit::gts_publication::DeclarationSource;
use toolkit::registry::RegistryError;

#[test]
fn a_declaration_source_is_built_and_taken_apart_by_its_fields() {
    let source = DeclarationSource {
        origin: "my-sdk".to_owned(),
        declarations: vec![("id".to_owned(), "{}".to_owned())],
    };
    let DeclarationSource {
        origin,
        declarations,
    } = source;
    assert_eq!((origin.as_str(), declarations.len()), ("my-sdk", 1));
}

fn is_build_error(error: &RegistryError) -> bool {
    match error {
        RegistryError::PreInit { .. }
        | RegistryError::Init { .. }
        | RegistryError::PostInit { .. }
        | RegistryError::Publication { .. }
        | RegistryError::GtsOwnership { .. }
        | RegistryError::ApplicationGroupNotStarted { .. }
        | RegistryError::Start { .. }
        | RegistryError::DbMigrate { .. }
        | RegistryError::RestPrepare { .. }
        | RegistryError::RestRegister { .. }
        | RegistryError::RestFinalize { .. }
        | RegistryError::ProxyWiring { .. }
        | RegistryError::RestRequiresHost
        | RegistryError::MultipleRestHosts
        | RegistryError::RestHostNotFoundAfterValidation
        | RegistryError::RestHostMissingFromEntry
        | RegistryError::GrpcRegister { .. }
        | RegistryError::GrpcRequiresHub
        | RegistryError::MultipleGrpcHubs
        | RegistryError::OopSpawn { .. }
        | RegistryError::Cancelled
        | RegistryError::InitTimeout { .. } => false,
        RegistryError::UnknownGear(_)
        | RegistryError::UnknownDependency { .. }
        | RegistryError::SystemDependsOnApplication { .. }
        | RegistryError::CycleDetected { .. }
        | RegistryError::MissingDeps(_)
        | RegistryError::CoreNotFound(_)
        | RegistryError::InvalidRegistryConfiguration { .. } => true,
    }
}

#[test]
fn a_registry_error_is_matched_exhaustively() {
    assert!(is_build_error(
        &RegistryError::InvalidRegistryConfiguration { errors: Vec::new() }
    ));
    assert!(!is_build_error(&RegistryError::Cancelled));
}

#[cfg(feature = "bootstrap")]
mod gear_config {
    use serde_json::json;
    use toolkit::bootstrap::config::{
        AppConfig, GearConfig, build_final_db_for_gear, get_gear_db_config, parse_gear_config,
    };

    #[test]
    fn a_gear_section_is_built_and_taken_apart_by_its_fields() {
        let section = GearConfig {
            database: None,
            config: json!({ "key": 1 }),
            runtime: None,
            metadata: json!(null),
            clients: json!(null),
        };
        let GearConfig {
            database,
            config,
            runtime,
            metadata,
            clients,
        } = section;
        assert!(database.is_none() && runtime.is_none());
        assert!(metadata.is_null() && clients.is_null());
        assert_eq!(config["key"], 1);
    }

    /// The type stays as strict as it was; the host's switch is read beside it.
    #[test]
    fn the_host_switch_is_not_a_field_of_the_typed_section() {
        assert!(serde_json::from_value::<GearConfig>(json!({ "enabled": false })).is_err());

        let home = std::env::temp_dir();
        let parse = |section: serde_json::Value| {
            let mut app = AppConfig::default();
            app.gears.insert("g".to_owned(), section);
            (
                parse_gear_config(&app, "g"),
                get_gear_db_config(&app, "g"),
                build_final_db_for_gear(&app, "g", &home, true),
            )
        };

        let (section, database, dsn) = parse(json!({
            "enabled": false,
            "config": { "enabled": true },
            "database": { "dsn": "sqlite::memory:" },
        }));
        assert_eq!(section.unwrap().config["enabled"], true);
        assert!(database.is_some());
        assert!(dsn.unwrap().is_some());

        let (section, database, dsn) = parse(json!({ "enabled": "no" }));
        assert!(
            format!("{:#}", section.unwrap_err()).contains("gears.g.enabled must be true or false")
        );
        assert!(database.is_none() && dsn.is_err());

        let (section, ..) = parse(json!({ "enabled": false, "enabledd": true }));
        assert!(format!("{:#}", section.unwrap_err()).contains("enabledd"));
    }
}
