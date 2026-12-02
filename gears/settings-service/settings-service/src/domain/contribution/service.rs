//! The reconcile itself, one declaration at a time.

use std::sync::Arc;
use toolkit_macros::domain_model;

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
    sink: S,
}

/// How a declaration reached the reconcile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Contributed by a call: the value type is a separate type the caller
    /// names, and the setting's own type is composed and registered here.
    Call,
    /// Read off the setting's own published type: the type is in the
    /// registry already, and it is its own value type.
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
            sink,
        }
    }

    /// Reconcile one contributed declaration, matched by its version-stripped path.
    ///
    /// Runs inside the caller's transaction: a refusal writes nothing, and an
    /// infrastructure failure rolls back whatever was written.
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
    ) -> Result<Outcome, ItemError> {
        // A key under the published-setting base names a type its gear
        // publishes. Composing a type for it here would put a second, different
        // document under an id the gear owns.
        if contributed.key.is_declared_by_type() {
            return Err(refused(
                reason::DECLARED_BY_TYPE,
                format!(
                    "`{}` is declared by publishing its type with the owning gear's GTS                      manifest, not by this call",
                    contributed.key
                ),
            ));
        }
        self.reconcile(conn, owner_module, request_id, contributed, Origin::Call)
            .await
    }

    /// Reconcile one declaration read off a setting's own published type
    /// (see [`super::published`]).
    ///
    /// The same reconcile as [`Self::reconcile_one`], except that no type is
    /// composed or registered — the registry admitted the gear's own — and the
    /// declaration's value type is the setting's own key.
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
    ) -> Result<Outcome, ItemError> {
        let key = &contributed.key;
        if !key.is_declared_by_type() || contributed.value_type_id != key.as_str() {
            return Err(ItemError::Failed(DomainError::Internal {
                diagnostic: format!(
                    "`{key}` was handed over as a published setting type with value type `{}`",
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
        // A published setting type is its own value type and was admitted by
        // the registry: there is no separate type to vet, and the traits read
        // next fail closed when the registry does not hold it.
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
        // A published setting type is in the registry already: its gear put
        // it there, and that is where this declaration was read from.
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
        let metadata = derived.metadata(contributed);
        let changed = metadata_differs(&existing, &metadata);
        let classification_changed = existing.data_classification != metadata.data_classification;

        if existing.status.is_retired() {
            // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-reconcile:p1:inst-mc-rec-6
            // Revive in place: the row keeps its id and its values stay where
            // they are.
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
            for row in self.values.find_all(conn, scope, existing.id).await? {
                let detail = self.revalidate(&contributed.value_type_id, &row).await?;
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
    ) -> Result<Outcome, ItemError> {
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-4
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-1
        // The predecessor retires first, and only because it must: the two
        // majors share a leaf name in one category, and `uq_declaration_category_slug`
        // admits one active row for that pair. Everything here is one
        // transaction, so nothing outside it ever sees the moment where the
        // path has no active major, and a failure anywhere leaves the
        // predecessor active and untouched. Its values stay where they are.
        let predecessor_key = SettingKey::parse(&predecessor.key).map_err(|err| {
            ItemError::Failed(DomainError::Internal {
                diagnostic: format!("stored key `{}` does not parse: {err}", predecessor.key),
            })
        })?;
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
        // Every value the predecessor holds moves to the successor at the same
        // scope. A copy that no longer validates is stored flagged, never
        // coerced and never dropped: an administrator sees it and the resolver
        // falls through it. The rows are read under an update lock: the copy
        // is of the latest committed rows whatever snapshot this transaction
        // started from, and a write that was gated while the predecessor was
        // still active either committed before the retirement above took the
        // declaration's lock — and is copied here — or waits on that lock and
        // is refused when it sees the row retired.
        let carried = self.values.lock_all(conn, scope, predecessor.id).await?;
        for row in carried {
            let detail = self.revalidate(&contributed.value_type_id, &row).await?;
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

    /// Re-validate a retained value against a value type, returning the detail
    /// of what refused it, or `None` when it still validates.
    ///
    /// A secret row carries a reference rather than a value, and a reference is
    /// not the credential's shape: there is nothing here to validate.
    async fn revalidate(
        &self,
        value_type_id: &str,
        row: &crate::domain::value::StoredValue,
    ) -> Result<Option<String>, ItemError> {
        let Some(value) = &row.value else {
            return Ok(None);
        };
        let result = self.validator.validate_value(value_type_id, value).await?;
        Ok(result
            .violations
            .first()
            .map(|first| format!("{} — {}", first.field, first.message)))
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
