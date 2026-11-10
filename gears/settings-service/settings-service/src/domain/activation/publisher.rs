// @cpt-dod:cpt-cf-settings-service-dod-consumer-activation-record:p1
// @cpt-dod:cpt-cf-settings-service-dod-consumer-activation-subtree:p1
//! The Activation Publisher's recording half: which subscriptions a change
//! affects, and the activation state written for them in the change's own
//! transaction.
//!
//! `record_change` runs under the key's mutation lock the Value Writer holds,
//! inside the change's transaction, after the value row and its audit record.
//! It takes no lock of its own and calls no Tenant Resolver: the subscriptions
//! that qualify, the tenant each answers for and that tenant's ancestor chain
//! for a `cascading` key, were decided under the same lock before the
//! transaction opened and arrive here.
//!
//! A state is answered for one tenant: the subscription's own, or — for a
//! subtree subscription and a change written below its tenant — the written
//! tenant. A subtree subscription so holds one state per tenant a change was
//! written at, and a later change from above that alters the value at such a
//! tenant replaces the expectation there as it would overwrite a single
//! tenant's state: those states are deleted, the later change's own state
//! standing for them.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use secrecy::SecretString;
use serde_json::Value;
use toolkit_db::secure::DBRunner;
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::canonical::{CanonicalError, ExpectedValue, canonical_json};
use super::subscriptions::ActivationRepository;
use super::{SubscriberTenant, Subscription};
use crate::domain::access::AccessRepository;
use crate::domain::declaration::{Declaration, DeclarationRepository};
use crate::domain::error::DomainError;
use crate::domain::resolution::resolver::{EffectiveOver, effective_over};
use crate::domain::resolution::{ValueResolver, scope_class};
use crate::domain::value::{StoredValue, ValueRepository};
use crate::field;

/// A subscription that qualified for a change, with the tenant its state of
/// the change is answered for and that tenant's ancestor chain for a
/// `cascading` key (empty for `global` and `local`).
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualified {
    /// The subscription, as the one read of the key's subscriptions saw it.
    pub subscription: Subscription,
    /// The tenant the state is answered for: the subscription's own, or the
    /// written tenant for a subtree subscription that covers it from above.
    pub tenant: Uuid,
    /// That tenant's root-to-self chain, for a `cascading` key.
    pub chain: Vec<Uuid>,
}

/// A tenant below a subtree subscription's own at which the key holds an
/// unsettled state of an earlier change written there, and above which this
/// change is written: where it may replace that expectation.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outstanding {
    /// The tenant the earlier states are answered for.
    pub tenant: Uuid,
    /// Its root-to-self chain.
    pub chain: Vec<Uuid>,
}

/// One activation state a change writes.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRow {
    /// The id of the subscription in the change's read set.
    pub subscription_id: Uuid,
    /// The tenant the state is answered for, a bare lowercase UUID string:
    /// the subscription's own, or the written tenant for a subtree
    /// subscription that covers it from above.
    pub tenant: String,
    /// The encoded expected value at that tenant.
    pub expected_value: String,
}

/// The activation states of one change, for the repository.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateWrite {
    /// The changed key.
    pub key: String,
    /// The id of the change's audit record.
    pub change_ref: Uuid,
    /// One row per affected subscription.
    pub rows: Vec<StateRow>,
    /// The tenants, as bare lowercase UUID strings, at which the change
    /// replaces the expectation of an earlier one written there: the key's
    /// states of subtree subscriptions of a tenant above are deleted at them.
    pub superseded: Vec<String>,
}

/// What `record_change` is told about one change, inside its transaction.
#[domain_model]
pub struct RecordedChange<'a> {
    /// The changed setting.
    pub declaration: &'a Declaration,
    /// The scope the change was written at, `X`.
    pub written: Uuid,
    /// The root tenant.
    pub root: Uuid,
    /// The row `X` held before the change, if any: the pre-image.
    pub pre_image: Option<&'a StoredValue>,
    /// The id of the change's audit record.
    pub change_ref: Uuid,
    /// The subscriptions that qualified, under the lock.
    pub qualified: &'a [Qualified],
    /// The tenants below the written one that hold an unsettled state of an
    /// earlier change written there, under the lock.
    pub outstanding: &'a [Outstanding],
    /// The plaintext of the value in force at the affected tenants after the
    /// change, for a `secret`-trait setting: the inline value, a staged one,
    /// the inherited fallback's or the default's.
    pub plaintext: Option<&'a SecretString>,
}

