use mini_chat_sdk::{
    EstimationBudgets, MiniChatModelPolicyPluginClientV1, MiniChatModelPolicyPluginError,
    ModelCatalogEntry, ModelGeneralConfig, ModelPreference, ModelTier,
    models::{
        ModelApiParams, ModelFeatures, ModelSupportedEndpoints, ModelToolSupport,
        WebSearchContextSize,
    },
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::config::StaticMiniChatPolicyPluginConfig;
use super::service::Service;

fn make_entry(model_id: &str, tier: ModelTier) -> ModelCatalogEntry {
    ModelCatalogEntry {
        id: model_id.to_owned(),
        provider_model_id: format!("{model_id}-v1"),
        display_name: model_id.to_owned(),
        description: String::new(),
        provider_id: "default".to_owned(),
        provider_display_name: "Default".to_owned(),
        icon: String::new(),
        tier,
        enabled: true,
        multimodal_capabilities: vec![],
        context_window: 128_000,
        max_output_tokens: 16_384,
        max_input_tokens: 128_000,
        input_tokens_credit_multiplier_micro: 1_000_000,
        output_tokens_credit_multiplier_micro: 3_000_000,
        multiplier_display: "1x".to_owned(),
        estimation_budgets: EstimationBudgets::default(),
        max_num_results: 5,
        web_search_context_size: WebSearchContextSize::Low,
        max_tool_calls: 2,
        general_config: ModelGeneralConfig {
            config_type: String::new(),
            available_from: OffsetDateTime::UNIX_EPOCH,
            max_file_size_mb: 25,
            api_params: ModelApiParams {
                temperature: Some(0.7),
                top_p: Some(1.0),
                frequency_penalty: Some(0.0),
                presence_penalty: Some(0.0),
                stop: vec![],
                extra_body: None,
                reasoning_effort: None,
            },
            features: ModelFeatures {
                streaming: true,
                structured_output: true,
            },
            tool_support: ModelToolSupport {
                web_search: false,
                file_search: false,
                image_generation: false,
                code_interpreter: false,
                mcp: false,
            },
            supported_endpoints: ModelSupportedEndpoints {
                chat_completions: true,
                responses: false,
                embeddings: false,
                image_generation: false,
                audio_speech_generation: false,
                audio_transcription: false,
                audio_translation: false,
            },
        },
        preference: Some(ModelPreference {
            is_default: false,
            sort_order: 0,
        }),
        system_prompt: String::new(),
        thread_summary_prompt: String::new(),
    }
}

fn test_service() -> Service {
    let cfg = StaticMiniChatPolicyPluginConfig::default();
    Service::new(
        vec![
            make_entry("standard-model", ModelTier::Standard),
            make_entry("premium-model", ModelTier::Premium),
        ],
        cfg.kill_switches,
        cfg.default_standard_limits,
        cfg.default_premium_limits,
    )
}

// ── get_current_policy_version ──

#[tokio::test]
async fn policy_version_echoes_user_id() {
    let svc = test_service();
    let user_id = Uuid::new_v4();
    let info = svc.get_current_policy_version(user_id).await.unwrap();

    assert_eq!(info.user_id, user_id);
    assert_eq!(info.policy_version, 1);
}

#[tokio::test]
async fn policy_version_timestamp_is_recent() {
    let before = OffsetDateTime::now_utc();
    let svc = test_service();
    let info = svc
        .get_current_policy_version(Uuid::new_v4())
        .await
        .unwrap();
    let after = OffsetDateTime::now_utc();

    assert!(info.generated_at >= before);
    assert!(info.generated_at <= after);
}

// ── get_policy_snapshot: version gating ──

#[tokio::test]
async fn snapshot_version_1_returns_catalog() {
    let svc = test_service();
    let user_id = Uuid::new_v4();
    let snap = svc.get_policy_snapshot(user_id, 1).await.unwrap();

    assert_eq!(snap.user_id, user_id);
    assert_eq!(snap.policy_version, 1);
    assert_eq!(snap.model_catalog.len(), 2);
}

#[tokio::test]
async fn snapshot_wrong_version_returns_not_found() {
    let svc = test_service();
    for version in [0, 2, 100, u64::MAX] {
        let result = svc.get_policy_snapshot(Uuid::new_v4(), version).await;
        assert!(
            matches!(result, Err(MiniChatModelPolicyPluginError::NotFound)),
            "version {version} should return NotFound"
        );
    }
}

#[tokio::test]
async fn snapshot_preserves_kill_switch_state() {
    let mut cfg = StaticMiniChatPolicyPluginConfig::default();
    cfg.kill_switches.disable_premium_tier = true;
    cfg.kill_switches.disable_web_search = true;

    let svc = Service::new(
        cfg.model_catalog,
        cfg.kill_switches,
        cfg.default_standard_limits,
        cfg.default_premium_limits,
    );
    let snap = svc.get_policy_snapshot(Uuid::new_v4(), 1).await.unwrap();

    assert!(snap.kill_switches.disable_premium_tier);
    assert!(snap.kill_switches.disable_web_search);
    assert!(!snap.kill_switches.force_standard_tier);
}

#[tokio::test]
async fn snapshot_contains_both_tiers() {
    let svc = test_service();
    let snap = svc.get_policy_snapshot(Uuid::new_v4(), 1).await.unwrap();

    let has_premium = snap
        .model_catalog
        .iter()
        .any(|m| m.tier == ModelTier::Premium);
    let has_standard = snap
        .model_catalog
        .iter()
        .any(|m| m.tier == ModelTier::Standard);

    assert!(has_premium, "catalog must include a premium model");
    assert!(has_standard, "catalog must include a standard model");
}

// ── check_user_license ──

#[tokio::test]
async fn check_user_license_returns_active() {
    let svc = test_service();
    let status = svc.check_user_license(Uuid::new_v4()).await.unwrap();

    assert!(status.active, "static plugin should always return active");
}

// ── get_user_limits: version gating ──

#[tokio::test]
async fn user_limits_version_1_returns_configured_limits() {
    let svc = test_service();
    let user_id = Uuid::new_v4();
    let limits = svc.get_user_limits(user_id, 1).await.unwrap();

    assert_eq!(limits.user_id, user_id);
    assert_eq!(limits.policy_version, 1);
    assert_eq!(limits.standard.limit_daily_credits_micro, 100_000_000);
    assert_eq!(limits.standard.limit_monthly_credits_micro, 1_000_000_000);
    assert_eq!(limits.premium.limit_daily_credits_micro, 50_000_000);
    assert_eq!(limits.premium.limit_monthly_credits_micro, 500_000_000);
}

#[tokio::test]
async fn user_limits_wrong_version_returns_not_found() {
    let svc = test_service();
    for version in [0, 2, 100, u64::MAX] {
        let result = svc.get_user_limits(Uuid::new_v4(), version).await;
        assert!(
            matches!(result, Err(MiniChatModelPolicyPluginError::NotFound)),
            "version {version} should return NotFound"
        );
    }
}

#[tokio::test]
async fn user_limits_reflect_custom_config() {
    let mut cfg = StaticMiniChatPolicyPluginConfig::default();
    cfg.default_standard_limits.limit_daily_credits_micro = 42;
    cfg.default_premium_limits.limit_monthly_credits_micro = 99;

    let svc = Service::new(
        cfg.model_catalog,
        cfg.kill_switches,
        cfg.default_standard_limits,
        cfg.default_premium_limits,
    );
    let limits = svc.get_user_limits(Uuid::new_v4(), 1).await.unwrap();

    assert_eq!(limits.standard.limit_daily_credits_micro, 42);
    assert_eq!(limits.premium.limit_monthly_credits_micro, 99);
}

#[test]
fn config_rejects_zero_credit_multiplier() {
    let mut entry = make_entry("m", ModelTier::Standard);
    let cfg = StaticMiniChatPolicyPluginConfig {
        model_catalog: vec![entry.clone()],
        ..StaticMiniChatPolicyPluginConfig::default()
    };
    cfg.validate().unwrap();

    entry.output_tokens_credit_multiplier_micro = 0;
    let cfg = StaticMiniChatPolicyPluginConfig {
        model_catalog: vec![entry],
        ..StaticMiniChatPolicyPluginConfig::default()
    };
    let err = cfg.validate().unwrap_err();
    assert!(
        err.contains("output_tokens_credit_multiplier_micro"),
        "{err}"
    );
}

fn validate_one(entry: ModelCatalogEntry) -> Result<(), String> {
    StaticMiniChatPolicyPluginConfig {
        model_catalog: vec![entry],
        ..StaticMiniChatPolicyPluginConfig::default()
    }
    .validate()
}

#[test]
fn config_credit_multiplier_bounds() {
    use crate::domain::service::credit_arithmetic::MAX_MULT;
    let base = make_entry("m", ModelTier::Standard);

    let mut entry = base.clone();
    entry.input_tokens_credit_multiplier_micro = MAX_MULT;
    entry.output_tokens_credit_multiplier_micro = MAX_MULT;
    validate_one(entry).unwrap();

    for (input, output) in [(MAX_MULT + 1, 1), (1, MAX_MULT + 1), (0, 1)] {
        let mut entry = base.clone();
        entry.input_tokens_credit_multiplier_micro = input;
        entry.output_tokens_credit_multiplier_micro = output;
        let err = validate_one(entry).unwrap_err();
        let field = if output == 1 {
            "input_tokens_credit_multiplier_micro"
        } else {
            "output_tokens_credit_multiplier_micro"
        };
        assert!(err.contains(field), "{err}");
    }
}

#[test]
fn config_rejects_zero_bytes_per_token() {
    let mut entry = make_entry("m", ModelTier::Standard);
    entry.estimation_budgets.bytes_per_token_conservative = 0;
    let err = validate_one(entry).unwrap_err();
    assert!(
        err.contains("estimation_budgets.bytes_per_token_conservative"),
        "{err}"
    );
}

#[test]
fn config_accepts_partial_kill_switches() {
    let cfg: StaticMiniChatPolicyPluginConfig = serde_json::from_value(serde_json::json!({
        "model_catalog": [],
        "kill_switches": { "disable_images": true }
    }))
    .expect("a partial kill_switches object parses");
    assert!(cfg.kill_switches.disable_images);
    assert!(!cfg.kill_switches.disable_web_search);
    assert!(!cfg.kill_switches.force_standard_tier);
}

#[test]
fn config_rejects_unknown_kill_switch() {
    let err = serde_json::from_value::<StaticMiniChatPolicyPluginConfig>(serde_json::json!({
        "model_catalog": [],
        "kill_switches": { "disable_image": true }
    }))
    .expect_err("a misspelled kill switch is a config error");
    assert!(err.to_string().contains("disable_image"), "{err}");
}

// ── Publication and binding ─────────────────────────────────────────────

mod publication {
    use std::sync::Arc;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use toolkit::client_hub::ClientScope;
    use toolkit::config::ConfigProvider;
    use toolkit::gts::PluginV1;
    use toolkit::gts_publication::GtsPublicationCapability as _;
    use toolkit::{ClientHub, Gear, GearCtx};
    use uuid::Uuid;

    use mini_chat_sdk::{
        MiniChatModelPolicyPluginClientV1, MiniChatModelPolicyPluginSpecV1, ModelTier,
    };

    use super::super::gear::{INSTANCE_SUFFIX, StaticMiniChatModelPolicyPlugin};
    use super::make_entry;

    struct Config(serde_json::Value);

    impl ConfigProvider for Config {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            self.0.get(gear)
        }
    }

    fn config(plugin: &serde_json::Value) -> Config {
        Config(json!({ "static-mini-chat-model-policy-plugin": { "config": plugin } }))
    }

    fn acme() -> Config {
        config(&json!({ "vendor": "acme", "priority": 7, "model_catalog": [] }))
    }

    fn instance() -> (String, serde_json::Value) {
        let (id, document) = PluginV1::<MiniChatModelPolicyPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            "acme",
            7,
        )
        .expect("instance");
        (id.to_string(), document)
    }

    fn ctx(hub: &Arc<ClientHub>, config: Config) -> GearCtx {
        GearCtx::new(
            StaticMiniChatModelPolicyPlugin::MODULE_NAME,
            Uuid::from_u128(1),
            Arc::new(config),
            Arc::clone(hub),
            CancellationToken::new(),
        )
    }

    #[test]
    fn the_manifest_is_the_configured_instance() {
        let manifest = StaticMiniChatModelPolicyPlugin::default()
            .descriptor()
            .build_gts_manifest(&acme())
            .expect("manifest");

        let (id, document) = instance();
        assert_eq!(
            manifest.documents(),
            [(
                types_registry_sdk::GtsId::try_new(&id).expect("id"),
                document
            )]
        );
    }

    #[test]
    fn an_invalid_catalog_publishes_nothing() {
        let mut entry =
            serde_json::to_value(make_entry("gpt-free", ModelTier::Standard)).expect("an entry");
        entry["input_tokens_credit_multiplier_micro"] = json!(0);

        let built = StaticMiniChatModelPolicyPlugin::default()
            .descriptor()
            .build_gts_manifest(&config(
                &json!({ "vendor": "acme", "model_catalog": [entry] }),
            ));

        assert!(
            built.is_err(),
            "a zero multiplier is refused before publication"
        );
    }

    #[tokio::test]
    async fn init_without_an_admitted_manifest_fails_and_leaves_the_gear_uninitialized() {
        let hub = Arc::new(ClientHub::new());
        let plugin = StaticMiniChatModelPolicyPlugin::default();

        assert!(plugin.init(&ctx(&hub, acme())).await.is_err());
        assert!(
            hub.try_get_scoped::<dyn MiniChatModelPolicyPluginClientV1>(&ClientScope::gts_id(
                &instance().0
            ))
            .is_none()
        );

        // A later init with the manifest still succeeds.
        let manifest = plugin
            .descriptor()
            .build_gts_manifest(&acme())
            .expect("manifest");
        plugin
            .init(&ctx(&hub, acme()).with_gts_publication_manifest_for_test(Arc::new(manifest)))
            .await
            .expect("init after a failed one");
        assert!(
            hub.try_get_scoped::<dyn MiniChatModelPolicyPluginClientV1>(&ClientScope::gts_id(
                &instance().0
            ))
            .is_some(),
            "bound without a registry client"
        );
    }

    /// A second `init` is refused before it binds anything: the live client
    /// stays installed.
    #[tokio::test]
    async fn a_second_init_is_refused_and_keeps_the_live_client() {
        let hub = Arc::new(ClientHub::new());
        let plugin = StaticMiniChatModelPolicyPlugin::default();
        let manifest = Arc::new(
            plugin
                .descriptor()
                .build_gts_manifest(&acme())
                .expect("manifest"),
        );
        plugin
            .init(&ctx(&hub, acme()).with_gts_publication_manifest_for_test(Arc::clone(&manifest)))
            .await
            .expect("init");
        let scope = ClientScope::gts_id(&instance().0);
        let live = hub
            .try_get_scoped::<dyn MiniChatModelPolicyPluginClientV1>(&scope)
            .expect("bound");

        assert!(
            plugin
                .init(&ctx(&hub, acme()).with_gts_publication_manifest_for_test(manifest))
                .await
                .is_err()
        );

        let after = hub
            .try_get_scoped::<dyn MiniChatModelPolicyPluginClientV1>(&scope)
            .expect("still bound");
        assert!(
            Arc::ptr_eq(&live, &after),
            "the live client is not replaced"
        );
    }
}
