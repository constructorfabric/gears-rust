//! Module-contributed declarations: the reconciler behind the SDK's
//! `SettingsContributionClient`.
//!
//! Gears register their declarations from their own init on every boot, so the
//! reconcile is idempotent and never fails a whole set for one bad item: each
//! declaration is reconciled on its own, and a refused one is reported per key.

pub mod published;
pub mod service;

use async_trait::async_trait;
use settings_service_sdk::SettingKey;

use crate::domain::error::DomainError;

pub use published::{PublishedSetting, PublishedSettings};
pub use service::{ContributionService, ItemError, Outcome};

/// Stable reasons a contributed declaration is refused with.
///
/// Callers match on these, never on the message.
pub mod reason {
    /// The key's derived half carries no category segment or is malformed.
    pub const KEY_NOT_NAMESPACED: &str = "key_not_namespaced";
    /// The named value type is not registered.
    pub const VALUE_TYPE_UNKNOWN: &str = "value_type_unknown";
    /// The named type is not a value type: one of this gear's own types
    /// outside the catalogue, or an abstract type.
    pub const NOT_A_VALUE_TYPE: &str = "not_a_value_type";
    /// The named type is registered, but its schema does not build into a
    /// validator, so no value of it could be checked.
    pub const VALUE_TYPE_UNSUPPORTED: &str = "value_type_unsupported";
    /// The Schema Default fails its value type.
    pub const DEFAULT_INVALID: &str = "default_invalid";
    /// A supplied `display_name` is empty after trimming, over 256 characters,
    /// or contains a control character.
    pub const DISPLAY_NAME_INVALID: &str = "display_name_invalid";
    /// A supplied `description` is over 4096 characters.
    pub const DESCRIPTION_TOO_LONG: &str = "description_too_long";
    /// A secret-trait type was given a non-empty default.
    pub const SECRET_DEFAULT_NOT_EMPTY: &str = "secret_default_not_empty";
    /// The caller's classification contradicts the value type's trait.
    pub const CLASSIFICATION_CONFLICT: &str = "classification_conflict";
    /// `anonymous_exposable` was asked for on a `secret` or `pii` setting.
    pub const EXPOSABLE_NOT_SENSITIVE: &str = "exposable_not_sensitive";
    /// The value type changed at the same major.
    pub const VALUE_TYPE_CHANGED: &str = "value_type_changed";
    /// The Schema Default or the scope class changed at the same major.
    pub const BEHAVIOR_AFFECTING_CHANGE: &str = "behavior_affecting_change";
    /// A lower major than the active one was registered.
    pub const MAJOR_REGRESSION: &str = "major_regression";
    /// A higher major arrived; the upgrade migration is not built yet.
    pub const UPGRADE_UNSUPPORTED: &str = "upgrade_unsupported";
    /// The key belongs to another module.
    pub const NOT_OWNER: &str = "not_owner";
    /// No declaration exists at the key.
    pub const NOT_FOUND: &str = "not_found";
    /// The key names a setting declared by its own published type; such a
    /// setting is declared by publishing the type, never by a call.
    pub const DECLARED_BY_TYPE: &str = "declared_by_type";
    /// A published setting type constrains a field of the record other than
    /// its value.
    pub const RECORD_FIELD_CONSTRAINED: &str = "record_field_constrained";
    /// A published setting type carries a trait this service cannot take.
    pub const TRAITS_INVALID: &str = "traits_invalid";
}

/// Registers a setting's own type in the types registry before its row exists.
///
/// A port because the composition of the derived schema and the call to the
/// registry are infrastructure; the domain states only that the type is
/// registered first and that registration is idempotent.
#[async_trait]
pub trait SettingTypeRegistrar: Send + Sync {
    /// Register the type identified by `key`, derived from the abstract
    /// `setting_type` base and narrowed to `value_type_id`.
    ///
    /// # Errors
    /// [`DomainError::Unavailable`] when the registry cannot be reached or the
    /// base is absent; [`DomainError::Internal`] on any other refusal. An
    /// already-registered type is success when it narrows its payload to the
    /// same `value_type_id`, and [`DomainError::Conflict`] when it names
    /// another: the registered identity and the value shape must not drift.
    async fn register_setting_type(
        &self,
        key: &SettingKey,
        value_type_id: &str,
    ) -> Result<(), DomainError>;
}
