// @cpt-dod:cpt-cf-settings-service-dod-module-contributions-operations:p1
//! The in-process `SettingsContributionClient`.
//!
//! Bound into `ClientHub` at init and resolved by a contributing gear from its
//! own init. Each declaration is reconciled in its own transaction: a refused
//! item writes nothing and is reported per key, a failed one rolls back, and
//! the others land regardless. What a next major has to ask the Credential
//! Store is asked before that transaction and never inside it. An upgrade
//! that finds its predecessor retired, or a credential set, since it read
//! them is run once more.
//!
//! The same client runs the pass over the settings declared by their own
//! published types ([`PublishedSettingsPass`]): nobody calls it for those, so
//! the gear runs it itself, once, at its init. A setting refused there is not
//! tried again until the next start: what the gear repeats on a timer is the
//! comparison of the registry's copies with these types, which declares
//! nothing.
//! In that pass a write the store refuses on a unique key or name is read
//! again once and then reported per key: another replica of the release may
//! have committed the same row, and a name held by something else costs the
//! one setting.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::SettingsContributionClient;
use settings_service_sdk::models::{ContributedDeclaration, ContributionError, ReconcileResult};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::legacy::DbExt;
use toolkit_db::{DbError, legacy::DBProvider};
use toolkit_security::SecurityContext;

use crate::domain::category::CategoryRepository;
use crate::domain::coherence::CoherencePublisher;
use crate::domain::contribution::published::{declaration_of, owner_of};
use crate::domain::contribution::{
    ContributionService, ItemError, Outcome, PublishedSettings, reason,
};
use crate::domain::declaration::DeclarationRepository;
use uuid::Uuid;

use crate::audit::AuditSink;
use crate::domain::error::DomainError;
use crate::domain::ports::{ChangePublisher, ValueEvent};
use crate::domain::resolution::EffectiveCache;
use crate::domain::value::ValueRepository;
use crate::field;

/// The SDK trait over the reconciler and the database.
pub struct ContributionClient<D, Cat, V, S> {
    db: Arc<DBProvider<DbError>>,
    service: Arc<ContributionService<D, Cat, V, S>>,
    cache: Arc<EffectiveCache>,
    publisher: Arc<dyn ChangePublisher>,
    published: Option<Arc<dyn PublishedSettings>>,
    coherence: Option<Arc<CoherencePublisher>>,
}

/// How a set of declarations reached the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A module's call.
    Call,
    /// The pass over the published setting types.
    PublishedType,
}

/// One pass over the settings declared by their own published types: every
/// live type reconciled as a declaration, every deleted one's setting retired.
#[async_trait]
pub trait PublishedSettingsPass: Send + Sync {
    /// Run the pass once.
    ///
    /// # Errors
    /// The registry could not be listed, or the database failed. A type that
    /// makes no declaration is not an error of the pass: it is reported in the
    /// result, per key, and the others are reconciled.
    async fn run(&self) -> Result<ReconcileResult, CanonicalError>;
}

impl<D, Cat, V, S> ContributionClient<D, Cat, V, S> {
    /// Serve the contract over this database and reconciler, evicting the
    /// effective-value cache for every declaration it changes.
    pub fn new(
        db: Arc<DBProvider<DbError>>,
        service: Arc<ContributionService<D, Cat, V, S>>,
        cache: Arc<EffectiveCache>,
        publisher: Arc<dyn ChangePublisher>,
    ) -> Self {
        Self {
            db,
            service,
            cache,
            publisher,
            published: None,
            coherence: None,
        }
    }

    /// Publish `cache_invalidate` at the end of every pass through `hook`.
    /// The root tenant comes from the hook's client cache: the Reconciler
    /// resolves no tenant, and a pass before the id is known is skipped.
    #[must_use]
    pub fn with_coherence(mut self, hook: Arc<CoherencePublisher>) -> Self {
        self.coherence = Some(hook);
        self
    }

