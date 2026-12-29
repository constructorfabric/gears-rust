//! The bodies of the gear's domain events: the `data` of each event the gear
//! publishes on [`EVENTS_TOPIC_ID`](crate::gts::EVENTS_TOPIC_ID).
//!
//! The publishing gear and a consuming gear read and write these one
//! definitions. The field names are the wire's — snake case, as each event
//! type's schema registers them.
//!
//! **No value travels.** A body names the setting, the tenant and who acted,
//! never a value, a secret or a secret reference: the topic is read by gears
//! that hold no read grant on the settings themselves, and the broker keeps
//! what it carries for its retention. A consumer that needs the value reads it
//! through the SDK under its own identity.
//!
//! **An actor is named only at its own tenant.** A value event is published
//! under the tenant written at, and a consumer may be entitled to that tenant
//! alone. So `actor` is present only when the actor acted from that tenant;
//! for anyone else — an ancestor's administrator writing below — it is absent
//! and `actor_withheld` is `true`. For `value_changed` the audit trail holds
//! the actor, and `change_set_id` finds the record there. A rejected change
//! writes no audit record, so the withheld actor of `value_change_failed` is
//! not found there: the caller has the response, and the gear's log names it.
//!
//! Delivery is the broker's — at least once, no order across events — and the
//! gear publishes best-effort after the change: a broker outage drops the
//! event, never the change. The audit trail is the authoritative record.
//! Unknown attributes are ignored on receipt, so an additive attribute of the
//! same event type is harmless to an older consumer.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The `data` of a `value_changed` event: a value was stored, reverted or
/// removed at a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueChanged {
    /// The setting key.
    pub key: String,
    /// The tenant the value was written at, a bare lowercase UUID string.
    pub tenant: String,
    /// The subject id of who changed it, when they acted from `tenant`;
    /// absent otherwise, with `actor_withheld`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// `true` when the actor acted from another tenant and is not named.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub actor_withheld: bool,
    /// The change set the write belonged to: the batch's, or the single
    /// write's own. Every event of one request carries the same id.
    pub change_set_id: Uuid,
}

/// The `data` of a `value_change_failed` event: a value change was rejected,
/// at the gate, at validation or at commit alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueChangeFailed {
    /// The setting key the change named.
    pub key: String,
    /// The tenant the change was requested at — or the caller's own, when the
    /// refusal came before the target was resolved — a bare lowercase UUID
    /// string.
    pub tenant: String,
    /// The subject id of who tried, when they acted from `tenant`; absent
    /// otherwise, with `actor_withheld`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// `true` when the actor acted from another tenant and is not named.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub actor_withheld: bool,
    /// Why, as a stable code and never the refusal's text: `validation:` with
    /// the request's top-level field and the rule's code
    /// (`validation:value:value_schema`), or the kind of the refusal —
    /// `precondition_required`, `precondition_failed`, `conflict`,
    /// `not_authorized`, `retired`, `step_up_required`, `not_found`,
    /// `unavailable`, `internal`. A code this list does not name is to be
    /// read as a refusal of an unknown kind.
    pub reason: String,
    /// The change set the attempt belonged to: every event of one request
    /// carries the same id, so the events that arrive can be grouped by it.
    /// Delivery is best-effort, so they may not be the request's whole outcome.
    pub change_set_id: Uuid,
}

/// The `data` of the four declaration events: `declaration_registered`,
/// `declaration_updated`, `declaration_retired` and `declaration_reactivated`.
/// The event type says what happened; a declaration is platform-wide and sits
/// at no tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarationChanged {
    /// The setting key.
    pub key: String,
    /// Who acted: the owning gear's module name for a contributed declaration's
    /// reconcile, the administrator's subject id for an administrative retire
    /// or revive.
    pub actor: String,
}

/// The `data` of a `secret_used` event: a secret's plaintext was resolved
/// through the machine-only reader path. The value stays masked: the event
/// names which secret, where and for whom, never the secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretUsed {
    /// The setting key.
    pub key: String,
    /// The tenant the plaintext was resolved for, a bare lowercase UUID string.
    pub tenant: String,
    /// The subject id of the service that resolved it.
    pub resolving_service: String,
    /// The `request_id` of the `secret_use` audit record written for the
    /// resolution: the record carries the same value. It is not the record's
    /// own id.
    pub request_id: String,
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod events_tests;