/// What the Value Writer's commit is handed to record a change's activation
/// state: the publisher, the subscriptions that qualified under the lock and the
/// plaintext the expected value of a secret is hashed from.
#[domain_model]
pub struct ActivationInput<'a, D, V, A, R> {
    /// The publisher to record the change with.
    pub publisher: &'a ActivationPublisher<D, V, A, R>,
    /// The subscriptions that qualified under the key's mutation lock.
    pub qualified: &'a [Qualified],
    /// The tenants below the written one that hold an unsettled state of an
    /// earlier change written there, read under the same lock.
    pub outstanding: &'a [Outstanding],
    /// The plaintext of the value in force at the affected tenants after the
    /// change, for a `secret`-trait setting.
    pub plaintext: Option<&'a SecretString>,
}

/// The publisher.
#[domain_model]
pub struct ActivationPublisher<D, V, A, R> {
    resolver: Arc<ValueResolver<D, V, A>>,
    repo: R,
}

/// The scopes a value is selected among, root to self, with the rows found
/// there.
type RowsOver = (Vec<Uuid>, HashMap<Uuid, StoredValue>);

/// An affected subscription with the value in force after the change at the
/// tenant its state is answered for.
struct Affected<'a> {
    qualified: &'a Qualified,
    value: Value,
}

/// The rows of a key over one tenant's chain, read once per tenant however
/// many subscribers answer for it.
type RowsRead = HashMap<Uuid, RowsOver>;

fn not_canonical(err: &CanonicalError) -> DomainError {
    DomainError::Validation {
        field: "value".to_owned(),
        code: field::VALUE_NOT_CANONICAL,
        message: err.to_string(),
    }
}

/// The expected value of one affected subscription: the salted hash of the
/// plaintext for a `secret`-trait setting, the canonical encoding of the value
/// in force otherwise.
fn row_of(change: &RecordedChange<'_>, affected: &Affected<'_>) -> Result<StateRow, DomainError> {
    let subscription = &affected.qualified.subscription;
    // The tenant the state is answered for, which the consumer reports for and
    // salts a secret's hash with: not the subscription's, where they differ.
    let tenant = super::tenant_text(affected.qualified.tenant);
    let expected = if change.declaration.has_secret_trait {
        let plaintext = change.plaintext.ok_or_else(|| DomainError::Internal {
            diagnostic: format!(
                "a change of secret setting `{}` reached the activation record without its plaintext",
                change.declaration.key
            ),
        })?;
        ExpectedValue::of_secret(&change.declaration.key, &tenant, plaintext)
    } else {
        ExpectedValue::of_value(&affected.value)
    }
    .map_err(|e| not_canonical(&e))?;
    // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-expected:p1:inst-ca-expected-8
    Ok(StateRow {
        subscription_id: subscription.id,
        tenant,
        expected_value: expected.into_string(),
    })
    // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-expected:p1:inst-ca-expected-8
}

/// The effective value at `tenant` before the change: the rows read after it,
/// with the written scope's row put back as the pre-image held it — removed
/// when there was none, as for a first override, in which case the value is
/// what the scope inherited.
fn before(
    change: &RecordedChange<'_>,
    tenant: Uuid,
    inspected: &[Uuid],
    rows_after: &HashMap<Uuid, StoredValue>,
) -> EffectiveOver {
    let mut rows = rows_after.clone();
    match change.pre_image {
        Some(row) => {
            rows.insert(change.written, row.clone());
        }
        None => {
            rows.remove(&change.written);
        }
    }
    effective_over(change.declaration, tenant, change.root, inspected, &rows)
}

