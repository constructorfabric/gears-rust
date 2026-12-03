use toolkit::config::ConfigError;

use super::{config_gate, plugin_instance};
use crate::RateProviderSourcePluginSpecV1;

#[derive(Debug, Default, PartialEq)]
struct Cfg(u8);

#[test]
fn an_absent_gear_is_inert() {
    let gate = config_gate::<Cfg>(
        "g",
        Err(ConfigError::GearNotFound {
            gear: "g".to_owned(),
        }),
    )
    .unwrap();
    assert_eq!(gate, None);
}

#[test]
fn a_gear_without_a_config_section_uses_the_defaults() {
    let gate = config_gate::<Cfg>(
        "g",
        Err(ConfigError::MissingConfigSection {
            gear: "g".to_owned(),
        }),
    )
    .unwrap();
    assert_eq!(gate, Some(Cfg::default()));
}

#[test]
fn a_loaded_config_is_used() {
    assert_eq!(config_gate("g", Ok(Cfg(7))).unwrap(), Some(Cfg(7)));
}

#[test]
fn a_config_that_does_not_load_aborts_naming_the_gear() {
    let err = config_gate::<Cfg>(
        "my-gear",
        Err(ConfigError::InvalidGearStructure {
            gear: "my-gear".to_owned(),
        }),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("my-gear: invalid config"),
        "{err:#}"
    );
}

#[test]
fn the_instance_names_its_spec_vendor_and_priority() {
    let (id, document) = plugin_instance::<RateProviderSourcePluginSpecV1>(
        "cf.bss.rate_provider_ecb.plugin.v1",
        "cf.bss",
        100,
    )
    .unwrap();
    assert_eq!(
        id.id(),
        "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_ecb.plugin.v1"
    );
    assert_eq!(document["id"], id.id());
    assert_eq!(document["vendor"], "cf.bss");
    assert_eq!(document["priority"], 100);
}

#[test]
fn a_malformed_segment_is_refused() {
    plugin_instance::<RateProviderSourcePluginSpecV1>("not.a.segment", "cf.bss", 1).unwrap_err();
}
