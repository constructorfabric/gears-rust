//! The reconcile itself, one declaration at a time.

use std::collections::HashMap;
use std::sync::Arc;
use toolkit_macros::domain_model;

use secrecy::ExposeSecret as _;
use serde_json::Value;
use settings_service_sdk::SettingKey;
use settings_service_sdk::models::{
    ContributedClassification, ContributedDeclaration, ScopeClass, SettingMode,
};
use toolkit_db::secure::DBRunner;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{SettingTypeRegistrar, reason};
use crate::audit::{ActorTenant, AuditOperation, AuditRecord, AuditSink, AuditValue};
use crate::domain::category::{CategoryDraft, CategoryKey, CategoryRepository};
use crate::domain::declaration::admin::{
    check_description, is_empty_placeholder, normalise_display_name,
};
use crate::domain::declaration::{
    Declaration, DeclarationDraft, DeclarationMetadata, DeclarationRepository, DeclarationStatus,
};
use crate::domain::error::DomainError;
use crate::domain::ports::{NoSecretManager, SecretManager};
use crate::domain::validation::{TypeValidator, ValueTypeRefusal};
use crate::domain::value::{ValueDraft, ValueRepository};

/// What one declaration's reconcile did.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A higher major inserted, the predecessor's values carried across and
    /// the predecessor retired. Carries the retired key, which the caller
    /// evicts alongside the successor's.
    Upgraded {
        /// The predecessor's key, now retired.
        retired: String,
    },
    /// Inserted as new.
    Registered,
    /// Metadata updated in place.
    Updated,
    /// Already as contributed; nothing written.
    Unchanged,
    /// Revived from retired.
    Reactivated,
}

/// Why one item did not reconcile.
#[domain_model]
#[derive(Debug)]
pub enum ItemError {
    /// The declaration was refused; the rest of the set is unaffected.
    Refused {
        /// A stable reason from [`reason`].
        code: &'static str,
        /// Human-readable detail.
        message: String,
    },
    /// Infrastructure failed; the transaction rolls back.
    Failed(DomainError),
}

impl From<DomainError> for ItemError {
    fn from(err: DomainError) -> Self {
        Self::Failed(err)
    }
}

fn refused(code: &'static str, message: impl Into<String>) -> ItemError {
    ItemError::Refused {
        code,
        message: message.into(),
    }
}

/// The refusal of an item whose value type is not one, under the reason the
/// reconcile report names it by.
fn value_type_refused(refusal: ValueTypeRefusal) -> ItemError {
    match refusal {
        ValueTypeRefusal::NotAValueType(message) => refused(reason::NOT_A_VALUE_TYPE, message),
        ValueTypeRefusal::Unknown(message) => refused(reason::VALUE_TYPE_UNKNOWN, message),
        ValueTypeRefusal::Unsupported(message) => refused(reason::VALUE_TYPE_UNSUPPORTED, message),
    }
}

/// The reconciler.
#[domain_model]
pub struct ContributionService<D, Cat, V, S> {
    declarations: D,
    categories: Cat,
    values: V,
    validator: Arc<dyn TypeValidator>,
    registrar: Arc<dyn SettingTypeRegistrar>,
    secrets: Arc<dyn SecretManager>,
    sink: S,
}

/// Why a credential carried to a new major is held for review. Neither names
/// anything of the credential: what refused it is not said, a violation's
/// text being free to quote the value it refuses.
const CREDENTIAL_DOES_NOT_FIT: &str =
    "the stored credential does not fit the type of this major; set it again";
const CREDENTIAL_NOT_READ: &str = "the stored credential could not be read to be checked against the type of this major; \
     set it again";

/// What the credentials an upgrade would carry came to when each was checked
/// against the successor's type, read before the upgrade's transaction.
///
/// The Credential Store is not asked from inside a transaction. A store that
/// runs in this process opens a connection of its own to answer, and the
/// database layer refuses a connection to a task that holds a transaction, so
/// a read made there fails however healthy the store is. The credentials are
/// therefore read first, and the upgrade takes each verdict by the row and the
/// reference it was read under. A row it finds no verdict for was written
/// after the read, and the upgrade does not carry what nobody checked.
#[domain_model]
#[derive(Debug, Clone, Default)]
pub struct CredentialChecks {
    /// Why a credential is held for review, or `None` when it fits, by the
    /// value row and the reference the row held when it was read.
    verdicts: HashMap<(Uuid, String), Option<String>>,
}

/// How a declaration reached the reconcile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Spelled out by the caller: the value type is a separate type the
    /// caller names, and the setting's own type is composed and registered
    /// here.
    Call,
    /// Read off the setting's own type, which its gear handed in: it is
    /// its own value type.
    PublishedType,
}

/// What the key admitted: the parts of the contributed key the reconcile
/// matches and files by.
struct Admitted<'k> {
    category_slug: &'k str,
    leaf: &'k str,
    major: u32,
}

/// What the reconcile derived from a contributed declaration and its type.
// The flags mirror the declaration's own: each is a separate fact an
// administrator reads back, and a state enum would only re-encode them.
#[allow(clippy::struct_excessive_bools)]
struct Derived {
    has_secret_trait: bool,
    data_classification: &'static str,
    mode: &'static str,
    requires_step_up: bool,
    anonymous_exposable: bool,
}

impl Derived {
    fn metadata(&self, contributed: &ContributedDeclaration) -> DeclarationMetadata {
        DeclarationMetadata {
            mode: self.mode.to_owned(),
            display_name: trimmed_display_name(contributed),
            description: contributed.description.clone(),
            domain_affinity: contributed.domain_affinity.clone(),
            licence_feature: contributed.licence_feature.clone(),
            data_classification: self.data_classification.to_owned(),
            requires_step_up: self.requires_step_up,
            anonymous_exposable: self.anonymous_exposable,
        }
    }
}

/// The contributed display name as it is stored: trimmed. Already refused when
/// empty, over-long or carrying a control character by [`check_display_name`],
/// which runs first.
fn trimmed_display_name(contributed: &ContributedDeclaration) -> Option<String> {
    contributed
        .display_name
        .as_deref()
        .map(|raw| raw.trim().to_owned())
}

