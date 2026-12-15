//! `init`'s publication gate: the runtime publishes the gear's declarations
//! before `init`, and `init` refuses to run without the admitted manifest.

use std::sync::Arc;

use bss_ledger_sdk::api::LedgerClientV1;
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::{ClientHub, Gear, GearCtx};
use uuid::Uuid;

use super::BssLedgerGear;

struct Config(serde_json::Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

/// A configured ledger (defaults only) with no admitted manifest is refused
/// before it builds anything: no client is published and no runtime is kept.
#[tokio::test]
async fn init_without_an_admitted_manifest_is_refused() {
    let hub = Arc::new(ClientHub::new());
    let ctx = GearCtx::new(
        BssLedgerGear::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(Config(
            serde_json::json!({ "bss-ledger": { "config": {} } }),
        )),
        Arc::clone(&hub),
        CancellationToken::new(),
    );
    let gear = BssLedgerGear::default();

    let err = gear.init(&ctx).await.unwrap_err();

    let msg = format!("{err:#}");
    assert!(
        msg.contains("GTS declarations must be admitted before init"),
        "{msg}"
    );
    assert!(msg.contains("admitted GTS manifest"), "{msg}");
    assert!(hub.get::<dyn LedgerClientV1>().is_err());
    assert!(gear.runtime.load().is_none());
}
