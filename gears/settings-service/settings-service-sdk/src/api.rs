//! The client traits consuming gears bind through `ClientHub`.
//!
//! # Error contract
//!
//! Every fallible method returns [`CanonicalError`], the platform-wide error
//! type — never a settings-specific one. That keeps the boundary uniform across
//! every gear SDK and means a new failure mode here is not a breaking change
//! for consumers.
//!
//! For flat typed dispatch see [`crate::SettingsError`], an opt-in projection
//! that lives beside these traits rather than inside them.
//!
//! # There is no `watch`
//!
//! Change notification is not a reader-trait method. A consumer that must
//! actively re-apply a setting -- a connection pool, a listening socket --
//! subscribes through [`crate::activation`]: `subscribe(keys, handler)` plus
//! `report_outcome(...)`, specified by DESIGN-activation §4.5 *In-Process SDK —
//! Consumer Activation*. An earlier draft listed a `watch` change stream on this
//! trait; it named the same capability twice, and its shape could not carry the
//! per-setting acknowledgement the activation contract requires.

use async_trait::async_trait;
use secrecy::SecretString;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use crate::SettingKey;
use crate::models::{EffectiveValueResponse, GetEffectiveRequest};

/// The most settings one bulk read resolves. An explicit key list longer than
/// this, or a category that expands past it, is answered with a per-key
/// `bulk_too_large` error rather than a partial set — the same bound the batch
/// set carries.
pub const BULK_LIMIT: usize = 500;

/// What a bulk read asks for.
///
/// Both forms share one ancestry walk per scope; they differ only in how the
/// caller names the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkSelector {
    /// An explicit set of keys.
    Keys(Vec<SettingKey>),
    /// Every setting in a category.
    ///
    /// The caller does not know the resulting key set in advance, which is why
    /// [`BulkOutcome`] carries the key rather than relying on position.
    Category(String),
}

/// One setting's outcome within a bulk read.
///
/// The key is carried explicitly on **both** the success and the failure side.
/// Positional correspondence to the request would not work: a
/// [`BulkSelector::Category`] read has no caller-supplied key list to align
/// against, and while a success could be self-identified from
/// `EffectiveValueResponse.key`, a `CanonicalError` carries no key at all. An
/// unattributable failure is not actionable — a consumer that cannot tell
/// *which* of twenty settings failed can only give up on all of them.
#[derive(Debug)]
pub struct BulkOutcome {
    /// The setting this outcome is for.
    pub key: SettingKey,
    /// Its independently resolved result.
    pub result: Result<EffectiveValueResponse, CanonicalError>,
}

/// The platform's in-process hot read path for effective setting values.
///
/// `ClientHub` binds this to the in-process implementation when the gear is
/// co-located, or to the same trait over REST when it runs out of process; a
/// consumer's code does not change between the two.
#[async_trait]
pub trait SettingsReaderClient: Send + Sync {
    /// Resolve one setting's effective value for a scope.
    ///
    /// A successful read always carries a value: every declaration has a Schema
    /// Default, so resolution terminates in one. On failure the service does
    /// **not** substitute that default — it lives in the same database and is
    /// equally unreachable — so the caller receives a distinguishable error and
    /// owns its own degradation posture.
    ///
    /// See [`crate::SettingsError`] for typed dispatch over the failure cases.
    async fn get_effective(
        &self,
        ctx: &SecurityContext,
        req: GetEffectiveRequest,
    ) -> Result<EffectiveValueResponse, CanonicalError>;

    /// Resolve several settings for one scope, sharing a single ancestry walk.
    ///
    /// Each outcome is independently `Ok` or `Err`: one failing key never fails
    /// the others, because a consumer reading twenty settings at boot should not
    /// lose nineteen of them to one retired key.
    ///
    /// Every outcome names its own key — see [`BulkOutcome`] for why that is
    /// carried explicitly rather than left to positional correspondence.
    ///
    /// Two levels of failure, kept apart. The outer `Err` is the request's:
    /// no key could be attempted, so none is answered — a key list or a
    /// category past [`BULK_LIMIT`] settings (`bulk_too_large`, never a
    /// partial set), a scope that is not a path, a category that cannot be
    /// enumerated (not a category id, a stored key that does not parse), or
    /// the store unreachable. An inner `Err` is one key's own. A category that
    /// exists and files nothing is `Ok` with an empty batch, so a failure is
    /// never mistaken for a category that configures nothing.
    ///
    /// # Errors
    /// The request-level failures above, as a [`CanonicalError`].
    ///
    /// See [`crate::SettingsError`] for typed dispatch over the failure cases.
    async fn get_effective_bulk(
        &self,
        ctx: &SecurityContext,
        selector: BulkSelector,
        scope: String,
    ) -> Result<Vec<BulkOutcome>, CanonicalError>;

