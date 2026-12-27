//! Shape and semantic identity of immutable entry policies.
use super::RuleError;
use bss_pricing_sdk::{Digest, terms::UsageRatingPolicyInput};
use bss_products_sdk::{
    derived::{DerivedUsageDeclaration, GranuleFold},
    models::Sku,
};
use std::collections::BTreeMap;

/// Validate shape only. The five rating rules have no free text; the meter is the SKU's.
/// # Errors
/// The rules-only content has no shape refusal. The meter gate is [`validate_meter_policy`].
#[allow(
    clippy::unnecessary_wraps,
    reason = "callers share this Result with the meter gate"
)]
pub fn validate_policy_shape(_policy: &UsageRatingPolicyInput) -> Result<(), RuleError> {
    Ok(())
}

/// The meter a provider is asked for the SKU's `usage_type_ref`.
///
/// A derived id `products.derived/<code>@<n>` is asked at version `<n>`. Any other ref is asked at
/// `v1`: a raw meter is unconfigured before that version is read, and the pricing fixtures declare `v1`.
#[must_use]
pub fn meter_ref(usage_type_ref: &str) -> bss_pricing_sdk::terms::MeterRef {
    let version = bss_products_sdk::derived::MeterId::parse(usage_type_ref)
        .map_or_else(|_| "v1".to_owned(), |id| id.version().to_string());
    bss_pricing_sdk::terms::MeterRef {
        usage_type_id: usage_type_ref.to_owned(),
        version,
    }
}

/// Content identity for the full entry key; absence is reserved for legacy/non-usage entries.
#[must_use]
pub fn entry_policy_key(policy: &UsageRatingPolicyInput) -> Digest {
    bss_pricing_sdk::digest::policy_digest(policy)
}

/// Compare the SKU's meter and unit with the provider's answer and the policy fold.
/// # Errors
/// `METER_POLICY_MISMATCH` means the answer does not certify this SKU's quantities.
pub fn validate_meter_policy(
    policy: &UsageRatingPolicyInput,
    sku_ref: &str,
    sku_unit: &str,
    semantics: &bss_pricing_sdk::meter_semantics::MeterSemantics,
) -> Result<(), RuleError> {
    validate_policy_shape(policy)?;
    let asked = meter_ref(sku_ref);
    if semantics.meter != asked
        || semantics.canonical_unit != sku_unit
        || semantics.fold != policy.fold
        || policy.fold != bss_pricing_sdk::terms::Fold::Sum
        || !semantics.source_integrated
    {
        return Err(RuleError::new("METER_POLICY_MISMATCH"));
    }
    Ok(())
}

/// The fold of an input that usage rating cannot apply yet, by its name, or `None` for a fold it
/// applies (D-574). Written out, so a fold added to Products is a compile error here. When usage
/// rating learns a fold, its arm becomes `None`, and nothing else changes.
const fn unsupported_fold(fold: GranuleFold) -> Option<&'static str> {
    match fold {
        GranuleFold::Sum => None,
        GranuleFold::Peak => Some("peak"),
        GranuleFold::TimeWeighted => Some("time_weighted"),
    }
}

/// The declaration of each derived usage type in question, by the `usage_type_ref` that names it. A
/// raw usage type has none.
pub type Declarations = BTreeMap<String, DerivedUsageDeclaration>;

/// Why usage of `sku` would never be rated: the SKU, its meter and each input that usage rating
/// cannot fold, or `None` when it rates the meter (D-574). One such input is enough.
#[must_use]
pub fn unsupported_folds(sku: &Sku, declarations: &Declarations) -> Option<String> {
    let meter = sku.usage_type_ref.as_deref()?;
    let folds: Vec<String> = declarations
        .get(meter)?
        .inputs
        .iter()
        .filter_map(|i| unsupported_fold(i.granule_fold).map(|f| format!("{} by {f}", i.name)))
        .collect();
    (!folds.is_empty()).then(|| {
        format!(
            "{} - {meter} folds {} (usage rating supports sum only)",
            sku.name,
            folds.join(", ")
        )
    })
}

/// A deploy-3 `quantity_semantics` copy, checked against the SKU and the provider, then dropped.
#[toolkit_macros::domain_model]
pub struct LegacyQuantity<'a> {
    /// Meter id the client sent.
    pub meter_id: &'a str,
    /// Meter version the client sent.
    pub meter_version: &'a str,
    /// Unit the client sent.
    pub unit: &'a str,
    /// Accrual version the client sent.
    pub accrual: &'a str,
    /// Fold the client sent.
    pub fold: bss_pricing_sdk::terms::Fold,
}

/// A deploy-3 `quantity_semantics` object, verified against the SKU and the provider, then dropped.
/// # Errors
/// `METER_POLICY_MISMATCH` when the copy does not equal the SKU and the provider's answer.
pub fn legacy_quantity_matches(
    legacy: &LegacyQuantity<'_>,
    sku_ref: &str,
    sku_unit: &str,
    semantics: &bss_pricing_sdk::meter_semantics::MeterSemantics,
) -> Result<(), RuleError> {
    let asked = meter_ref(sku_ref);
    if legacy.meter_id.trim().is_empty()
        || legacy.meter_version.trim().is_empty()
        || legacy.unit.trim().is_empty()
        || legacy.accrual.trim().is_empty()
        || legacy.meter_id != asked.usage_type_id
        || legacy.meter_version != asked.version
        || legacy.unit != sku_unit
        || legacy.unit != semantics.canonical_unit
        || legacy.fold != semantics.fold
        || legacy.accrual != semantics.accrual_policy_version
    {
        return Err(RuleError::new("METER_POLICY_MISMATCH"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "the assertion is the refusal")]
    use bss_pricing_sdk::terms::*;
    #[test]
    fn rules_only_shape_has_no_meter_text_to_refuse() {
        let policy = UsageRatingPolicyInput {
            rating_window: RatingWindow::CalendarHour {
                timezone: Timezone::Utc,
            },
            aggregation_scope: AggregationScope::SubscriptionLine,
            reset: Reset::RatingWindowStart,
            partial_window: PartialWindow::ActualQuantityFullThresholds,
            fold: Fold::Sum,
        };
        assert!(super::validate_policy_shape(&policy).is_ok());
    }
}
