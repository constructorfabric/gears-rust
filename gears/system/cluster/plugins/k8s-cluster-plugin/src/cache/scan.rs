//! Paginated `scan_prefix` over the cache keyspace (DESIGN.md §6.4).

use k8s_openapi::jiff::Timestamp;
use kube::api::ListParams;

use cluster_sdk::ClusterError;

use super::{CacheRuntime, is_expired};

/// One page size for the paginated scan (§6.4).
pub const LIST_PAGE: u32 = 500;

/// Returns `None` if an expired entry changed before we could fence it. The caller
/// then starts a fresh list instead of mixing keys from different list snapshots.
pub(super) async fn scan_live_prefix(
    runtime: &CacheRuntime,
    selector: &str,
    prefix: &str,
) -> Result<Option<Vec<String>>, ClusterError> {
    let api = runtime.api();
    let mut params = ListParams::default().labels(selector).limit(LIST_PAGE);
    let mut keys = Vec::new();
    let mut lost_race = false;
    loop {
        let list = runtime
            .timed("scan cache", async {
                api.list(&params)
                    .await
                    .map_err(|err| crate::k8s_error::map_kube_error(&err))
            })
            .await?;
        let now = Timestamp::now();
        for entry in &list.items {
            let Some(key) = runtime
                .owned_key(entry)
                .filter(|key| key.starts_with(prefix))
            else {
                continue;
            };
            if entry.metadata.deletion_timestamp.is_some() {
                continue;
            }
            if is_expired(entry.spec.expires_at.as_deref(), now) {
                lost_race |= !runtime.fence_expiry(entry).await?;
            } else {
                keys.push(key);
            }
        }
        let Some(token) = list.metadata.continue_.filter(|token| !token.is_empty()) else {
            return Ok((!lost_race).then_some(keys));
        };
        params = params.continue_token(&token);
    }
}
