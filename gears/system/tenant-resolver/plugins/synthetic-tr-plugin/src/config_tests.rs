use serde_json::json;
use uuid::Uuid;

use super::SyntheticTrPluginConfig;

#[test]
fn the_root_must_be_named() {
    let error = serde_json::from_value::<SyntheticTrPluginConfig>(json!({ "tenants": 3 }))
        .expect_err("no root, no tree");
    assert!(error.to_string().contains("root_id"), "{error}");
}

#[test]
fn only_the_root_is_required() {
    let config: SyntheticTrPluginConfig =
        serde_json::from_value(json!({ "root_id": Uuid::from_u128(7) })).expect("valid");
    assert_eq!(config.vendor, "constructorfabric");
    // The last priority: every other plugin of the vendor comes first.
    assert_eq!(config.priority, i16::MAX);
    assert_eq!(config.tenants, 0);
    config.validate().expect("a root alone is a tree");
}

#[test]
fn an_unknown_key_is_refused() {
    let error = serde_json::from_value::<SyntheticTrPluginConfig>(json!({
        "root_id": Uuid::from_u128(7),
        "tenant": 3,
    }))
    .expect_err("a misspelt key must not be ignored");
    assert!(error.to_string().contains("tenant"), "{error}");
}

#[test]
fn the_ids_of_the_children_must_fit() {
    let config: SyntheticTrPluginConfig = serde_json::from_value(json!({
        "root_id": Uuid::from_u128(u128::MAX - 2),
        "tenants": 3,
    }))
    .expect("valid shape");
    let error = config.validate().expect_err("child 3 has no id");
    assert!(error.to_string().contains("no room"), "{error}");

    let config = SyntheticTrPluginConfig {
        tenants: 2,
        ..config
    };
    config.validate().expect("child 2 is the last id");
}

#[test]
fn a_partner_needs_an_id_and_has_only_tenants_of_the_tree() {
    let config: SyntheticTrPluginConfig = serde_json::from_value(json!({
        "root_id": Uuid::from_u128(u128::MAX - 3),
        "tenants": 3,
    }))
    .expect("valid shape");
    config.validate().expect("no partner, and child 3 fits");

    let config = SyntheticTrPluginConfig {
        partner_tenants: 1,
        ..config
    };
    let error = config.validate().expect_err("the partner has no id");
    assert!(error.to_string().contains("no room"), "{error}");

    let config = SyntheticTrPluginConfig {
        root_id: Uuid::from_u128(7),
        partner_tenants: 4,
        ..config
    };
    let error = config.validate().expect_err("the tree has 3 tenants");
    assert!(error.to_string().contains("more than"), "{error}");
}

#[test]
fn the_default_priority_is_the_last_one_and_a_set_priority_is_kept() {
    // The lowest priority number of a vendor wins, the first listed on a
    // tie, and the plugins for production have 100 by default. This one
    // computes tenants nobody listed: with the same default, the order of
    // a list would decide whether it is the one in use.
    let probe = super::SyntheticTrPluginInstanceProbe::default();
    assert_eq!(probe.priority, i16::MAX, "what is published by default");
    assert!(probe.priority > 100);

    // A priority that is set on purpose is kept.
    let chosen: SyntheticTrPluginConfig =
        serde_json::from_value(json!({ "root_id": Uuid::from_u128(7), "priority": 7 }))
            .expect("valid");
    assert_eq!(chosen.priority, 7);
}

#[test]
fn a_plugin_with_the_usual_priority_is_chosen_whatever_the_order_of_the_list() {
    use tenant_resolver_sdk::TenantResolverPluginSpecV1;
    use toolkit::gts::PluginV1;
    use toolkit::plugins::choose_plugin_instance;

    // The selection itself, over what this plugin publishes by default and
    // what a plugin for production publishes by default.
    let probe = super::SyntheticTrPluginInstanceProbe::default();
    let build = |segment: &str, priority: i16| {
        let (id, document) = PluginV1::<TenantResolverPluginSpecV1>::build_registration(
            segment,
            probe.vendor.clone(),
            priority,
        )
        .expect("a registration");
        (id.as_ref().to_owned(), document)
    };
    let synthetic = build(
        "cf.builtin.synthetic_tenant_resolver.plugin.v1",
        probe.priority,
    );
    let usual = build("cf.builtin.static_tenant_resolver.plugin.v1", 100);
    let chosen = |list: [&(String, serde_json::Value); 2]| {
        choose_plugin_instance::<TenantResolverPluginSpecV1>(
            &probe.vendor,
            list.into_iter()
                .map(|(id, document)| (id.as_str(), document)),
        )
        .expect("one is chosen")
    };
    assert_eq!(chosen([&synthetic, &usual]), usual.0);
    assert_eq!(chosen([&usual, &synthetic]), usual.0);

    // The one limit: a plugin that is set to the last priority too. The
    // first listed wins that tie, and it may be this plugin.
    let last = build("cf.builtin.static_tenant_resolver.plugin.v1", i16::MAX);
    assert_eq!(chosen([&synthetic, &last]), synthetic.0);
    assert_eq!(chosen([&last, &synthetic]), last.0);
}