/// Refuse a supplied display name that is empty, over-long or carries a
/// control character after trimming, with the field named so the module sees
/// which item and why; the other items of the batch continue.
fn check_display_name(contributed: &ContributedDeclaration) -> Result<(), ItemError> {
    match contributed
        .display_name
        .as_deref()
        .map(normalise_display_name)
    {
        None | Some(Ok(_)) => Ok(()),
        Some(Err(DomainError::Validation { message, .. })) => {
            Err(refused(reason::DISPLAY_NAME_INVALID, message))
        }
        // Whatever else the normalisation may one day refuse, it refuses the
        // supplied value: the item is turned away, never failed as a batch and
        // never let through.
        Some(Err(other)) => Err(refused(reason::DISPLAY_NAME_INVALID, other.wire_message())),
    }
}

/// Refuse a supplied description longer than a declaration's description may
/// be, as the administrator's create and update refuse it: the column would
/// refuse it on `PostgreSQL` as a storage failure and `SQLite` would store it.
/// The other items of the batch continue.
fn check_contributed_description(contributed: &ContributedDeclaration) -> Result<(), ItemError> {
    match contributed.description.as_deref().map(check_description) {
        None | Some(Ok(())) => Ok(()),
        Some(Err(DomainError::Validation { message, .. })) => {
            Err(refused(reason::DESCRIPTION_TOO_LONG, message))
        }
        // Whatever else the bound may one day refuse, it refuses the supplied
        // value: the item is turned away, never failed as a batch.
        Some(Err(other)) => Err(refused(reason::DESCRIPTION_TOO_LONG, other.wire_message())),
    }
}

fn scope_class_name(class: ScopeClass) -> &'static str {
    match class {
        ScopeClass::Global => "global",
        ScopeClass::Cascading => "cascading",
        ScopeClass::Local => "local",
    }
}

fn major_of(declaration: &Declaration) -> Option<u32> {
    SettingKey::parse(&declaration.key).ok().map(|k| k.major())
}

/// The declaration a contribution of `major` would upgrade: the active one of
/// the highest major on the path, when `major` is above every major the path
/// has used. `None` when the contribution is anything but an upgrade.
fn predecessor_of(on_path: &[Declaration], major: u32) -> Option<&Declaration> {
    let highest = on_path.iter().filter_map(major_of).max()?;
    if major <= highest {
        return None;
    }
    on_path
        .iter()
        .find(|d| major_of(d) == Some(highest) && d.status.is_active())
}

/// The refusal of a declaration that would move a setting across the secret
/// boundary, at the same major or at the next.
fn secretness_changed(key: &SettingKey, stored_secret: bool) -> ItemError {
    let (stored, declared) = if stored_secret {
        ("a secret", "not one")
    } else {
        ("not a secret", "one")
    };
    refused(
        reason::SECRETNESS_CHANGED,
        format!(
            "`{key}` is stored as {stored} and is now declared as {declared}; stored values are \
             not moved across the secret boundary — declare the setting under another name"
        ),
    )
}

/// What a declaration may not change of the row stored at its key: the value
/// type, the side of the secret boundary, the Schema Default, the scope class
/// and the owner. A change of any is refused and nothing is written.
fn unchanged_where_it_must_be(
    existing: &Declaration,
    contributed: &ContributedDeclaration,
    derived: &Derived,
    owner_module: &str,
) -> Result<(), ItemError> {
    let key = &contributed.key;
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-4
    if existing.value_type_id != contributed.value_type_id {
        return Err(refused(
            reason::VALUE_TYPE_CHANGED,
            format!(
                "`{key}` is declared with `{}`; a value type change is a new major, not an \
                 edit — this reconcile runs with nobody watching",
                existing.value_type_id
            ),
        ));
    }
    // A setting declared by its own type keeps its value type by
    // construction, and its type may still change sides of the secret
    // boundary in place. The row would then say one thing of where a
    // value is held and the type another, and the values already stored
    // would stay where the old side put them.
    if existing.has_secret_trait != derived.has_secret_trait {
        return Err(secretness_changed(key, existing.has_secret_trait));
    }
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-4
    // The other behavior-affecting fields ride the same rule: a changed
    // Schema Default or scope class at the same major would alter a live
    // setting's resolution through an unattended path.
    if existing.default_value != contributed.default_value
        || existing.scope_class != scope_class_name(contributed.scope_class)
    {
        return Err(refused(
            reason::BEHAVIOR_AFFECTING_CHANGE,
            format!(
                "`{key}` changes its Schema Default or scope class at the same major; such a \
                 change is carried by a new major"
            ),
        ));
    }
    if existing.owner_module.as_deref() != Some(owner_module) {
        return Err(refused(
            reason::NOT_OWNER,
            format!("`{key}` is owned by another module"),
        ));
    }
    Ok(())
}

fn metadata_differs(existing: &Declaration, metadata: &DeclarationMetadata) -> bool {
    existing.mode != metadata.mode
        || existing.description != metadata.description
        || existing.display_name != metadata.display_name
        || existing.domain_affinity != metadata.domain_affinity
        || existing.licence_feature != metadata.licence_feature
        || existing.data_classification != metadata.data_classification
        || existing.requires_step_up != metadata.requires_step_up
        || existing.anonymous_exposable != metadata.anonymous_exposable
}

fn snapshot(declaration: &Declaration) -> Value {
    serde_json::json!({
        "key": declaration.key,
        "value_type_id": declaration.value_type_id,
        "default_value": declaration.default_value,
        "scope_class": declaration.scope_class,
        "mode": declaration.mode,
        "status": declaration.status.as_str(),
        "description": declaration.description,
        "display_name": declaration.display_name,
        "domain_affinity": declaration.domain_affinity,
        "licence_feature": declaration.licence_feature,
        "data_classification": declaration.data_classification,
        "requires_step_up": declaration.requires_step_up,
        "anonymous_exposable": declaration.anonymous_exposable,
        "owner_module": declaration.owner_module,
    })
}

// @cpt-dod:cpt-cf-settings-service-dod-module-contributions-key:p1
/// Contributed key admission: what the grammar cannot know about the key.
///
/// The SDK hands over a parsed `SettingKey`, so the base and the single
/// derived type were checked on construction; what is admitted here is that the
/// derived half names the category the setting files under.
fn admit(key: &SettingKey) -> Result<Admitted<'_>, ItemError> {
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-1
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-2
    let category_slug = key.category_slug();
    if category_slug.is_empty() {
        return Err(refused(
            reason::KEY_NOT_NAMESPACED,
            format!("`{key}` carries no category segment"),
        ));
    }
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-2
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-1
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-3
    // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-4
    Ok(Admitted {
        category_slug,
        leaf: key.leaf_slug(),
        major: key.major(),
    })
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-4
    // @cpt-end:cpt-cf-settings-service-algo-module-contributions-key:p1:inst-mc-key-3
}

