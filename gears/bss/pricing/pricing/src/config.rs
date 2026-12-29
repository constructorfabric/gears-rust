//! Default-tolerant deployment configuration and versioned seller hold policy.
use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};

/// Retired deployment keys remain accepted; commercial policy is validated at startup.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct BssPricingConfig {
    /// Resource limits shared by assessment and admission.
    pub commercial_reads: CommercialReads,
    /// Versioned duration observed when issuing an acceptance.
    pub seller_hold_policy: SellerHoldPolicy,
    /// Posting scales, by code, of the currency codes this deployment prices in that have no ISO
    /// 4217 minor-unit scale (`iso_scale` gives none), such as `XTS` or a code ISO does not list.
    /// Empty by default: an ISO 4217 code with a scale takes it from the shared table and is never
    /// listed here. A code listed here must also be provisioned in the ledger with the same scale.
    pub currency_scales: BTreeMap<String, u8>,
}

/// A deployment's seller policy; changing it never rewrites issued receipts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SellerHoldPolicy {
    /// Positive immutable policy version named by new-sale requests.
    pub version: NonZeroU64,
    /// Positive duration from the server-issued acceptance instant.
    pub duration_seconds: NonZeroU32,
}
impl Default for SellerHoldPolicy {
    fn default() -> Self {
        Self {
            version: NonZeroU64::MIN,
            duration_seconds: DAY,
        }
    }
}
const DAY: NonZeroU32 = match NonZeroU32::new(86_400) {
    Some(value) => value,
    None => unreachable!(),
};

/// Deployment limits for the commercial read path (D-568).
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommercialReads {
    /// Cumulative wall time spent waiting on Products during one assessment.
    pub products_timeout_ms: NonZeroU32,
    /// Keep this at or below the configured resolver `batch.max_items`.
    pub pdp_batch_size: std::num::NonZeroUsize,
}

impl Default for CommercialReads {
    fn default() -> Self {
        Self {
            products_timeout_ms: NonZeroU32::new(250).unwrap_or(NonZeroU32::MIN),
            pdp_batch_size: std::num::NonZeroUsize::new(100).unwrap_or(std::num::NonZeroUsize::MIN),
        }
    }
}
