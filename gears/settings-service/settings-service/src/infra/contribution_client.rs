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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::SettingsContributionClient;
use settings_service_sdk::models::{ContributedDeclaration, ContributionError, ReconcileResult};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::{DBProvider, DbError};
use toolkit_security::SecurityContext;

use crate::domain::category::CategoryRepository;
use crate::domain::contribution::published::declaration_of;
use crate::domain::contribution::{
    ContributionService, CredentialChecks, ItemError, Outcome, reason,
};
use crate::domain::declaration::DeclarationRepository;
use uuid::Uuid;

use crate::audit::AuditSink;
use crate::domain::error::DomainError;
use crate::domain::ports::{ChangePublisher, ValueEvent};
use crate::domain::resolution::EffectiveCache;
use crate::domain::value::ValueRepository;
use crate::infra::setting_type_registration::SettingTypeRegistration;
use crate::infra::setting_types::{SettingTypes, resolve_owned, stated_keys};
use crate::infra::type_validator::PublishedType;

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

/// What a setting declared by its type came to its reconcile with.
struct HandedIn {
    /// The type, held for the value check once the declaration stands.
    published: PublishedType,
    /// The verdicts on the credentials a next major would carry, read
    /// before the type was registered.
    read_before: Option<CredentialChecks>,
}

/// The types of one call, staged for its reconcile and dropped with it.
struct Staged<'a>(&'a SettingTypes);

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        self.0.unstage_all();
    }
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

fn refusal_of(key: &SettingKey, refusal: Refusal) -> ContributionError {
    refusal_under(key.as_str(), refusal)
}

