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
//! A gear declares a setting either way through this client: by spelling the
//! declaration out (`register_declarations`), or by handing in the setting's
//! own type (`register_settings`), which the declaration is then read
//! from. Both are calls the gear makes from its own init, and both answer it
//! with what became of each setting.
//! For a setting declared by its type, a write the store refuses on a unique
//! key or name is read again once and then reported per key: another replica
//! of the release may have committed the same row, and a name held by
//! something else costs the one setting.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::SettingsContributionClient;
use settings_service_sdk::models::{ContributedDeclaration, ContributionError, ReconcileResult};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::{DBProvider, DbError};
use toolkit_security::SecurityContext;

use crate::domain::category::CategoryRepository;
use crate::domain::contribution::published::declaration_of;
use crate::domain::contribution::{ContributionService, ItemError, Outcome, reason};
use crate::domain::declaration::DeclarationRepository;
use uuid::Uuid;

use crate::audit::AuditSink;
use crate::domain::error::DomainError;
use crate::domain::ports::{ChangePublisher, ValueEvent};
use crate::domain::resolution::EffectiveCache;
use crate::domain::value::ValueRepository;
use crate::infra::setting_type_registration::SettingTypeRegistration;
use crate::infra::setting_types::{SettingTypes, resolve};

/// The SDK trait over the reconciler and the database.
pub struct ContributionClient<D, Cat, V, S> {
    db: Arc<DBProvider<DbError>>,
    service: Arc<ContributionService<D, Cat, V, S>>,
    cache: Arc<EffectiveCache>,
    publisher: Arc<dyn ChangePublisher>,
    types: Option<HandedInTypes>,
    /// Held by one `register_settings` at a time.
    registering: tokio::sync::Mutex<()>,
}

/// Where a setting type handed in goes: into the Types Registry, for those
/// who read types, and into what this process checks values against.
struct HandedInTypes {
    registration: SettingTypeRegistration,
    held: Arc<SettingTypes>,
}

