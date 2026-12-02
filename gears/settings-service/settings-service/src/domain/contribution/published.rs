//! Settings declared by their own published types.
//!
//! A gear that owns a setting publishes one GTS type for it, derived from
//! [`SETTING_TYPE_BASE_V2`], with its manifest. Nothing calls this gear: the
//! declaration is read off the type the registry admitted, and reconciled as a
//! contributed one. The type is the single statement of the setting — its
//! shape, its Schema Default, its label and its traits — so the gear has no
//! second description of it to keep in step.
//!
//! [`SETTING_TYPE_BASE_V2`]: settings_service_sdk::gts::SETTING_TYPE_BASE_V2

use async_trait::async_trait;
use serde_json::Value;
use settings_service_sdk::SettingKey;
use settings_service_sdk::models::{
    ContributedClassification, ContributedDeclaration, ScopeClass, SettingMode,
};
use toolkit_macros::domain_model;

use super::reason;
use crate::domain::error::DomainError;

/// One type the registry holds under the published-setting base.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct PublishedSetting {
    /// The type's GTS id, as the registry spells it.
    pub type_id: String,
    /// Whether the type is live. A deleted type stays listed as a tombstone,
    /// and its setting is retired.
    pub active: bool,
    /// The document its gear authored.
    pub content: Value,
    /// Its traits merged with the base's defaults, as the registry checked
    /// them at admission.
    pub effective_traits: Value,
}

/// The registry's list of the types published under the setting base.
#[async_trait]
pub trait PublishedSettings: Send + Sync {
    /// Every type under the published-setting base, live or deleted.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry cannot be reached.
    async fn list(&self) -> Result<Vec<PublishedSetting>, DomainError>;
}

/// Why a published type does not make a declaration: a stable reason from
/// [`reason`] and the detail.
pub type Refusal = (&'static str, String);

/// The module a type-declared setting is filed under: the vendor and the
/// package of its key, `cf.bss` for `…~cf.bss.pricing.default_timing.v1~`.
///
/// Read off the key because the registry does not say which gear published a
/// type. Two gears that share a vendor and a package share the name, and with
/// it the right to change each other's settings; the registry's own
/// publication rules are what keeps one gear off another's types.
#[must_use]
pub fn owner_of(key: &SettingKey) -> String {
    let mut tokens = key.derived_half().split('.');
    match (tokens.next(), tokens.next()) {
        (Some(vendor), Some(package)) => format!("{vendor}.{package}"),
        // A parsed key has four name tokens; this arm is the key itself.
        _ => key.derived_half().to_owned(),
    }
}

fn text(traits: &Value, name: &str) -> Result<Option<String>, Refusal> {
    match traits.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err((
            reason::TRAITS_INVALID,
            format!("trait `{name}` must be a string"),
        )),
    }
}

fn flag(traits: &Value, name: &str) -> Result<Option<bool>, Refusal> {
    match traits.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err((
            reason::TRAITS_INVALID,
            format!("trait `{name}` must be a boolean"),
        )),
    }
}

fn unknown(name: &str, found: &str, known: &str) -> Refusal {
    (
        reason::TRAITS_INVALID,
        format!("trait `{name}` is `{found}`; it is one of {known}"),
    )
}

/// The declaration a published type states.
///
/// The key is the type's id; the value type is the key itself, because the
/// value's shape is the type's own `payload`; the Schema Default is that
/// property's `default`; the label and the description are `title` and
/// `description`; the rest is read from the traits. The registry has checked
/// the traits against the base's vocabulary, so a refusal on them here means
/// the base and this reader have drifted apart.
///
/// # Errors
/// A [`Refusal`]: no Schema Default, or a trait this reader cannot take.
pub fn declaration_of(
    key: SettingKey,
    published: &PublishedSetting,
) -> Result<ContributedDeclaration, Refusal> {
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-2
    let Some(default_value) = published
        .content
        .pointer("/properties/payload/default")
        .cloned()
    else {
        return Err((
            reason::DEFAULT_MISSING,
            format!(
                "`{key}` states no Schema Default: its type carries no `default` on \
                 `properties.payload`"
            ),
        ));
    };
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-2
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-3
    let traits = &published.effective_traits;
    let scope_class = match text(traits, "scope_class")?.as_deref() {
        Some("global") => ScopeClass::Global,
        Some("cascading") => ScopeClass::Cascading,
        Some("local") => ScopeClass::Local,
        Some(other) => {
            return Err(unknown(
                "scope_class",
                other,
                "`global`, `cascading`, `local`",
            ));
        }
        None => {
            return Err((
                reason::TRAITS_INVALID,
                format!("`{key}` states no `scope_class` trait"),
            ));
        }
    };
    let mode = match text(traits, "mode")?.as_deref() {
        None => None,
        Some("standard") => Some(SettingMode::Standard),
        Some("advanced") => Some(SettingMode::Advanced),
        Some(other) => return Err(unknown("mode", other, "`standard`, `advanced`")),
    };
    let data_classification = match text(traits, "data_classification")?.as_deref() {
        None => None,
        Some("public") => Some(ContributedClassification::Public),
        Some("pii") => Some(ContributedClassification::Pii),
        Some(other) => return Err(unknown("data_classification", other, "`public`, `pii`")),
    };
    let domain_affinity = text(traits, "domain_affinity")?;
    let licence_feature = text(traits, "licence_feature")?;
    let requires_step_up = flag(traits, "requires_step_up")?;
    let anonymous_exposable = flag(traits, "anonymous_exposable")?;
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-3
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-4
    let label = |name: &str| {
        published
            .content
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let display_name = label("title");
    let description = label("description");
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-4
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-1
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-5
    Ok(ContributedDeclaration {
        value_type_id: key.to_string(),
        key,
        default_value,
        scope_class,
        mode,
        description,
        display_name,
        domain_affinity,
        licence_feature,
        data_classification,
        requires_step_up,
        anonymous_exposable,
    })
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-5
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-published-type:p1:inst-mc-pubtype-1
}

#[cfg(test)]
#[path = "published_tests.rs"]
mod published_tests;