/// A refusal reported under `named`: the `$id` of a document as its caller
/// wrote it.
fn refusal_under(named: &str, (code, message): Refusal) -> ContributionError {
    ContributionError {
        key: named.to_owned(),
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
    /// `read_before` is those verdicts when the call has read them already.
    async fn reconcile_in_transaction(
        &self,
        owner_module: &str,
        request_id: &str,
        contributed: &ContributedDeclaration,
        origin: Origin,
        read_before: Option<CredentialChecks>,
    ) -> Result<Result<Outcome, Refusal>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        let checks = if let Some(checks) = read_before {
            // Read for this call already, before its types were registered:
            // a credential is not read, and its use not recorded, twice.
            checks
        } else {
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
        read_before: Option<CredentialChecks>,
    ) -> Result<Result<Outcome, Refusal>, DomainError> {
        let mut outcome = self
            .reconcile_in_transaction(owner_module, request_id, contributed, origin, read_before)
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
                .reconcile_in_transaction(owner_module, request_id, contributed, origin, None)
                .await;
        }
        // @cpt-end:cpt-cf-settings-service-algo-module-contributions-upgrade:p1:inst-mc-up-3
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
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
                .reconcile_in_transaction(owner_module, request_id, contributed, origin, None)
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
        outcome
    }

    /// Check the values of `key` against `published` from now on. What an
    /// earlier read resolved of the key — its traits among it — is dropped
    /// with the type it was read from, whatever became of the declaration.
    fn hold(&self, key: &SettingKey, published: PublishedType) {
        if let Some(types) = self.types.as_ref()
            && types.held.hold(key, published)
        {
            self.cache.invalidate_key(key.as_str());
        }
    }

    /// What the reconcile of the setting types of one call would refuse,
    /// asked without writing: the reconcile itself, of each in the order they
    /// were handed in and in one transaction that is rolled back. Each
    /// refusal is given under the key of its declaration.
    ///
    /// Asked before a type is registered, so that a document whose
    /// declaration is refused does not reach the registry. One transaction
    /// for the call, because a declaration may be refused for what an
    /// earlier one of the same call makes: two types that file one leaf name
    /// in one category. `read_before` holds the verdicts on the credentials
    /// each would carry.
    ///
    /// What only a second run settles, a credential set or a predecessor
    /// retired meanwhile, is left to the reconcile. A write the store
    /// refuses on a unique key or name ends the transaction, so the asking
    /// starts again; the declaration that meets it a second time is refused
    /// as `name_taken`, as the reconcile would refuse it, and the others are
    /// asked without it.
    async fn would_refuse(
        &self,
        owner_module: &str,
        request_id: &str,
        asked: &[ContributedDeclaration],
        read_before: &HashMap<String, CredentialChecks>,
    ) -> Result<HashMap<String, Refusal>, DomainError> {
        /// How far one asking came.
        #[derive(Default)]
        struct Asking {
            refused: HashMap<String, Refusal>,
            /// The declaration being asked when the transaction ended.
            at: Option<String>,
            through: bool,
        }
        let mut name_taken: HashMap<String, Refusal> = HashMap::new();
        let mut met_once: HashSet<String> = HashSet::new();
        loop {
            let service = Arc::clone(&self.service);
            let owner = owner_module.to_owned();
            let rid = request_id.to_owned();
            let items: Vec<(ContributedDeclaration, CredentialChecks)> = asked
                .iter()
                .filter(|contributed| !name_taken.contains_key(contributed.key.as_str()))
                .map(|contributed| {
                    let checks = read_before
                        .get(contributed.key.as_str())
                        .cloned()
                        .unwrap_or_default();
                    (contributed.clone(), checks)
                })
                .collect();
            let asking = Arc::new(Mutex::new(Asking::default()));
            let told = Arc::clone(&asking);
            let ended: Result<(), DomainError> = self
                .db
                .db()
                .transaction_ref_mapped(move |tx| {
                    Box::pin(async move {
                        for (contributed, checks) in &items {
                            let key = contributed.key.to_string();
                            told.lock().unwrap_or_else(PoisonError::into_inner).at =
                                Some(key.clone());
                            match service
                                .reconcile_published(tx, &owner, &rid, contributed, checks)
                                .await
                            {
                                Ok(_) => {}
                                // Nothing was written, and a second run
                                // settles it: the reconcile's to say.
                                Err(ItemError::Refused { code, .. })
                                    if [reason::CREDENTIALS_CHANGED, reason::PATH_CHANGED]
                                        .contains(&code) => {}
                                Err(ItemError::Refused { code, message }) => {
                                    told.lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .refused
                                        .insert(key, (code, message));
                                }
                                Err(ItemError::Failed(err)) => return Err(err),
                            }
                        }
                        told.lock().unwrap_or_else(PoisonError::into_inner).through = true;
                        // An error is what rolls the transaction back.
                        Err(DomainError::Internal {
                            diagnostic: "a reconcile asked without writing".to_owned(),
                        })
                    })
                })
                .await;
            let mut asking = asking.lock().unwrap_or_else(PoisonError::into_inner);
            if asking.through {
                let mut refused = std::mem::take(&mut asking.refused);
                refused.extend(name_taken);
                return Ok(refused);
            }
            match (ended, asking.at.take()) {
                (Err(DomainError::Conflict { detail }), Some(key)) => {
                    // Most often the row another replica committed between
                    // this one's reads and its write, which the next asking
                    // finds. A second time, something else holds a name
                    // this setting needs.
                    if !met_once.insert(key.clone()) {
                        let message = format!("`{key}` is not declared: {detail}");
                        name_taken.insert(key, (reason::NAME_TAKEN, message));
                    }
                }
                (Err(err), _) => return Err(err),
                (Ok(()), _) => {
                    return Err(DomainError::Internal {
                        diagnostic: "a reconcile asked without writing was committed".to_owned(),
                    });
                }
            }
        }
    }

    /// Reconcile the declarations of one call, each in its own transaction.
    ///
    /// `handed_in` is the type each setting declared by its type came with:
    /// held for the value check as its declaration is reconciled, and the
    /// verdicts on the credentials it would carry, where the call has read
    /// them. `request_id` correlates every record the call writes; there is
    /// no HTTP request to take one from.
    async fn reconcile_set(
        &self,
        owner_module: &str,
        request_id: &str,
        declarations: Vec<ContributedDeclaration>,
        origin: Origin,
        mut handed_in: HashMap<String, HandedIn>,
    ) -> Result<ReconcileResult, CanonicalError> {
        let mut result = ReconcileResult::default();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-register:p1:inst-mc-reg-2
        for contributed in declarations {
            let key = contributed.key.clone();
            let (published, read_before) = match handed_in.remove(key.as_str()) {
                Some(handed_in) => (Some(handed_in.published), handed_in.read_before),
                None => (None, None),
            };
            let outcome = self
                .reconcile_item(owner_module, request_id, &contributed, origin, read_before)
                .await;
            // A changed declaration changes what every scope resolves to —
            // its default, its traits, its very existence — so the key is
            // evicted whole and re-resolves lazily.
            if matches!(&outcome, Ok(Ok(o)) if *o != Outcome::Unchanged) {
                self.cache.invalidate_key(key.as_str());
            }
            // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
            // The type a setting was handed in with is what its values are
            // checked against once its declaration stands, and not before: a
            // refused declaration leaves the type held until now, or none.
            if outcome.as_ref().is_ok_and(Result::is_ok)
                && let Some(published) = published
            {
                self.hold(&key, published);
            }
            // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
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
        self.reconcile_set(
            &owner_module,
            &Uuid::new_v4().to_string(),
            declarations,
            Origin::Call,
            HashMap::new(),
        )
        .await
    }

    // @cpt-dod:cpt-cf-settings-service-dod-module-contributions-published:p1
    async fn register_settings(
        &self,
        _ctx: &SecurityContext,
        owner_module: String,
        types: Vec<serde_json::Value>,
    ) -> Result<ReconcileResult, CanonicalError> {
        // One call at a time: the types of a call are staged for its
        // reconcile, and two calls that state the same key must not
        // interleave there.
        let _one_call = self.registering.lock().await;
        let mut refused = Vec::new();
        // The keys of the documents that make no declaration, and of those
        // the registry admitted.
        let mut not_declared: HashSet<String> = HashSet::new();
        let mut registered_keys: HashSet<String> = HashSet::new();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
        // A key another module declared is refused before its document is
        // read: that module's type stays the one the registry holds and its
        // values are checked against, and the document refused is not among
        // the types the others of the call are resolved over.
        let mut foreign = BTreeSet::new();
        for key in stated_keys(&types) {
            let conn = self.db.conn().map_err(DomainError::from)?;
            if self
                .service
                .owned_by_another(&conn, &owner_module, &key)
                .await?
            {
                foreign.insert(key.to_string());
            }
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-3
        let mut read = Vec::new();
        for document in resolve_owned(&types, &foreign) {
            let resolved = match document {
                Ok(resolved) => resolved,
                Err(unread) => {
                    refused.push(refusal_under(&unread.named, unread.refusal));
                    continue;
                }
            };
            // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-4
            match declaration_of(resolved.key.clone(), &resolved.setting) {
                Ok(contributed) => read.push((resolved, contributed)),
                Err(refusal) => {
                    not_declared.insert(resolved.key.to_string());
                    refused.push(refusal_under(&resolved.supplied, refusal));
                }
            }
            // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-4
        }
        // What the caller named each document by: a refusal is reported
        // under the `$id` as it was written.
        let supplied: HashMap<String, String> = read
            .iter()
            .map(|(resolved, _)| (resolved.key.to_string(), resolved.supplied.clone()))
            .collect();
        let request_id = Uuid::new_v4().to_string();
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-5
        // Each type is staged for the reconcile of this call, which checks a
        // default and the stored values against it. No value write reads a
        // staged type.
        let _staged = self.types.as_ref().map(|types| {
            for (resolved, _) in &read {
                types.held.stage(&resolved.key, resolved.published.clone());
            }
            Staged(&types.held)
        });
        // The highest major of each path is the declaration the call makes
        // there, chosen once among the documents a declaration was read
        // off. One refused from here on is not replaced by a lower major.
        let chosen: HashSet<String> = latest_majors(
            read.iter()
                .map(|(_, contributed)| contributed.clone())
                .collect(),
        )
        .into_iter()
        .map(|contributed| contributed.key.to_string())
        .collect();
        // What the reconcile would refuse is refused here, with nothing
        // written and before the registry is asked: a document that makes
        // no declaration is not registered. An earlier major, which is not
        // reconciled beside its successor, is asked of what the reconcile
        // checks without a row.
        let mut unfit: HashMap<String, Refusal> = HashMap::new();
        let mut read_before: HashMap<String, CredentialChecks> = HashMap::new();
        for (resolved, contributed) in &read {
            let conn = self.db.conn().map_err(DomainError::from)?;
            let asked = if chosen.contains(resolved.key.as_str()) {
                // The credentials a next major would carry are read now, on
                // a connection outside any transaction: a store that cannot
                // answer refuses the upgrade before its type is registered.
                self.service
                    .credentials_of_published(&conn, &owner_module, &request_id, contributed)
                    .await
                    .map(|checks| {
                        read_before.insert(resolved.key.to_string(), checks);
                    })
            } else {
                self.service
                    .vet_earlier_major(&conn, &owner_module, contributed)
                    .await
            };
            match asked {
                Ok(()) => {}
                Err(ItemError::Refused { code, message }) => {
                    unfit.insert(resolved.key.to_string(), (code, message));
                }
                Err(ItemError::Failed(err)) => return Err(err.into()),
            }
        }
        // The chosen declarations are asked of the reconcile itself, one
        // after another in one transaction that is rolled back.
        let asked: Vec<ContributedDeclaration> = read
            .iter()
            .filter(|(resolved, _)| {
                chosen.contains(resolved.key.as_str()) && !unfit.contains_key(resolved.key.as_str())
            })
            .map(|(_, contributed)| contributed.clone())
            .collect();
        unfit.extend(
            self.would_refuse(&owner_module, &request_id, &asked, &read_before)
                .await?,
        );
        let mut pending = Vec::new();
        for (resolved, contributed) in read {
            match unfit.remove(resolved.key.as_str()) {
                None => pending.push((resolved, contributed)),
                Some(refusal) => {
                    not_declared.insert(resolved.key.to_string());
                    refused.push(refusal_under(&resolved.supplied, refusal));
                }
            }
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-5
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-6
        // The gear states its types here and nowhere else, so this is where
        // they reach the registry: every type a declaration was read off, an
        // earlier major included. A type the registry refuses is not
        // declared, and is not what a value is checked against.
        //
        // A type that refers to another of the call was resolved over that
        // one as it was handed in, and the registry resolves it over the one
        // it holds. So it is registered after the type it refers to, and not
        // at all when that one is refused here or by the registry: the two
        // would read one type as two schemas.
        let mut admitted = Vec::new();
        while !pending.is_empty() {
            let mut ready = Vec::new();
            let mut waiting = Vec::new();
            for (resolved, contributed) in pending {
                if let Some(other) = resolved
                    .refers_to
                    .iter()
                    .find(|other| not_declared.contains(*other))
                {
                    not_declared.insert(resolved.key.to_string());
                    refused.push(refusal_under(
                        &resolved.supplied,
                        (
                            reason::SETTING_TYPE_INVALID,
                            format!(
                                "`{}` refers to `{other}`, which this call does not declare",
                                resolved.key
                            ),
                        ),
                    ));
                } else if resolved
                    .refers_to
                    .iter()
                    .all(|other| registered_keys.contains(other))
                {
                    ready.push((resolved, contributed));
                } else {
                    waiting.push((resolved, contributed));
                }
            }
            if ready.is_empty() {
                // Types that refer to one another in a ring: none comes
                // first, so they go together.
                ready = std::mem::take(&mut waiting);
            }
            let documents: Vec<(SettingKey, serde_json::Value)> = ready
                .iter()
                .map(|(resolved, _)| (resolved.key.clone(), resolved.setting.content.clone()))
                .collect();
            let registered = match self.types.as_ref() {
                Some(types) => types.registration.register(&documents).await?,
                None => documents.iter().map(|_| Ok(())).collect(),
            };
            for ((resolved, contributed), registered) in ready.into_iter().zip(registered) {
                match registered {
                    Ok(()) => {
                        registered_keys.insert(resolved.key.to_string());
                        admitted.push((resolved, contributed));
                    }
                    Err(why) => {
                        not_declared.insert(resolved.key.to_string());
                        refused.push(refusal_under(
                            &resolved.supplied,
                            (
                                reason::SETTING_TYPE_NOT_ADMITTED,
                                format!(
                                    "the types registry does not admit `{}`: {why}",
                                    resolved.key
                                ),
                            ),
                        ));
                    }
                }
            }
            pending = waiting;
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-6
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        let mut live = Vec::new();
        let mut handed_in = HashMap::new();
        for (resolved, contributed) in admitted {
            if chosen.contains(resolved.key.as_str()) {
                handed_in.insert(
                    resolved.key.to_string(),
                    HandedIn {
                        published: resolved.published,
                        read_before: read_before.remove(resolved.key.as_str()),
                    },
                );
                live.push(contributed);
            } else {
                // An earlier major is not reconciled: its declaration is the
                // one an earlier call made, and the type it was vetted
                // against above is what its values are checked against.
                self.hold(&resolved.key, resolved.published);
            }
        }
        let mut result = self
            .reconcile_set(
                &owner_module,
                &request_id,
                live,
                Origin::PublishedType,
                handed_in,
            )
            .await?;
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-9
        for error in &mut result.errors {
            if let Some(supplied) = supplied.get(&error.key) {
                error.key.clone_from(supplied);
            }
        }
        result.errors.extend(refused);
        Ok(result)
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-9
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