impl<D, V, A, R> ActivationPublisher<D, V, A, R>
where
    D: DeclarationRepository,
    V: ValueRepository + Clone,
    A: AccessRepository,
    R: ActivationRepository,
{
    /// A publisher over the resolver and the repository.
    pub fn new(resolver: Arc<ValueResolver<D, V, A>>, repo: R) -> Self {
        Self { resolver, repo }
    }

    /// Record the change: keep the affected subscriptions, encode each expected
    /// value and write the `awaiting` states in the caller's transaction, and
    /// delete the states of an earlier change written below that this one
    /// replaces. Returns the pairs of subscriber and subscription tenant that
    /// now hold this change's state, for the end-of-request publish.
    ///
    /// # Errors
    /// [`DomainError`] when a read or the write fails, or a value cannot be
    /// encoded: the caller's transaction rolls back and nothing is stored.
    pub async fn record_change<C: DBRunner>(
        &self,
        tx: &C,
        change: &RecordedChange<'_>,
    ) -> Result<Vec<SubscriberTenant>, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-17
        if change.qualified.is_empty() && change.outstanding.is_empty() {
            return Ok(Vec::new());
        }
        // The rows over one tenant's chain, read once however many subscribers
        // answer for that tenant.
        let mut read = RowsRead::new();
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-18
        let affected = self.affected(tx, change, &mut read).await?;
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-18
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-36
        let superseded = self.superseded(tx, change, &mut read).await?;
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-36
        if affected.is_empty() && superseded.is_empty() {
            return Ok(Vec::new());
        }
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-19
        let rows = affected
            .iter()
            .map(|a| row_of(change, a))
            .collect::<Result<Vec<_>, _>>()?;
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-19
        self.repo
            .write_states(
                tx,
                &StateWrite {
                    key: change.declaration.key.clone(),
                    change_ref: change.change_ref,
                    rows,
                    superseded,
                },
            )
            .await
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-record:p1:inst-ca-record-17
    }

    /// Whether the change alters the effective value at `tenant`, and the
    /// value in force there after it: `None` when a nearer override shadows
    /// the change or the value is the same as before. Resolved through the
    /// transaction, bypassing the cache, over `chain`; the rows of one tenant
    /// are read once.
    async fn altered_at<C: DBRunner>(
        &self,
        tx: &C,
        change: &RecordedChange<'_>,
        tenant: Uuid,
        chain: &[Uuid],
        read: &mut RowsRead,
    ) -> Result<Option<Value>, DomainError> {
        let declaration = change.declaration;
        let (inspected, rows_after) = match read.entry(tenant) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(slot) => slot.insert(
                self.resolver
                    .rows_over(tx, declaration, tenant, change.root, chain)
                    .await?,
            ),
        };
        let (inspected, rows_after) = (&*inspected, &*rows_after);
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-2
        // A nearer override shadows the change: a valid row at a tenant of
        // the chain below the written scope — read from the store in this
        // transaction — keeps the value where it was. A row flagged for
        // review does not shadow, as the resolver skips it.
        if declaration.scope_class == scope_class::CASCADING && tenant != change.written {
            let below = chain
                .iter()
                .position(|t| *t == change.written)
                .map_or(&[][..], |at| &chain[at + 1..]);
            if below
                .iter()
                .any(|t| rows_after.get(t).is_some_and(|row| !row.needs_review))
            {
                return Ok(None);
            }
        }
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-2
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-3
        let after = effective_over(declaration, tenant, change.root, inspected, rows_after);
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-3
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-5
        if declaration.has_secret_trait {
            // The pre-image holds only a reference: every write counts.
            return Ok(Some(after.value));
        }
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-5
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-4
        let before = before(change, tenant, inspected, rows_after);
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-4
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-6
        let differs = canonical_json(&after.value).map_err(|e| not_canonical(&e))?
            != canonical_json(&before.value).map_err(|e| not_canonical(&e))?;
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-6
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-7
        // A write of an identical value alters nothing.
        Ok(differs.then_some(after.value))
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-7
    }

    /// The qualified subscriptions the change affects, each with the effective
    /// value after the change at the tenant its state is answered for.
    async fn affected<'q, C: DBRunner>(
        &self,
        tx: &C,
        change: &'q RecordedChange<'q>,
        read: &mut RowsRead,
    ) -> Result<Vec<Affected<'q>>, DomainError> {
        let mut affected = Vec::new();
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-1
        for qualified in change.qualified {
            if let Some(value) = self
                .altered_at(tx, change, qualified.tenant, &qualified.chain, read)
                .await?
            {
                affected.push(Affected { qualified, value });
            }
        }
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-1
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-9
        Ok(affected)
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-9
    }

    /// The outstanding tenants the change alters the value at, as the tables
    /// hold them: the expectation an earlier change written there left is no
    /// longer the value in force, so its states go.
    async fn superseded<C: DBRunner>(
        &self,
        tx: &C,
        change: &RecordedChange<'_>,
        read: &mut RowsRead,
    ) -> Result<Vec<String>, DomainError> {
        let mut superseded = Vec::new();
        // @cpt-begin:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-10
        for outstanding in change.outstanding {
            if self
                .altered_at(tx, change, outstanding.tenant, &outstanding.chain, read)
                .await?
                .is_some()
            {
                superseded.push(super::tenant_text(outstanding.tenant));
            }
        }
        // @cpt-end:cpt-cf-settings-service-algo-consumer-activation-affected:p1:inst-ca-affected-10
        Ok(superseded)
    }
}

#[cfg(test)]
#[path = "publisher_tests.rs"]
mod publisher_tests;
