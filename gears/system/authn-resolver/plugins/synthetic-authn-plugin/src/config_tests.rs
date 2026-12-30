use serde_json::json;

use super::SyntheticAuthNPluginConfig;

fn config(prefix: &str) -> SyntheticAuthNPluginConfig {
    serde_json::from_value(json!({ "token_prefix": prefix })).expect("valid shape")
}

#[test]
fn the_prefix_must_be_named() {
    let error = serde_json::from_value::<SyntheticAuthNPluginConfig>(json!({}))
        .expect_err("no prefix, no tokens");
    assert!(error.to_string().contains("token_prefix"), "{error}");
}

#[test]
fn only_the_prefix_is_required() {
    let config = config("perf-1_a");
    assert_eq!(config.vendor, "constructorfabric");
    // The last priority: every other plugin of the vendor comes first.
    assert_eq!(config.priority, i16::MAX);
    assert_eq!(config.token_scopes, ["*"]);
    assert_eq!(config.subject_type, None);
    config.validate().expect("a word");
}

#[test]
fn the_prefix_must_be_a_word() {
    for bad in ["", "a.b", "a b", "\u{e9}"] {
        config(bad)
            .validate()
            .expect_err("not a word, so tokens could not be read");
    }
}

#[test]
fn an_unknown_key_is_refused() {
    serde_json::from_value::<SyntheticAuthNPluginConfig>(json!({
        "token_prefix": "perf",
        "tokens": [],
    }))
    .expect_err("this plugin has no list of tokens");
}

#[test]
fn the_default_priority_is_the_last_one_and_a_set_priority_is_kept() {
    // The lowest priority number of a vendor wins, the first listed on a
    // tie, and the plugins for production have 100 by default. This one
    // takes a token anyone can write: with the same default, the order of
    // a list would decide whether it is the one in use.
    let probe = super::SyntheticAuthNPluginInstanceProbe::default();
    assert_eq!(probe.priority, i16::MAX, "what is published by default");
    assert_eq!(config("perf").priority, probe.priority);
    assert!(probe.priority > 100);

    // A priority that is set on purpose is kept.
    let chosen: SyntheticAuthNPluginConfig =
        serde_json::from_value(json!({ "token_prefix": "perf", "priority": 7 })).expect("valid");
    assert_eq!(chosen.priority, 7);
}

#[test]
fn a_plugin_with_the_usual_priority_is_chosen_whatever_the_order_of_the_list() {
    use authn_resolver_sdk::AuthNResolverPluginSpecV1;
    use toolkit::gts::PluginV1;
    use toolkit::plugins::choose_plugin_instance;

    // The selection itself, over what this plugin publishes by default and
    // what a plugin for production publishes by default.
    let probe = super::SyntheticAuthNPluginInstanceProbe::default();
    let build = |segment: &str, priority: i16| {
        let (id, document) = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
            segment,
            probe.vendor.clone(),
            priority,
        )
        .expect("a registration");
        (id.as_ref().to_owned(), document)
    };
    let synthetic = build(
        "cf.builtin.synthetic_authn_resolver.plugin.v1",
        probe.priority,
    );
    let usual = build("cf.builtin.static_authn_resolver.plugin.v1", 100);
    let chosen = |list: [&(String, serde_json::Value); 2]| {
        choose_plugin_instance::<AuthNResolverPluginSpecV1>(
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
    let last = build("cf.builtin.static_authn_resolver.plugin.v1", i16::MAX);
    assert_eq!(chosen([&synthetic, &last]), synthetic.0);
    assert_eq!(chosen([&last, &synthetic]), last.0);
}