    /// Resolve a secret-backed setting to plaintext.
    ///
    /// The only plaintext path, and machine-only: the caller is authorized
    /// against this specific setting and the resolution is audited. A setting
    /// with no credential configured anywhere fails rather than returning the
    /// declaration's non-secret placeholder.
    ///
    /// That failure is [`crate::SettingsError::SecretNotConfigured`], and it is
    /// deliberately not [`crate::SettingsError::NotFound`]: the declaration
    /// resolved, only the credential is absent. Conflating the two is what lets
    /// a consumer hand a placeholder to a backend believing it is a credential.
    ///
    /// The plaintext comes wrapped. A [`SecretString`] prints `[REDACTED]` in
    /// `Debug`, zeroes its bytes when dropped, and yields them only through an
    /// explicit `expose_secret()` — so a consumer's log line, error context or
    /// panic message cannot carry a credential by accident, and every place
    /// that reads it is visible. The Credential Store hands the bytes to this
    /// service in the same kind of wrapper; nothing along the way unwraps them.
    async fn resolve_secret(
        &self,
        ctx: &SecurityContext,
        handle: crate::SecretHandle,
    ) -> Result<SecretString, CanonicalError>;
}

/// Registration surface for gears that contribute their own declarations.
#[async_trait]
pub trait SettingsContributionClient: Send + Sync {
    /// Register or reconcile this module's declarations at install or upgrade.
    async fn register_declarations(
        &self,
        ctx: &SecurityContext,
        owner_module: String,
        declarations: Vec<crate::models::ContributedDeclaration>,
    ) -> Result<crate::models::ReconcileResult, CanonicalError>;

    /// Declare this module's settings by their own types.
    ///
    /// Each element of `types` is the JSON Schema document of one setting
    /// type, derived from [`crate::gts::SETTING_TYPE_BASE_V2`] and named by
    /// its `$id`. The declaration is read off the document — the key from
    /// `$id`, the value's shape from `value`, the Schema Default from the
    /// defaults of the fields of `value`, the label and the description from
    /// `title` and `description`, the rest from `x-gts-traits` — and
    /// reconciled as [`Self::register_declarations`] reconciles a spelled-out
    /// one.
    ///
    /// This call is the one place the module states the type. The service
    /// registers the document in the types registry itself, for whoever
    /// reads types, so the module lists no setting type in its own GTS
    /// manifest. The registry's copy is not read back: what the module hands
    /// in here is what it declares. A document the registry does not admit —
    /// a change it does not take as a revision of the type it holds — makes
    /// no declaration, and a document whose declaration the service refuses
    /// is not registered.
    ///
    /// Called from the module's own init at every start, like
    /// [`Self::register_declarations`]: the service checks the values of
    /// such a setting against the type handed in to the running process,
    /// once the declaration made from it stands. A refused document is not
    /// that type: the values go on being checked against the type the
    /// process held before it, or are refused when it held none.
    /// Nothing is queued: when the call returns, every setting it did not
    /// refuse is declared, and the module reads it through
    /// [`SettingsReaderClient`] at once, in the same init.
    /// Where a call carries several majors of one setting, the highest is
    /// the declaration and the others only say what the values of their own
    /// major are checked against. The highest is chosen once: when it is
    /// refused, a lower one is not declared in its place. A document that
    /// refers to another of the call stands only while that one does, and
    /// is refused with it.
    ///
    /// A document that makes no declaration is reported in
    /// [`crate::models::ReconcileResult::errors`] and costs no other document
    /// its declaration. An error is named by the document's `$id` as the
    /// module wrote it, or by its position in `types` (`#0`) when it states
    /// none. A setting declared
    /// this way is retired with [`Self::retire_declarations`]; leaving its
    /// type out of a later call retires nothing.
    ///
    /// # Errors
    /// The service could not carry the call out — the database failed, say.
    /// Nothing is then known of the documents that were not yet reconciled.
    async fn register_settings(
        &self,
        ctx: &SecurityContext,
        owner_module: String,
        types: Vec<serde_json::Value>,
    ) -> Result<crate::models::ReconcileResult, CanonicalError>;

    /// Retire declarations this module previously registered.
    async fn retire_declarations(
        &self,
        ctx: &SecurityContext,
        owner_module: String,
        keys: Vec<SettingKey>,
    ) -> Result<crate::models::ReconcileResult, CanonicalError>;
}

#[cfg(test)]
#[path = "api_tests.rs"]
mod api_tests;