impl<D, Cat, V, S> ContributionService<D, Cat, V, S>
where
    D: DeclarationRepository,
    Cat: CategoryRepository,
    V: ValueRepository,
    S: AuditSink,
{
    /// Build the reconciler over its repositories and ports.
    pub fn new(
        declarations: D,
        categories: Cat,
        values: V,
        validator: Arc<dyn TypeValidator>,
        registrar: Arc<dyn SettingTypeRegistrar>,
        sink: S,
    ) -> Self {
        Self {
            declarations,
            categories,
            values,
            validator,
            registrar,
            secrets: Arc::new(NoSecretManager),
            sink,
        }
    }

    /// Read the credentials a major upgrade carries across from `secrets`, to
    /// check each against the successor's type. Without it none can be read,
    /// and a setting whose tenants hold credentials is not upgraded.
    #[must_use]
    pub fn with_secrets(mut self, secrets: Arc<dyn SecretManager>) -> Self {
        self.secrets = secrets;
        self
    }

    /// Reconcile one contributed declaration, matched by its version-stripped path.
    ///
    /// Runs inside the caller's transaction: a refusal writes nothing, and an
    /// infrastructure failure rolls back whatever was written. `checks` is
    /// what [`Self::credentials_of_call`] read before that transaction.
    ///
    /// # Errors
    /// [`ItemError::Refused`] with a stable reason, or [`ItemError::Failed`]
    /// when a repository, the validator or the registry failed.
    // @cpt-dod:cpt-cf-settings-service-dod-module-contributions-reconcile:p1
    pub async fn reconcile_one<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        checks: &CredentialChecks,
    ) -> Result<Outcome, ItemError> {
        // A key under the published-setting base names a type its gear
        // writes and hands in. Composing a type for it here would put a
        // second, different document under an id the gear owns.
        if contributed.key.is_declared_by_type() {
            return Err(refused(
                reason::DECLARED_BY_TYPE,
                format!(
                    "`{}` is declared by handing in its type (`register_settings`), not by \
                     spelling the declaration out",
                    contributed.key
                ),
            ));
        }
        self.reconcile(
            conn,
            owner_module,
            request_id,
            contributed,
            Origin::Call,
            checks,
        )
        .await
    }

    /// Reconcile one declaration read off a setting's own type (see
    /// [`super::published`]).
    ///
    /// The same reconcile as [`Self::reconcile_one`], except that no type is
    /// composed — the gear's own, registered when it was handed in, is the
    /// type — and the declaration's value type is the setting's own key. `checks` is what
    /// [`Self::credentials_of_published`] read before the transaction.
    ///
    /// # Errors
    /// As [`Self::reconcile_one`]; a key that is not under the
    /// published-setting base, or a value type other than the key, is
    /// [`ItemError::Failed`]: the caller built the declaration wrongly.
    pub async fn reconcile_published<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        checks: &CredentialChecks,
    ) -> Result<Outcome, ItemError> {
        let key = &contributed.key;
        if !key.is_declared_by_type() || contributed.value_type_id != key.as_str() {
            return Err(ItemError::Failed(DomainError::Internal {
                diagnostic: format!(
                    "`{key}` was handed over as a setting type with value type `{}`",
                    contributed.value_type_id
                ),
            }));
        }
        self.reconcile(
            conn,
            owner_module,
            request_id,
            contributed,
            Origin::PublishedType,
            checks,
        )
        .await
    }

    async fn reconcile<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        origin: Origin,
        checks: &CredentialChecks,
    ) -> Result<Outcome, ItemError> {
        let scope = AccessScope::allow_all();
        let key = &contributed.key;
        let admitted = admit(key)?;

        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-1
        let derived = self.derive(contributed, origin).await?;
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-1
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-2
        check_display_name(contributed)?;
        check_contributed_description(contributed)?;
        self.check_default(contributed).await?;
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-2

        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-4
        let on_path = self.declarations_on_path(conn, &scope, key).await?;
        let same_major = on_path
            .iter()
            .find(|d| major_of(d) == Some(admitted.major))
            .cloned();
        let highest = on_path.iter().filter_map(major_of).max();
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-4

        match (same_major, highest) {
            // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-8
            // A lower major than the path has used is refused whether a row of
            // it exists or not, and whatever the status of the higher one:
            // reviving an older major beside a live newer one would break the
            // one active major a path holds, and a gear does not roll a setting
            // back by re-registering an older major — it ships the next one.
            (_, Some(highest)) if admitted.major < highest => Err(refused(
                reason::MAJOR_REGRESSION,
                format!(
                    "`{key}` is a lower major than the stored v{highest}; a gear does not roll a \
                     setting back by re-registering an older major"
                ),
            )),
            // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-8
            (None, None) => {
                self.register_new(
                    conn,
                    &scope,
                    owner_module,
                    request_id,
                    contributed,
                    &admitted,
                    &derived,
                    origin,
                )
                .await
            }
            (Some(existing), _) => {
                self.reconcile_existing(
                    conn,
                    &scope,
                    owner_module,
                    request_id,
                    contributed,
                    &derived,
                    existing,
                )
                .await
            }
            // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-7
            // A higher major than any the path has used: the regression arm
            // above took every lower one, and an equal one has its own row.
            (None, Some(highest)) => {
                let predecessor = on_path
                    .iter()
                    .find(|d| major_of(d) == Some(highest) && d.status.is_active())
                    .cloned();
                match predecessor {
                    Some(predecessor) => {
                        // An upgrade retires the predecessor and mints the
                        // successor under the caller's name: a takeover of the
                        // path unless the caller already owns it. The same rule
                        // the same-major update and the retire path apply to a
                        // row they touch; an administrator's declaration has no
                        // owning module and is never a module's to upgrade.
                        if predecessor.owner_module.as_deref() != Some(owner_module) {
                            return Err(refused(
                                reason::NOT_OWNER,
                                format!(
                                    "`{}` is owned by another module; a higher major does not \
                                     take it over",
                                    predecessor.key
                                ),
                            ));
                        }
                        self.upgrade(
                            conn,
                            &scope,
                            owner_module,
                            request_id,
                            contributed,
                            &admitted,
                            &derived,
                            predecessor,
                            origin,
                            checks,
                        )
                        .await
                    }
                    // Every major on the path is retired: nothing to carry
                    // across and nothing to retire, so the successor is an
                    // ordinary first registration at its own major.
                    None => {
                        self.register_new(
                            conn,
                            &scope,
                            owner_module,
                            request_id,
                            contributed,
                            &admitted,
                            &derived,
                            origin,
                        )
                        .await
                    }
                }
            } // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-7
        }
    }

    /// Retire one declaration the module owns.
    ///
    /// # Errors
    /// [`ItemError::Refused`] when no declaration exists at the key or another
    /// module owns it; [`ItemError::Failed`] on infrastructure failure. An
    /// already retired declaration is `Ok(false)`.
    pub async fn retire_one<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        key: &SettingKey,
    ) -> Result<bool, ItemError> {
        let scope = AccessScope::allow_all();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-2
        let existing = self
            .declarations
            .find_by_key(conn, &scope, key.as_str())
            .await?
            .ok_or_else(|| refused(reason::NOT_FOUND, format!("no declaration at `{key}`")))?;
        if existing.owner_module.as_deref() != Some(owner_module) {
            return Err(refused(
                reason::NOT_OWNER,
                format!("`{key}` is owned by another module"),
            ));
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-2
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-3
        if existing.status.is_retired() {
            return Ok(false);
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-3
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-4
        // Retire, never delete: values are retained and excluded from
        // resolution, and the type stays registered so a re-registration is a
        // lookup rather than a re-mint.
        self.declarations
            .set_status(conn, &scope, existing.id, DeclarationStatus::Retired, None)
            .await?;
        let retired = self.reload(conn, &scope, key).await?;
        self.record(
            conn,
            key,
            owner_module,
            request_id,
            AuditOperation::Remove,
            Some(snapshot(&existing)),
            Some(snapshot(&retired)),
        )
        .await?;
        Ok(true)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-4
    }

    /// Classification, secret handling and the flags, derived from the value
    /// type's traits and what the caller supplied.
    async fn derive(
        &self,
        contributed: &ContributedDeclaration,
        origin: Origin,
    ) -> Result<Derived, ItemError> {
        // The value type has to be one before anything is derived from it,
        // on every reconcile — a first registration, a same-major update, a
        // reactivation and an upgrade all derive first.
        // A refusal of the type refuses this item; a failure of the lookup
        // keeps its own name and fails the item as it is.
        // A setting type is its own value type and was resolved when it was
        // handed in: there is no separate type to vet, and the traits read
        // next fail closed when this process does not hold it.
        if origin == Origin::Call
            && let Err(refusal) = self
                .validator
                .ensure_value_type(&contributed.value_type_id)
                .await?
        {
            return Err(value_type_refused(refusal));
        }
        let traits = match self
            .validator
            .resolve_traits(&contributed.value_type_id)
            .await
        {
            Ok(traits) => traits,
            Err(DomainError::Validation { message, .. }) => {
                return Err(refused(reason::VALUE_TYPE_UNKNOWN, message));
            }
            Err(other) => return Err(other.into()),
        };
        let data_classification = if traits.secret {
            if matches!(
                contributed.data_classification,
                Some(ContributedClassification::Pii)
            ) {
                return Err(refused(
                    reason::CLASSIFICATION_CONFLICT,
                    "the value type carries the secret trait; `secret` is derived and \
                     cannot be declared `pii`",
                ));
            }
            // @cpt-dod:cpt-cf-settings-service-dod-secret-values-placeholder:p1
            if !is_empty_placeholder(&contributed.default_value) {
                return Err(refused(
                    reason::SECRET_DEFAULT_NOT_EMPTY,
                    "a secret setting has no secret default: the placeholder is an empty \
                     value of the type, and the credential is set as a value at a scope",
                ));
            }
            "secret"
        } else {
            match contributed.data_classification {
                Some(ContributedClassification::Pii) => "pii",
                Some(ContributedClassification::Public) | None => "public",
            }
        };
        let anonymous_exposable = contributed.anonymous_exposable.unwrap_or(false);
        if anonymous_exposable && data_classification != "public" {
            return Err(refused(
                reason::EXPOSABLE_NOT_SENSITIVE,
                format!(
                    "a `{data_classification}` setting cannot be exposed on the anonymous surface"
                ),
            ));
        }
        Ok(Derived {
            has_secret_trait: traits.secret,
            data_classification,
            mode: match contributed.mode {
                Some(SettingMode::Advanced) => "advanced",
                Some(SettingMode::Standard) | None => "standard",
            },
            requires_step_up: contributed.requires_step_up.unwrap_or(true),
            anonymous_exposable,
        })
    }

    /// The Schema Default must be a valid value of the type: a declaration
    /// whose default fails would make every unset scope unreadable.
    async fn check_default(&self, contributed: &ContributedDeclaration) -> Result<(), ItemError> {
        let result = self
            .validator
            .validate_value(&contributed.value_type_id, &contributed.default_value)
            .await?;
        match result.violations.first() {
            None => Ok(()),
            Some(first) if first.code == crate::field::VALUE_TYPE_UNKNOWN => Err(refused(
                reason::VALUE_TYPE_UNKNOWN,
                format!("{} — {}", first.field, first.message),
            )),
            Some(first) => Err(refused(
                reason::DEFAULT_INVALID,
                format!("{} — {}", first.field, first.message),
            )),
        }
    }

    /// Every major on the key's stripped path under the key's own base,
    /// whatever its status.
    ///
    /// The same derived half under the other base is another setting: a
    /// setting does not move between the two ways of declaring it by sharing
    /// a path.
    ///
    /// The LIKE prefix is re-checked exactly because `_` is a wildcard there.
    async fn declarations_on_path<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        key: &SettingKey,
    ) -> Result<Vec<Declaration>, ItemError> {
        let stripped_path = key.version_stripped_path();
        let prefix = format!("{}{stripped_path}.v", key.base_type());
        Ok(self
            .declarations
            .find_by_key_prefix(conn, scope, &prefix)
            .await?
            .into_iter()
            .filter(|d| {
                SettingKey::parse(&d.key).is_ok_and(|k| k.version_stripped_path() == stripped_path)
            })
            .collect())
    }

    /// Refuses `key` while another active declaration holds `leaf` in the
    /// category.
    ///
    /// A category holds one active setting of a name, whichever way it is
    /// declared and whoever owns it; the path of `key` is under its own base
    /// and its own vendor and package, so the holder is found here and not
    /// among the majors of the path. Asked before anything is written: the
    /// store's own rule would fail the transaction, and with it the call that
    /// declares the gear's other settings.
    async fn leaf_is_free<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        key: &SettingKey,
        category_id: Uuid,
        leaf: &str,
        own: Option<Uuid>,
    ) -> Result<(), ItemError> {
        let holder = self
            .declarations
            .find_active_by_leaf(conn, scope, category_id, leaf)
            .await?
            .filter(|holder| Some(holder.id) != own);
        match holder {
            None => Ok(()),
            Some(holder) => Err(refused(
                reason::LEAF_NAME_TAKEN,
                format!(
                    "`{key}` is not declared: `{}` is the active `{leaf}` of its category, and a \
                     category holds one active setting of a name; the owner of that one retires \
                     it first",
                    holder.key
                ),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn register_new<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        admitted: &Admitted<'_>,
        derived: &Derived,
        origin: Origin,
    ) -> Result<Outcome, ItemError> {
        let key = &contributed.key;
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-3
        let category_id = self
            .category_for(conn, scope, admitted.category_slug)
            .await?;
        // Nothing on this key's own path holds the name by now: a
        // predecessor is retired before its successor comes here.
        self.leaf_is_free(conn, scope, key, category_id, admitted.leaf, None)
            .await?;
        // A setting declared by its type has that type already: its gear
        // wrote it and handed it in, and the call registered it.
        if origin == Origin::Call {
            self.registrar
                .register_setting_type(key, &contributed.value_type_id)
                .await?;
        }
        let draft = DeclarationDraft {
            key: key.to_string(),
            leaf_slug: admitted.leaf.to_owned(),
            value_type_id: contributed.value_type_id.clone(),
            category_id,
            default_value: contributed.default_value.clone(),
            scope_class: scope_class_name(contributed.scope_class).to_owned(),
            mode: derived.mode.to_owned(),
            requires_step_up: derived.requires_step_up,
            anonymous_exposable: derived.anonymous_exposable,
            domain_affinity: contributed.domain_affinity.clone(),
            has_secret_trait: derived.has_secret_trait,
            data_classification: derived.data_classification.to_owned(),
            source: "module_contributed".to_owned(),
            owner_module: Some(owner_module.to_owned()),
            licence_feature: contributed.licence_feature.clone(),
            display_name: trimmed_display_name(contributed),
            description: contributed.description.clone(),
            created_by: owner_module.to_owned(),
        };
        let inserted = self.declarations.insert(conn, scope, draft).await?;
        self.record(
            conn,
            key,
            owner_module,
            request_id,
            AuditOperation::Create,
            None,
            Some(snapshot(&inserted)),
        )
        .await?;
        Ok(Outcome::Registered)
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-3
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_existing<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        derived: &Derived,
        existing: Declaration,
    ) -> Result<Outcome, ItemError> {
        let key = &contributed.key;
        unchanged_where_it_must_be(&existing, contributed, derived, owner_module)?;
        let metadata = derived.metadata(contributed);
        let changed = metadata_differs(&existing, &metadata);
        let classification_changed = existing.data_classification != metadata.data_classification;

        if existing.status.is_retired() {
            // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-6
            // Revive in place: the row keeps its id and its values stay where
            // they are. The name may have been taken while it sat retired.
            self.leaf_is_free(
                conn,
                scope,
                key,
                existing.category_id,
                &existing.leaf_slug,
                Some(existing.id),
            )
            .await?;
            let redefines = metadata.redefines(&existing);
            self.declarations
                .update_metadata(conn, scope, existing.id, metadata, None, redefines)
                .await?;
            self.declarations
                .set_status(conn, scope, existing.id, DeclarationStatus::Active, None)
                .await?;
            if classification_changed {
                self.values
                    .resync_classification(conn, scope, existing.id, derived.data_classification)
                    .await?;
            }
            // The value type cannot have changed at this major, but the type
            // itself may have gained a compatible revision while the setting
            // sat retired. Every retained value is re-validated before it goes
            // live again; what fails is flagged with its detail and falls
            // through on read rather than being served or discarded.
            // A credential is left as it stands: the type of a secret setting
            // is held to its major, and a flag an upgrade put on a credential
            // it read is not taken off by a pass that reads none.
            for row in self.values.find_all(conn, scope, existing.id).await? {
                let Some(value) = &row.value else {
                    continue;
                };
                let detail = self
                    .revalidate_inline(&contributed.value_type_id, value)
                    .await?;
                if detail.is_some() != row.needs_review {
                    self.values.flag(conn, scope, row.id, detail).await?;
                }
            }
            let revived = self.reload(conn, scope, key).await?;
            self.record(
                conn,
                key,
                owner_module,
                request_id,
                AuditOperation::Change,
                Some(snapshot(&existing)),
                Some(snapshot(&revived)),
            )
            .await?;
            return Ok(Outcome::Reactivated);
            // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-6
        }
        if !changed {
            // Idempotent: a repeated boot converges and changes nothing.
            return Ok(Outcome::Unchanged);
        }
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-5
        let redefines = metadata.redefines(&existing);
        self.declarations
            .update_metadata(conn, scope, existing.id, metadata, None, redefines)
            .await?;
        if classification_changed {
            // @cpt-begin:cpt-cf-settings-service-algo-typed-value-validation-classification-sync:p1:inst-tvv-sync-3
            // In the same transaction as the declaration change, so no window
            // exists in which the two disagree.
            self.values
                .resync_classification(conn, scope, existing.id, derived.data_classification)
                .await?;
            // @cpt-end:cpt-cf-settings-service-algo-typed-value-validation-classification-sync:p1:inst-tvv-sync-3
        }
        let updated = self.reload(conn, scope, key).await?;
        self.record(
            conn,
            key,
            owner_module,
            request_id,
            AuditOperation::Change,
            Some(snapshot(&existing)),
            Some(snapshot(&updated)),
        )
        .await?;
        Ok(Outcome::Updated)
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-5
    }

    /// The category a key's third segment names, created on first use.
    /// Carry a setting to a new major: the successor inserted, every value
    /// copied and re-validated, the predecessor retired, all in the caller's
    /// transaction.
    // @cpt-dod:cpt-cf-settings-service-dod-module-contributions-upgrade:p1
    #[allow(clippy::too_many_arguments)]
    async fn upgrade<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        admitted: &Admitted<'_>,
        derived: &Derived,
        predecessor: Declaration,
        origin: Origin,
        checks: &CredentialChecks,
    ) -> Result<Outcome, ItemError> {
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-4
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-1
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        // @cpt-begin:cpt-cf-settings-service-state-typed-value-validation-review:p1:inst-tvv-state-1
        // Every value the predecessor holds moves to the successor at the same
        // scope. A copy that no longer validates is stored flagged, never
        // coerced and never dropped: an administrator sees it and the resolver
        // falls through it. The rows are read under an update lock, after the
        // declaration's own: the copy is of the latest committed rows whatever
        // snapshot this transaction started from, and a write that was gated
        // while the predecessor was still active either committed before the
        // declaration's lock was taken — and is copied here — or waits on that
        // lock and is refused when it sees the row retired.
        //
        // They are checked before anything is written. A credential is
        // checked like any other value, but not from here: the store is not
        // asked inside a transaction, so each was read before this one began
        // and its verdict is taken by the row and the reference it was read
        // under. A row with no verdict was written since, and refuses the
        // upgrade with nothing written; the caller reads again and retries.
        self.declarations
            .lock_for_update(conn, scope, predecessor.id)
            .await?;
        // The predecessor was chosen before its lock was taken, and it may
        // have been retired in between: by its owner, or by another replica
        // that carried it to a major of its own. What that leaves of the path
        // is not this row's to say — a higher major may stand there now, or
        // have come and gone — so nothing is decided from here. Nothing has
        // been written; the caller reads the path again and reconciles the
        // item against it as it now is.
        let predecessor_key = SettingKey::parse(&predecessor.key).map_err(|err| {
            ItemError::Failed(DomainError::Internal {
                diagnostic: format!("stored key `{}` does not parse: {err}", predecessor.key),
            })
        })?;
        let predecessor = self.reload(conn, scope, &predecessor_key).await?;
        if !predecessor.status.is_active() {
            return Err(refused(
                reason::PATH_CHANGED,
                format!(
                    "`{}` is not upgraded from `{}`, which was retired while the upgrade was \
                     being made; the path is read again",
                    contributed.key, predecessor.key
                ),
            ));
        }
        // The copy below carries each value as it is stored, a reference as a
        // reference and an inline value inline. Across the secret boundary
        // that would file plaintext under a secret setting, or references
        // under a setting read inline, so the upgrade is refused before
        // anything is retired. It is judged against the predecessor as it is
        // under its lock, the one whose values would be carried.
        if predecessor.has_secret_trait != derived.has_secret_trait {
            return Err(secretness_changed(
                &contributed.key,
                predecessor.has_secret_trait,
            ));
        }
        let carried = self.values.lock_all(conn, scope, predecessor.id).await?;
        let mut reviews = Vec::with_capacity(carried.len());
        for row in &carried {
            reviews.push(self.revalidate(contributed, checks, row).await?);
        }
        // @cpt-end:cpt-cf-settings-service-state-typed-value-validation-review:p1:inst-tvv-state-1
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        // The predecessor retires first, and only because it must: the two
        // majors share a leaf name in one category, and `uq_declaration_category_slug`
        // admits one active row for that pair. Everything here is one
        // transaction, so nothing outside it ever sees the moment where the
        // path has no active major, and a failure anywhere leaves the
        // predecessor active and untouched. Its values stay where they are.
        self.declarations
            .set_status(
                conn,
                scope,
                predecessor.id,
                DeclarationStatus::Retired,
                None,
            )
            .await?;
        let retired = self.reload(conn, scope, &predecessor_key).await?;
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-1
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-2
        // The successor, its own default already validated against its own
        // value type by the caller.
        let registered = self
            .register_new(
                conn,
                scope,
                owner_module,
                request_id,
                contributed,
                admitted,
                derived,
                origin,
            )
            .await?;
        if registered != Outcome::Registered {
            return Err(ItemError::Failed(DomainError::Internal {
                diagnostic: format!("registering a successor yielded {registered:?}"),
            }));
        }
        let successor = self.reload(conn, scope, &contributed.key).await?;
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-2
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        // @cpt-begin:cpt-cf-settings-service-state-typed-value-validation-review:p1:inst-tvv-state-1
        for (row, detail) in carried.into_iter().zip(reviews) {
            self.values
                .insert(
                    conn,
                    scope,
                    ValueDraft {
                        declaration_id: successor.id,
                        tenant_id: row.tenant_id,
                        value: row.value.clone(),
                        secret_ref: row.secret_ref.clone(),
                        data_classification: derived.data_classification.to_owned(),
                        needs_review: detail.is_some(),
                        needs_review_detail: detail,
                        set_by: row.set_by.clone(),
                        set_by_tenant: row.set_by_tenant,
                    },
                )
                .await?;
        }
        // @cpt-end:cpt-cf-settings-service-state-typed-value-validation-review:p1:inst-tvv-state-1
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        self.record(
            conn,
            &predecessor_key,
            owner_module,
            request_id,
            AuditOperation::Remove,
            Some(snapshot(&predecessor)),
            Some(snapshot(&retired)),
        )
        .await?;
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-4
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-5
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-6
        // The caller evicts both keys once this commits; which major succeeds
        // which is derivable from the keys themselves — the same stripped path,
        // the highest major below — so no pointer is stored.
        Ok(Outcome::Upgraded {
            retired: predecessor.key.clone(),
        })
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-6
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-5
    }

    /// Re-validate a value an upgrade carries against the successor's type,
    /// returning why it is held for review, or `None` when it still validates.
    ///
    /// A secret row carries a reference and no value. Its credential was read
    /// and checked before the transaction ([`Self::check_credentials`]), and
    /// the verdict is taken here by the row and the reference it holds now.
    async fn revalidate(
        &self,
        contributed: &ContributedDeclaration,
        checks: &CredentialChecks,
        row: &crate::domain::value::StoredValue,
    ) -> Result<Option<String>, ItemError> {
        if let Some(value) = &row.value {
            return self
                .revalidate_inline(&contributed.value_type_id, value)
                .await;
        }
        let Some(secret_ref) = &row.secret_ref else {
            return Ok(None);
        };
        match checks.verdicts.get(&(row.id, secret_ref.clone())) {
            Some(verdict) => Ok(verdict.clone()),
            None => Err(refused(
                reason::CREDENTIALS_CHANGED,
                format!(
                    "`{}` is not upgraded: a credential of its predecessor was set while the \
                     credentials were being checked against its type; the predecessor stays \
                     active with its values",
                    contributed.key
                ),
            )),
        }
    }

    /// Read and check the credentials a contribution call would carry to a
    /// next major, before the transaction of [`Self::reconcile_one`].
    ///
    /// # Errors
    /// As `check_credentials`.
    pub async fn credentials_of_call<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
    ) -> Result<CredentialChecks, ItemError> {
        if contributed.key.is_declared_by_type() {
            return Ok(CredentialChecks::default());
        }
        self.check_credentials(conn, owner_module, request_id, contributed, Origin::Call)
            .await
    }

    /// Whether the declaration at `key`, active or retired, belongs to another
    /// module than `owner_module`. A key nothing is declared at is nobody's.
    ///
    /// # Errors
    /// The lookup failed.
    pub async fn owned_by_another<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        key: &SettingKey,
    ) -> Result<bool, DomainError> {
        let existing = self
            .declarations
            .find_by_key(conn, &AccessScope::allow_all(), key.as_str())
            .await?;
        Ok(existing.is_some_and(|held| held.owner_module.as_deref() != Some(owner_module)))
    }

    /// Vet the type of an earlier major of a path, which the call hands in
    /// beside its successor and which is not reconciled: what the reconcile
    /// derives and checks of a declaration before it reads a row, and what
    /// the row stored at the key may not have changed of.
    ///
    /// # Errors
    /// [`ItemError::Refused`] with the reason the reconcile would give;
    /// [`ItemError::Failed`] when the lookup or the validator failed.
    pub async fn vet_earlier_major<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        contributed: &ContributedDeclaration,
    ) -> Result<(), ItemError> {
        let derived = self.vetted(contributed, Origin::PublishedType).await?;
        let existing = self
            .declarations
            .find_by_key(conn, &AccessScope::allow_all(), contributed.key.as_str())
            .await?;
        match existing {
            Some(existing) => {
                unchanged_where_it_must_be(&existing, contributed, &derived, owner_module)
            }
            None => Ok(()),
        }
    }

    /// Read and check the credentials a setting type would carry to a next
    /// major, before the transaction of
    /// [`Self::reconcile_published`].
    ///
    /// # Errors
    /// As `check_credentials`.
    pub async fn credentials_of_published<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
    ) -> Result<CredentialChecks, ItemError> {
        let key = &contributed.key;
        if !key.is_declared_by_type() || contributed.value_type_id != key.as_str() {
            return Ok(CredentialChecks::default());
        }
        self.check_credentials(
            conn,
            owner_module,
            request_id,
            contributed,
            Origin::PublishedType,
        )
        .await
    }

    /// Read from the Credential Store, and check against the successor's
    /// type, every credential the reconcile of `contributed` would carry to a
    /// next major. Runs **outside** any transaction, on a connection of its
    /// own: see [`CredentialChecks`].
    ///
    /// Nothing is read unless the reconcile would get as far as the copy: the
    /// contribution is a higher major over an active secret predecessor its
    /// module owns, and nothing the reconcile checks first refuses it. What
    /// the reconcile would refuse, it refuses itself; here that is only a
    /// reason to read no credential.
    ///
    /// One `secret_use` record is written for each credential read, under
    /// the predecessor's key — the setting whose credential it is, and the
    /// one that exists whatever becomes of the upgrade — in the tenant that
    /// holds it, the value masked. It is written on this connection and not
    /// in the upgrade's transaction, so a read stays recorded when the
    /// upgrade is refused or rolled back.
    ///
    /// # Errors
    /// [`ItemError::Refused`] as `secret_store_unavailable` when the store
    /// cannot answer; [`ItemError::Failed`] when a repository, the validator
    /// or the audit sink failed.
    async fn check_credentials<C: DBRunner>(
        &self,
        conn: &C,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        origin: Origin,
    ) -> Result<CredentialChecks, ItemError> {
        let mut checks = CredentialChecks::default();
        let scope = AccessScope::allow_all();
        let key = &contributed.key;
        let Ok(admitted) = admit(key) else {
            return Ok(checks);
        };
        let on_path = self.declarations_on_path(conn, &scope, key).await?;
        let Some(predecessor) = predecessor_of(&on_path, admitted.major) else {
            return Ok(checks);
        };
        if !predecessor.has_secret_trait
            || predecessor.owner_module.as_deref() != Some(owner_module)
        {
            return Ok(checks);
        }
        match self.vetted(contributed, origin).await {
            Ok(derived) if derived.has_secret_trait => {}
            Ok(_) | Err(ItemError::Refused { .. }) => return Ok(checks),
            Err(failed) => return Err(failed),
        }
        for row in self.values.find_all(conn, &scope, predecessor.id).await? {
            let (None, Some(secret_ref)) = (&row.value, &row.secret_ref) else {
                continue;
            };
            let verdict = self
                .check_credential(
                    conn,
                    contributed,
                    &predecessor.key,
                    owner_module,
                    request_id,
                    row.tenant_id,
                    secret_ref,
                )
                .await?;
            checks
                .verdicts
                .insert((row.id, secret_ref.clone()), verdict);
        }
        Ok(checks)
    }

    /// What the reconcile derives from a declaration and checks of it before
    /// it reads a row: the same refusals, in the same order.
    async fn vetted(
        &self,
        contributed: &ContributedDeclaration,
        origin: Origin,
    ) -> Result<Derived, ItemError> {
        let derived = self.derive(contributed, origin).await?;
        check_display_name(contributed)?;
        check_contributed_description(contributed)?;
        self.check_default(contributed).await?;
        Ok(derived)
    }

    /// Read one credential and say why it is held for review under the
    /// successor's type, or `None` when it fits.
    ///
    /// A credential the store does not hold, or hands over unreadable, cannot
    /// be said to fit and is held for review. A store that cannot answer
    /// refuses the upgrade.
    #[allow(clippy::too_many_arguments)]
    async fn check_credential<C: DBRunner>(
        &self,
        conn: &C,
        contributed: &ContributedDeclaration,
        predecessor_key: &str,
        owner_module: &str,
        request_id: &str,
        tenant_id: Uuid,
        secret_ref: &str,
    ) -> Result<Option<String>, ItemError> {
        let plaintext = match self
            .secrets
            .resolve_plaintext(predecessor_key, tenant_id, secret_ref)
            .await
        {
            Ok(plaintext) => plaintext,
            Err(DomainError::Unavailable { .. }) => {
                return Err(refused(
                    reason::SECRET_STORE_UNAVAILABLE,
                    format!(
                        "`{}` is not upgraded: the credentials its tenants hold could not be \
                         read to be checked against its type; the predecessor stays active with \
                         its values, and the upgrade is tried again at the next start",
                        contributed.key
                    ),
                ));
            }
            Err(_) => return Ok(Some(CREDENTIAL_NOT_READ.to_owned())),
        };
        // The credential was read, whatever comes of the check: the record is
        // of the read, in the tenant whose credential it is, the value masked.
        let record = AuditRecord::new(
            predecessor_key,
            Some(tenant_id),
            owner_module,
            ActorTenant::machine(),
            AuditOperation::SecretUse,
            request_id,
        )
        .by_module()
        .with_post_image(AuditValue::Masked);
        self.sink
            .append(conn, &AccessScope::allow_all(), record)
            .await?;
        let fits = self
            .credential_fits(&contributed.value_type_id, plaintext.expose_secret())
            .await?;
        Ok((!fits).then(|| CREDENTIAL_DOES_NOT_FIT.to_owned()))
    }

    /// Re-validate a value held inline against a value type, returning the
    /// detail of what refused it, or `None` when it still validates.
    async fn revalidate_inline(
        &self,
        value_type_id: &str,
        value: &Value,
    ) -> Result<Option<String>, ItemError> {
        let result = self.validator.validate_value(value_type_id, value).await?;
        Ok(result
            .violations
            .first()
            .map(|first| format!("{} — {}", first.field, first.message)))
    }

    /// Whether the stored text of a credential is an instance of a type.
    ///
    /// The store keeps a string as itself and anything else as its JSON text,
    /// so the value that was stored is either the text or what the text
    /// parses to; it fits when either does.
    async fn credential_fits(&self, value_type_id: &str, text: &str) -> Result<bool, ItemError> {
        let as_text = Value::String(text.to_owned());
        if self
            .validator
            .validate_value(value_type_id, &as_text)
            .await?
            .violations
            .is_empty()
        {
            return Ok(true);
        }
        let Ok(parsed) = serde_json::from_str::<Value>(text) else {
            return Ok(false);
        };
        if parsed.is_string() {
            return Ok(false);
        }
        Ok(self
            .validator
            .validate_value(value_type_id, &parsed)
            .await?
            .violations
            .is_empty())
    }

    async fn category_for<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        slug: &str,
    ) -> Result<Uuid, ItemError> {
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-3
        let category_key = CategoryKey::parse(slug).map_err(|e| {
            refused(
                reason::KEY_NOT_NAMESPACED,
                format!("the category segment `{slug}` is not a valid category key: {e}"),
            )
        })?;
        if let Some(existing) = self
            .categories
            .find_by_key(conn, scope, &category_key)
            .await?
        {
            return Ok(existing.id);
        }
        // Auto-vivified with the slug as both key and display name; an
        // administrator may rename it later, the key stays.
        let created = self
            .categories
            .insert(
                conn,
                scope,
                CategoryDraft {
                    key: category_key,
                    name: slug.to_owned(),
                    description: None,
                    domain_affinity: None,
                    sort_order: 0,
                    icon: None,
                },
            )
            .await?;
        Ok(created.id)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-3
    }

    async fn reload<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        key: &SettingKey,
    ) -> Result<Declaration, ItemError> {
        self.declarations
            .find_by_key(conn, scope, key.as_str())
            .await?
            .ok_or_else(|| {
                ItemError::Failed(DomainError::Internal {
                    diagnostic: format!("`{key}` vanished inside its own transaction"),
                })
            })
    }

    /// One audit record per changed row, with the module as the actor.
    ///
    /// **The record carries no tenant, and the path therefore resolves none.**
    /// A declaration is a platform-wide definition and sits at no scope, so
    /// there is no tenant whose history it belongs to (§4.7). It used to borrow
    /// the root tenant to fill a column that was `NOT NULL`, and learning the
    /// root tenant means asking the Tenant Resolver — from inside this
    /// transaction, which `toolkit-db` refuses outright. That is what stopped
    /// hosts from booting, and it was paid for a value no reader matches on.
    ///
    /// Written only where a row actually changed. A boot that reconciles the
    /// same set converges to `Outcome::Unchanged` above every call site here
    /// and records nothing, so the trail carries installs and upgrades rather
    /// than one entry per restart.
    #[allow(clippy::too_many_arguments)]
    async fn record<C: DBRunner>(
        &self,
        conn: &C,
        key: &SettingKey,
        owner_module: &str,
        request_id: &str,
        operation: AuditOperation,
        pre: Option<Value>,
        post: Option<Value>,
    ) -> Result<(), DomainError> {
        // A machine act has no security context to take a tenant from: the
        // record names no actor tenant, so no tenant reader is shown its actor
        // and a platform administrator is.
        let mut rec = AuditRecord::new(
            key.as_str(),
            None,
            owner_module,
            ActorTenant::machine(),
            operation,
            request_id,
        )
        .by_module();
        if let Some(pre) = pre {
            rec = rec.with_pre_image(AuditValue::definition(pre));
        }
        if let Some(post) = post {
            rec = rec.with_post_image(AuditValue::definition(post));
        }
        // Written on the same unscoped path as the row it audits, inside its
        // transaction: a scopeless row cannot satisfy a tenant predicate, so a
        // constrained scope here would fail the insert closed.
        self.sink.append(conn, &AccessScope::allow_all(), rec).await
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod service_tests;