/// How a set of declarations reached the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A declaration the module spelled out (`register_declarations`).
    Call,
    /// A declaration read off the setting's own type
    /// (`register_settings`).
    PublishedType,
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
            types: None,
            registering: tokio::sync::Mutex::new(()),
        }
    }

    /// Register the setting types the gears hand in through `registration`
    /// and keep them in `held`, which the value check reads them from.
    /// Without it a setting declared by its type has an unknown type and is
    /// refused.
    #[must_use]
    pub fn with_setting_types(
        mut self,
        registration: SettingTypeRegistration,
        held: Arc<SettingTypes>,
    ) -> Self {
        self.types = Some(HandedInTypes { registration, held });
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
    /// the upgrade was being made, and, for a setting declared by its type,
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
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
        // The store's own rule on a name is not an infrastructure failure
        // of the call. Every replica of a release hands in the same types
        // as it starts, so a write refused by a unique index is most often
        // the same row another replica committed between this one's reads
        // and its write: the transaction is rolled back and the item read
        // again, and what the other replica wrote is then found and left
        // as it is. A second refusal is no race: something else holds a
        // name this setting needs — its category's, under another key —
        // and that costs this setting alone. A spelled-out declaration
        // keeps its own contract.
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
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
        outcome
    }

    /// Reconcile the declarations of one call, each in its own transaction.
    async fn reconcile_set(
        &self,
        owner_module: &str,
        declarations: Vec<ContributedDeclaration>,
        origin: Origin,
    ) -> Result<ReconcileResult, CanonicalError> {
        // One id correlates every record this reconcile writes; there is no
        // HTTP request to take one from.
        let request_id = Uuid::new_v4().to_string();
        let mut result = ReconcileResult::default();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-2
        for contributed in declarations {
            let key = contributed.key.clone();
            let outcome = self
                .reconcile_item(owner_module, &request_id, &contributed, origin)
                .await;
            // A changed declaration changes what every scope resolves to —
            // its default, its traits, its very existence — so the key is
            // evicted whole and re-resolves lazily.
            if matches!(&outcome, Ok(Ok(o)) if *o != Outcome::Unchanged) {
                self.cache.invalidate_key(key.as_str());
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
                    self.publish_registered(key.as_str(), owner_module).await;
                }
                Ok(Ok(Outcome::Upgraded { retired })) => {
                    self.publish_registered(key.as_str(), owner_module).await;
                    self.publisher
                        .publish(ValueEvent::DeclarationRetired {
                            key: retired.clone(),
                            actor: owner_module.to_owned(),
                        })
                        .await;
                }
                Ok(Ok(Outcome::Reactivated)) => {
                    self.publisher
                        .publish(ValueEvent::DeclarationReactivated {
                            key: key.to_string(),
                            actor: owner_module.to_owned(),
                        })
                        .await;
                }
                Ok(Ok(Outcome::Updated)) => {
                    self.publisher
                        .publish(ValueEvent::DeclarationUpdated {
                            key: key.to_string(),
                            actor: owner_module.to_owned(),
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
                Ok(Ok(Outcome::Updated)) => result.updated += 1,
                Ok(Ok(Outcome::Reactivated)) => result.reactivated += 1,
                Ok(Ok(Outcome::Unchanged)) => {}
                Ok(Err(refusal)) => result.errors.push(refusal_of(&key, refusal)),
                Err(err) => return Err(CanonicalError::from(err)),
            }
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-2
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-6
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-6
    }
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
        self.reconcile_set(&owner_module, declarations, Origin::Call)
            .await
    }

    // @cpt-dod:cpt-cf-settings-service-dod-module-contributions-published:p1
    async fn register_settings(
        &self,
        _ctx: &SecurityContext,
        owner_module: String,
        types: Vec<serde_json::Value>,
    ) -> Result<ReconcileResult, CanonicalError> {
        // One call at a time: a type is registered and kept for the value
        // check before its declaration is reconciled, and two calls that
        // state the same key must not interleave between the two.
        let _one_call = self.registering.lock().await;
        let mut refused = Vec::new();
        let mut read = Vec::new();
        for document in resolve(&types) {
            let resolved = match document {
                Ok(resolved) => resolved,
                Err(unread) => {
                    let (code, message) = unread.refusal;
                    refused.push(ContributionError {
                        key: unread.named,
                        code: code.to_owned(),
                        message,
                    });
                    continue;
                }
            };
            // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
            // A key another module declared is refused before its type is
            // registered or kept: that module's type stays the one the
            // registry holds and its values are checked against.
            let foreign = {
                let conn = self.db.conn().map_err(DomainError::from)?;
                self.service
                    .owned_by_another(&conn, &owner_module, &resolved.key)
                    .await?
            };
            if foreign {
                refused.push(refusal_of(
                    &resolved.key,
                    (
                        reason::NOT_OWNER,
                        format!("`{}` is owned by another module", resolved.key),
                    ),
                ));
                continue;
            }
            // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
            // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-4
            match declaration_of(resolved.key.clone(), &resolved.setting) {
                Ok(contributed) => read.push((resolved, contributed)),
                Err(refusal) => refused.push(refusal_of(&resolved.key, refusal)),
            }
            // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-4
        }
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-5
        // The gear states its types here and nowhere else, so this is where
        // they reach the registry: every type a declaration was read off, an
        // earlier major included. A type the registry refuses is not
        // declared, and is not what a value is checked against.
        let documents: Vec<(SettingKey, serde_json::Value)> = read
            .iter()
            .map(|(resolved, _)| (resolved.key.clone(), resolved.setting.content.clone()))
            .collect();
        let registered = match self.types.as_ref() {
            Some(types) => types.registration.register(&documents).await?,
            None => documents.iter().map(|_| Ok(())).collect(),
        };
        let mut live = Vec::new();
        for ((resolved, contributed), registered) in read.into_iter().zip(registered) {
            if let Err(why) = registered {
                refused.push(refusal_of(
                    &resolved.key,
                    (
                        reason::SETTING_TYPE_NOT_ADMITTED,
                        format!(
                            "the types registry does not admit `{}`: {why}",
                            resolved.key
                        ),
                    ),
                ));
                continue;
            }
            if let Some(types) = self.types.as_ref() {
                types.held.hold(&resolved.key, resolved.published);
            }
            live.push(contributed);
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-5
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-6
        let live = latest_majors(live);
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-6
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        let mut result = self
            .reconcile_set(&owner_module, live, Origin::PublishedType)
            .await?;
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
        result.errors.extend(refused);
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
    }

    // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-1
    async fn retire_declarations(
        &self,
        _ctx: &SecurityContext,
        owner_module: String,
        keys: Vec<SettingKey>,
    ) -> Result<ReconcileResult, CanonicalError> {
        // One id correlates every record this retire writes.
        let request_id = Uuid::new_v4().to_string();
        let mut result = ReconcileResult::default();
        for key in keys {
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
                Err(err) => return Err(CanonicalError::from(err)),
            }
        }
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-6
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-6
    }
    // @cpt-end:cpt-cf-settings-service-flow-module-contributions-retire:p1:inst-mc-ret-1
}

/// The declarations of the highest major on each path of one call.
///
/// A gear that ships the next major of a setting writes a new type and may
/// go on handing the old one in beside it, as what the values of that major
/// are checked against. The older major is therefore not a declaration the
/// gear still makes, and reconciling it beside its
/// successor would be refused as a regression at every start. The order of
/// the survivors is the order they were handed in.
fn latest_majors(declarations: Vec<ContributedDeclaration>) -> Vec<ContributedDeclaration> {
    let mut highest: HashMap<String, u32> = HashMap::new();
    for contributed in &declarations {
        let key = &contributed.key;
        let major = highest
            .entry(key.version_stripped_path().to_owned())
            .or_insert(0);
        *major = (*major).max(key.major());
    }
    declarations
        .into_iter()
        .filter(|contributed| {
            let key = &contributed.key;
            highest.get(key.version_stripped_path()) == Some(&key.major())
        })
        .collect()
}

#[cfg(test)]
#[path = "setting_type_calls_tests.rs"]
mod setting_type_calls_tests;