    /// The end of a pass: one broadcast naming every key it changed, under one
    /// correlation id minted for the pass. Nothing when it changed none.
    async fn publish_pass(&self, changed: Vec<String>, pass_id: Uuid) {
        if changed.is_empty() {
            return;
        }
        if let Some(hook) = &self.coherence {
            hook.publish_declaration_changes(changed, pass_id).await;
        }
    }

    /// Read the settings declared by their own published types from
    /// `published`; without it [`PublishedSettingsPass::run`] finds none.
    #[must_use]
    pub fn with_published_settings(mut self, published: Arc<dyn PublishedSettings>) -> Self {
        self.published = Some(published);
        self
    }

    async fn publish_registered(&self, key: &str, owner_module: &str) {
        self.publisher
            .publish(ValueEvent::DeclarationRegistered {
                key: key.to_owned(),
                actor: owner_module.to_owned(),
            })
            .await;
    }
}

/// A refusal carried out of a transaction that committed nothing.
type Refusal = (&'static str, String);

fn refusal_of(key: &SettingKey, (code, message): Refusal) -> ContributionError {
    ContributionError {
        key: key.to_string(),
        code: code.to_owned(),
        message,
    }
}

impl<D, Cat, V, S> ContributionClient<D, Cat, V, S>
where
    D: DeclarationRepository + 'static,
    Cat: CategoryRepository + 'static,
    V: ValueRepository + 'static,
    S: AuditSink + 'static,
{
    /// Reconcile one declaration in a transaction of its own.
    ///
    /// A refusal comes back as `Ok(Err(_))`, so the transaction commits what
    /// it did not write; a failure is `Err` and rolls back. The future owns
    /// its inputs: it must outlive any transaction lifetime the database
    /// picks.
    ///
    /// The credentials a next major would carry are read and checked first,
    /// on a connection outside the transaction: the Credential Store of this
    /// process opens a connection of its own, which a task holding a
    /// transaction is refused. The transaction takes the verdicts with it.
    async fn reconcile_in_transaction(
        &self,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        origin: Origin,
    ) -> Result<Result<Outcome, Refusal>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        let checks = {
            let conn = self.db.conn()?;
            let read = match origin {
                Origin::Call => {
                    self.service
                        .credentials_of_call(&conn, owner_module, request_id, contributed)
                        .await
                }
                Origin::PublishedType => {
                    self.service
                        .credentials_of_published(&conn, owner_module, request_id, contributed)
                        .await
                }
            };
            match read {
                Ok(checks) => checks,
                Err(ItemError::Refused { code, message }) => return Ok(Err((code, message))),
                Err(ItemError::Failed(err)) => return Err(err),
            }
        };
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        let service = Arc::clone(&self.service);
        let owner = owner_module.to_owned();
        let rid = request_id.to_owned();
        let contributed = contributed.clone();
        self.db
            .db()
            .transaction_ref_mapped(move |tx| {
                Box::pin(async move {
                    let reconciled = match origin {
                        Origin::Call => {
                            service
                                .reconcile_one(tx, &owner, &rid, &contributed, &checks)
                                .await
                        }
                        Origin::PublishedType => {
                            service
                                .reconcile_published(tx, &owner, &rid, &contributed, &checks)
                                .await
                        }
                    };
                    match reconciled {
                        Ok(outcome) => Ok(Ok(outcome)),
                        Err(ItemError::Refused { code, message }) => Ok(Err((code, message))),
                        Err(ItemError::Failed(err)) => Err(err),
                    }
                })
            })
            .await
    }

    /// Reconcile one declaration, running it again once where a second run
    /// is what settles it: a predecessor retired or a credential set while
    /// the upgrade was being made, and, in the pass over the published types,
    /// a write the store refused on a unique key or name.
    async fn reconcile_item(
        &self,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        origin: Origin,
    ) -> Result<Result<Outcome, Refusal>, DomainError> {
        let mut outcome = self
            .reconcile_in_transaction(owner_module, request_id, contributed, origin)
            .await;
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        // A credential set between the check and the upgrade, or a
        // predecessor retired between the read of the path and its lock, is
        // no reason to leave the item for the next start: nothing was
        // written, so it is read again once, from the path and the
        // credentials as they now are. The second run is an ordinary one and
        // gives what it would have given had the change come first. A second
        // such change is reported as it is.
        if matches!(
            &outcome,
            Ok(Err((code, _))) if [reason::CREDENTIALS_CHANGED, reason::PATH_CHANGED].contains(code)
        ) {
            outcome = self
                .reconcile_in_transaction(owner_module, request_id, contributed, origin)
                .await;
        }
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        // The store's own rule on a name is not an infrastructure failure
        // of the pass. Every replica of a release walks the same types, so
        // a write refused by a unique index is most often the same row
        // another replica committed between this one's reads and its
        // write: the transaction is rolled back and the item read again,
        // and what the other replica wrote is then found and left as it
        // is. A second refusal is no race: something else holds a name
        // this setting needs — its category's, under another key — and
        // that costs this setting alone. A call keeps its own contract.
        if origin == Origin::PublishedType && matches!(outcome, Err(DomainError::Conflict { .. })) {
            outcome = match self
                .reconcile_in_transaction(owner_module, request_id, contributed, origin)
                .await
            {
                Err(DomainError::Conflict { detail }) => Ok(Err((
                    reason::NAME_TAKEN,
                    format!("`{}` is not declared: {detail}", contributed.key),
                ))),
                read_again => read_again,
            };
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        // What the types registry will never take — a vendor the deployment's
        // policy does not admit, a value type a setting may not refer to, a key
        // whose type was deleted — is a verdict on this declaration and costs
        // the set nothing else. It is turned into one here, once the
        // transaction is rolled back: inside it a refusal commits what was done
        // before the type was registered — a category made for the setting, a
        // predecessor already retired.
        match outcome {
            Err(DomainError::Validation {
                code: field::VENDOR_NOT_ADMITTED,
                message,
                ..
            }) => Ok(Err((reason::VENDOR_NOT_ADMITTED, message))),
            Err(DomainError::Validation {
                code: field::VALUE_TYPE_UNSUPPORTED,
                message,
                ..
            }) => Ok(Err((reason::VALUE_TYPE_UNSUPPORTED, message))),
            Err(DomainError::SettingTypeDeleted { detail }) => {
                Ok(Err((reason::SETTING_TYPE_DELETED, detail)))
            }
            outcome => outcome,
        }
    }

    /// Reconcile a set of declarations, each under the module it is filed
    /// under and in its own transaction.
    async fn reconcile_set(
        &self,
        declarations: Vec<(String, ContributedDeclaration)>,
        origin: Origin,
    ) -> Result<ReconcileResult, CanonicalError> {
        // One id correlates every record this reconcile writes; there is no
        // HTTP request to take one from.
        let pass_id = Uuid::new_v4();
        let request_id = pass_id.to_string();
        let mut changed: Vec<String> = Vec::new();
        let mut result = ReconcileResult::default();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-2
        for (owner_module, contributed) in declarations {
            let key = contributed.key.clone();
            let outcome = self
                .reconcile_item(&owner_module, &request_id, &contributed, origin)
                .await;
            // A changed declaration changes what every scope resolves to —
            // its default, its traits, its very existence — so the key is
            // evicted whole and re-resolves lazily.
            if matches!(&outcome, Ok(Ok(o)) if *o != Outcome::Unchanged) {
                self.cache.invalidate_key(key.as_str());
            }
            // What peers must evict: a revive, an upgrade (both keys) and an
            // in-place reclassification; a new key has nothing cached and a
            // metadata-only edit changes nothing a cached value carries.
            match &outcome {
                Ok(Ok(Outcome::Reactivated | Outcome::Updated { reclassified: true })) => {
                    changed.push(key.to_string());
                }
                Ok(Ok(Outcome::Upgraded { retired })) => {
                    changed.push(key.to_string());
                    changed.push(retired.clone());
                }
                _ => {}
            }
            // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-5
            // An upgrade changes two keys: the successor, evicted above, and the
            // predecessor it retired, which must stop resolving as active.
            if let Ok(Ok(Outcome::Upgraded { retired })) = &outcome {
                self.cache.invalidate_key(retired);
            }
            // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-5
            // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-5
            // The declaration events, published once the reconcile is
            // durable: a consumer learns a setting appeared, moved to a new
            // major, came back, or had its metadata rewritten. The audit record
            // of each change was written inside its transaction, with no
            // tenant, a declaration having no scope; these events are what a
            // consumer learns the change from, and the metadata one matters
            // most: the reconcile is the only way a contributed declaration's
            // gates can change at all.
            match &outcome {
                Ok(Ok(Outcome::Registered)) => {
                    self.publish_registered(key.as_str(), &owner_module).await;
                }
                Ok(Ok(Outcome::Upgraded { retired })) => {
                    self.publish_registered(key.as_str(), &owner_module).await;
                    self.publisher
                        .publish(ValueEvent::DeclarationRetired {
                            key: retired.clone(),
                            actor: owner_module.clone(),
                        })
                        .await;
                }
                Ok(Ok(Outcome::Reactivated)) => {
                    self.publisher
                        .publish(ValueEvent::DeclarationReactivated {
                            key: key.to_string(),
                            actor: owner_module.clone(),
                        })
                        .await;
                }
                Ok(Ok(Outcome::Updated { .. })) => {
                    self.publisher
                        .publish(ValueEvent::DeclarationUpdated {
                            key: key.to_string(),
                            actor: owner_module.clone(),
                        })
                        .await;
                }
                _ => {}
            }
            // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-5
            match outcome {
                // An upgrade is a registration of the successor as far as the
                // counts go; what it retired is the predecessor, not one of the
                // keys the caller asked to retire.
                Ok(Ok(Outcome::Registered | Outcome::Upgraded { .. })) => result.registered += 1,
                Ok(Ok(Outcome::Updated { .. })) => result.updated += 1,
                Ok(Ok(Outcome::Reactivated)) => result.reactivated += 1,
                Ok(Ok(Outcome::Unchanged)) => {}
                Ok(Err(refusal)) => result.errors.push(refusal_of(&key, refusal)),
                Err(err) => {
                    // What committed before the failure is still announced.
                    self.publish_pass(changed, pass_id).await;
                    return Err(CanonicalError::from(err));
                }
            }
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-2
        // The pass's end: one broadcast for every key it changed.
        self.publish_pass(changed, pass_id).await;
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-6
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-6
    }

    /// Retire a set of declarations, each as the module it is filed under
    /// and in its own transaction.
    // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-1
    async fn retire_set(
        &self,
        keys: Vec<(String, SettingKey)>,
    ) -> Result<ReconcileResult, CanonicalError> {
        // One id correlates every record this retire writes.
        let pass_id = Uuid::new_v4();
        let request_id = pass_id.to_string();
        let mut changed: Vec<String> = Vec::new();
        let mut result = ReconcileResult::default();
        for (owner_module, key) in keys {
            let service = Arc::clone(&self.service);
            let owner = owner_module.clone();
            let rid = request_id.clone();
            let moved = key.clone();
            let outcome: Result<Result<bool, Refusal>, DomainError> = self
                .db
                .db()
                .transaction_ref_mapped(move |tx| {
                    Box::pin(async move {
                        match service.retire_one(tx, &owner, &rid, &moved).await {
                            Ok(retired) => Ok(Ok(retired)),
                            Err(ItemError::Refused { code, message }) => Ok(Err((code, message))),
                            Err(ItemError::Failed(err)) => Err(err),
                        }
                    })
                })
                .await;
            // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-5
            if matches!(outcome, Ok(Ok(true))) {
                self.cache.invalidate_key(key.as_str());
                changed.push(key.to_string());
                self.publisher
                    .publish(ValueEvent::DeclarationRetired {
                        key: key.to_string(),
                        actor: owner_module.clone(),
                    })
                    .await;
            }
            // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-5
            match outcome {
                Ok(Ok(true)) => result.retired += 1,
                Ok(Ok(false)) => {}
                Ok(Err(refusal)) => result.errors.push(refusal_of(&key, refusal)),
                Err(err) => {
                    self.publish_pass(changed, pass_id).await;
                    return Err(CanonicalError::from(err));
                }
            }
        }
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-6
        // The pass's end: one broadcast for every key it retired.
        self.publish_pass(changed, pass_id).await;
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-6
    }
    // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-1
}

#[async_trait]
impl<D, Cat, V, S> SettingsContributionClient for ContributionClient<D, Cat, V, S>
where
    D: DeclarationRepository + 'static,
    Cat: CategoryRepository + 'static,
    V: ValueRepository + 'static,
    S: AuditSink + 'static,
{
    async fn register_declarations(
        &self,
        _ctx: &SecurityContext,
        owner_module: String,
        declarations: Vec<ContributedDeclaration>,
    ) -> Result<ReconcileResult, CanonicalError> {
        let declarations = declarations
            .into_iter()
            .map(|contributed| (owner_module.clone(), contributed))
            .collect();
        self.reconcile_set(declarations, Origin::Call).await
    }

    async fn retire_declarations(
        &self,
        _ctx: &SecurityContext,
        owner_module: String,
        keys: Vec<SettingKey>,
    ) -> Result<ReconcileResult, CanonicalError> {
        let keys = keys
            .into_iter()
            .map(|key| (owner_module.clone(), key))
            .collect();
        self.retire_set(keys).await
    }
}

/// The declarations of the highest live major on each path.
///
/// A gear that ships the next major of a setting publishes a new type and
/// leaves the old one where it is: the registry keeps what was published. The
/// older major is therefore not a declaration the gear still makes, and
/// reconciling it beside its successor would be refused as a regression on
/// every pass. The order of the survivors is the order they were listed in.
fn latest_majors(
    declarations: Vec<(String, ContributedDeclaration)>,
) -> Vec<(String, ContributedDeclaration)> {
    let mut highest: HashMap<String, u32> = HashMap::new();
    for (_, contributed) in &declarations {
        let key = &contributed.key;
        let major = highest
            .entry(key.version_stripped_path().to_owned())
            .or_insert(0);
        *major = (*major).max(key.major());
    }
    declarations
        .into_iter()
        .filter(|(_, contributed)| {
            let key = &contributed.key;
            highest.get(key.version_stripped_path()) == Some(&key.major())
        })
        .collect()
}

#[async_trait]
impl<D, Cat, V, S> PublishedSettingsPass for ContributionClient<D, Cat, V, S>
where
    D: DeclarationRepository + 'static,
    Cat: CategoryRepository + 'static,
    V: ValueRepository + 'static,
    S: AuditSink + 'static,
{
    // @cpt-dod:cpt-cf-settings-service-dod-module-contributions-published:p1
    async fn run(&self) -> Result<ReconcileResult, CanonicalError> {
        let Some(published) = self.published.as_ref() else {
            return Ok(ReconcileResult::default());
        };
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-2
        let listed = published.list().await.map_err(CanonicalError::from)?;
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-2
        let mut live = Vec::new();
        let mut deleted = Vec::new();
        let mut refused = Vec::new();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
        for setting in listed {
            // The base itself matches its own pattern, and a type derived from
            // a setting type is no setting: neither is a key, and neither is a
            // fault of anybody's.
            let Ok(key) = SettingKey::parse(&setting.type_id) else {
                continue;
            };
            if !key.is_declared_by_type() {
                continue;
            }
            let owner = owner_of(&key);
            if !setting.active {
                deleted.push((owner, key));
                continue;
            }
            match declaration_of(key.clone(), &setting) {
                Ok(contributed) => live.push((owner, contributed)),
                Err(refusal) => refused.push(refusal_of(&key, refusal)),
            }
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-4
        let live = latest_majors(live);
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-4
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-5
        let mut result = self.reconcile_set(live, Origin::PublishedType).await?;
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-5
        result.errors.extend(refused);
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-6
        let retired = self.retire_set(deleted).await?;
        result.retired += retired.retired;
        // A deleted type whose setting was never declared here has nothing to
        // retire; every other refusal of a retirement is reported.
        result.errors.extend(
            retired
                .errors
                .into_iter()
                .filter(|error| error.code != reason::NOT_FOUND),
        );
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-6
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
    }
}
