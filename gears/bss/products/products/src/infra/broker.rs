//! Typed registry events, broker binding and the transactional outbox sink.
//! @cpt-dod:cpt-cf-bss-products-dod-sku-changed-payload:p1
use crate::infra::events::{BrokerEvent, PARTITIONS, QUEUE_NAME};
use anyhow::Context;
use arc_swap::ArcSwap;
use event_broker_sdk::{
    EventBrokerApi, GtsTypeId, OutboxProducer, OutboxRegistration, OutboxSetup, ProducerMode,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::Arc;
use tenant_resolver_sdk::{GetRootTenantOptions, PlatformTenantResolverApi, TenantStatus};
use toolkit::client_hub::ClientHubError;
use toolkit_db::outbox::{Outbox, Partitions};
use toolkit_gts::{GtsSchema, gts_id};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

pub const TOPIC: &str = gts_id!("cf.core.events.topic.v1~cf.bss.products.catalog.v1");
/// Every products event type this producer declares.
const EVENT_TYPE_WILDCARD: &str = gts_id!("cf.core.events.event.v1~cf.bss.products.*");
pub const SOURCE: &str = "bss-products";
pub const SKU_SUBJECT_TYPE: &str = gts_id!("cf.bss.products.sku.v1~");

/// Approval-unit event subject; SKU events retain the existing subject type.
pub const APPROVAL_UNIT_SUBJECT_TYPE: &str = gts_id!("cf.bss.products.approval_unit.v1~");

/// A SKU was published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkuPublished {
    pub tenant_id: Uuid,
    pub sku_id: Uuid,
    pub published_version: i64,
    pub actor_ref: Uuid,
}
impl toolkit_gts::GtsSchema for SkuPublished {
    const TYPE_ID: &'static str =
        gts_id!("cf.core.events.event.v1~cf.bss.products.sku_published.v1~");
    // The registered type's `data_schema` is the contract; the producer validates against it.
    fn gts_schema_with_refs() -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
}
impl BrokerEvent for SkuPublished {
    fn subject(&self) -> Cow<'_, str> {
        Cow::Owned(self.sku_id.to_string())
    }
    fn tenant_id(&self) -> Option<Uuid> {
        Some(self.tenant_id)
    }
    fn trace_parent(&self) -> Option<Cow<'_, str>> {
        crate::infra::events::traceparent().map(Cow::Owned)
    }
}

/// Approved business content took effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkuChanged {
    pub tenant_id: Uuid,
    pub sku_id: Uuid,
    pub changed: Vec<String>,
    #[serde(with = "crate::infra::serde_date")]
    pub effective_from: time::Date,
    pub published_version: i64,
    pub actor_ref: Uuid,
}
impl toolkit_gts::GtsSchema for SkuChanged {
    const TYPE_ID: &'static str =
        gts_id!("cf.core.events.event.v1~cf.bss.products.sku_changed.v1~");
    // The registered type's `data_schema` is the contract; the producer validates against it.
    fn gts_schema_with_refs() -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
}
impl BrokerEvent for SkuChanged {
    fn subject(&self) -> Cow<'_, str> {
        Cow::Owned(self.sku_id.to_string())
    }
    fn tenant_id(&self) -> Option<Uuid> {
        Some(self.tenant_id)
    }
    fn trace_parent(&self) -> Option<Cow<'_, str>> {
        crate::infra::events::traceparent().map(Cow::Owned)
    }
}

/// A SKU completed retirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkuRetired {
    pub tenant_id: Uuid,
    pub sku_id: Uuid,
    pub actor_ref: Uuid,
}
impl toolkit_gts::GtsSchema for SkuRetired {
    const TYPE_ID: &'static str =
        gts_id!("cf.core.events.event.v1~cf.bss.products.sku_retired.v1~");
    // The registered type's `data_schema` is the contract; the producer validates against it.
    fn gts_schema_with_refs() -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
}
impl BrokerEvent for SkuRetired {
    fn subject(&self) -> Cow<'_, str> {
        Cow::Owned(self.sku_id.to_string())
    }
    fn tenant_id(&self) -> Option<Uuid> {
        Some(self.tenant_id)
    }
    fn trace_parent(&self) -> Option<Cow<'_, str>> {
        crate::infra::events::traceparent().map(Cow::Owned)
    }
}

/// A terminal decision, including withdrawal or quorum-zero approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApprovalUnitDecided {
    pub tenant_id: Uuid,
    pub unit_id: Uuid,
    pub kind: String,
    pub state: String,
    pub generation: i32,
    pub actors: Vec<Uuid>,
}
impl toolkit_gts::GtsSchema for ApprovalUnitDecided {
    const TYPE_ID: &'static str =
        gts_id!("cf.core.events.event.v1~cf.bss.products.approval_unit_decided.v1~");
    // The registered type's `data_schema` is the contract; the producer validates against it.
    fn gts_schema_with_refs() -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
}
impl BrokerEvent for ApprovalUnitDecided {
    fn subject(&self) -> Cow<'_, str> {
        Cow::Owned(self.unit_id.to_string())
    }
    fn tenant_id(&self) -> Option<Uuid> {
        Some(self.tenant_id)
    }
    fn trace_parent(&self) -> Option<Cow<'_, str>> {
        crate::infra::events::traceparent().map(Cow::Owned)
    }
}

/// An operator released a reservation; its owner must reconcile the referenced object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReferenceForceReleased {
    pub tenant_id: Uuid,
    pub sku_id: Uuid,
    pub reference_id: Uuid,
    pub owner: String,
    pub kind: String,
    pub ref_id: Uuid,
    pub actor_ref: Uuid,
    pub reason: String,
}
impl toolkit_gts::GtsSchema for ReferenceForceReleased {
    const TYPE_ID: &'static str =
        gts_id!("cf.core.events.event.v1~cf.bss.products.reference_force_released.v1~");
    // The registered type's `data_schema` is the contract; the producer validates against it.
    fn gts_schema_with_refs() -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
}
impl BrokerEvent for ReferenceForceReleased {
    fn subject(&self) -> Cow<'_, str> {
        Cow::Owned(self.sku_id.to_string())
    }
    fn tenant_id(&self) -> Option<Uuid> {
        Some(self.tenant_id)
    }
    fn trace_parent(&self) -> Option<Cow<'_, str>> {
        crate::infra::events::traceparent().map(Cow::Owned)
    }
}

/// The identity the producer presents to the broker (P-D-288): this gear's own fixed subject, as a
/// platform service principal of the platform root tenant.
///
/// The broker and the shipped policy plugins refuse a caller without a tenant, and the root is the
/// one tenant above every tenant an event is about. The service subject type and the first-party
/// token scope are the ones the Settings Service presents to the broker: a policy that classifies
/// principals, or checks token scopes, would refuse the call without them. They grant nothing. Under a
/// policy that works by grants, the `produce` grants do; the shipped static and tenant-resolver
/// plugins read no such grant.
/// # Errors
/// A context the builder refuses.
fn producer_identity(root: Uuid) -> anyhow::Result<SecurityContext> {
    /// Hand-picked, version nibble `0`. `62 73 73 70` is `bssp`.
    const PRODUCER_ACTOR: Uuid = uuid::uuid!("00000000-0000-0f01-0000-627373702d70");
    SecurityContext::builder()
        .subject_id(PRODUCER_ACTOR)
        .subject_type(crate::authz::SERVICE_SUBJECT_TYPES[0])
        .subject_tenant_id(root)
        .token_scopes(vec!["*".to_owned()])
        .build()
        .context("bss-products: the producer's identity could not be built")
}

/// The platform root tenant, from the platform's tenant resolver.
/// # Errors
/// No resolver, a resolver that cannot name the root, or an answer that is not an active root.
async fn root_tenant(hub: &toolkit::ClientHub) -> anyhow::Result<Uuid> {
    let root = hub
        .get::<dyn PlatformTenantResolverApi>()
        .context("bss-products: no tenant resolver names the producer's tenant")?
        .get_root_tenant(
            PlatformSecurityContext::outbound_marker(),
            GetRootTenantOptions::new(),
        )
        .await
        .context("bss-products: the platform root tenant could not be read")?
        .tenant;
    anyhow::ensure!(
        !root.id.0.is_nil() && root.parent_id.is_none() && root.status == TenantStatus::Active,
        "bss-products: the tenant resolver names no active root tenant"
    );
    Ok(root.id.0)
}

/// The outbox partition the interim arm gives a tenant's events: the one the broker SDK's producer
/// gives them, by the same hash of the topic and the partition key. A tenant's events drain in
/// order only while they share one partition, so the two arms must agree. The SDK keeps its rule to
/// itself, and `both_arms_place_a_tenant_in_one_partition` compares the two.
///
/// Every products event type keeps the broker's default key, the event's tenant
/// ([`crate::gts::events`]).
pub(crate) fn outbox_partition(tenant: Uuid, partitions: u32) -> u32 {
    let placement = format!("{TOPIC}:{tenant}");
    (toolkit_stable_hash::murmur3_x86_32(placement.as_bytes(), 0) & 0x7FFF_FFFF) % partitions.max(1)
}

/// How one event is written, inside the transaction of the act it reports. Both arms write the
/// broker SDK's producer-outbox envelope to the same queue and the same partition, so the SDK's
/// processor drains the rows of both, in order.
pub(crate) enum SinkArm {
    /// The broker SDK's producer: it checks the payload against the registered schema and marks
    /// the row for the broker's deduplication.
    Broker(Box<OutboxProducer>),
    /// The envelope this gear writes itself while no producer is bound: the SDK builds one only
    /// with the schemas a broker answers.
    Interim(Arc<Outbox>),
}

/// Where the gear's events are enqueued. It starts on the interim arm and moves to the broker's
/// once, when [`crate::infra::delivery::Delivery`] binds the producer; clones share it. A
/// transaction keeps the arm it began with ([`crate::infra::events::TxOutbox`]).
#[derive(Clone)]
pub struct EventSink(Arc<ArcSwap<SinkArm>>);

impl EventSink {
    /// A sink on the interim arm, over a started outbox that serves the gear's queue.
    #[must_use]
    pub fn interim(outbox: Arc<Outbox>) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(SinkArm::Interim(outbox))))
    }
    /// The arm a transaction that begins now writes through.
    pub(crate) fn arm(&self) -> Arc<SinkArm> {
        self.0.load_full()
    }
    /// Move to the broker's arm.
    pub(crate) fn bind(&self, producer: OutboxProducer) {
        self.0.store(Arc::new(SinkArm::Broker(Box::new(producer))));
    }
    /// Whether the broker SDK's producer is bound.
    #[must_use]
    pub fn is_bound(&self) -> bool {
        matches!(&**self.0.load(), SinkArm::Broker(_))
    }
}

/// Prepare the broker SDK's producer over the gear's queue, or `None` while the `ClientHub` holds
/// no broker. Nothing is started and nothing is written: a refusal here leaves the gear as it was.
///
/// Every schema is resolved here, before a business transaction enqueues an event and before the
/// SDK's processor takes a waiting row: the processor moves a row that the broker refuses to the
/// dead letters, and a broker that does not know the topic or a type yet would refuse every row.
/// # Errors
/// An `EventBrokerApi` registration that cannot be read, a root tenant that cannot be named, and a
/// broker that refuses the producer or lacks one of its event types.
pub(crate) async fn prepare_producer(
    hub: &toolkit::ClientHub,
    db: toolkit_db::Db,
) -> anyhow::Result<Option<OutboxSetup>> {
    let broker = match hub.get::<dyn EventBrokerApi>() {
        Ok(broker) => broker,
        Err(ClientHubError::NotFound { .. }) => return Ok(None),
        // A registration that is there but wrong is an operator's mistake, not a deployment
        // without a broker.
        Err(other) => {
            return Err(anyhow::Error::new(other)
                .context("bss-products: the ClientHub holds an unusable EventBrokerApi"));
        }
    };
    let setup = OutboxSetup::builder()
        .broker(broker)
        .db(db)
        .security_context(producer_identity(root_tenant(hub).await?)?)
        .source(SOURCE)
        // **No version here.** `ProducerRegistration::validate_matches`
        // compares the stored `client_agent` against the supplied one and
        // returns `InvalidProducerOptions` on any difference at build
        // time, before any producer id is registered or replaced, so
        // neither recovery path is an escape. A version in this string would make an ordinary
        // `version = "0.1.0"` in the manifest an unbindable producer against
        // an existing registration row, recoverable only by hand-editing
        // the SDK's table. The crate is at `0.0.0` today, so the version
        // carries no diagnostic value either.
        .client_agent(SOURCE)
        // **Monotonic, not chained**: the managed monotonic mode of P-D-47
        // (backup `3a38f0b28`). The toolkit outbox's `seq` is the durable local
        // sequence the chain's `meta.sequence` is built from, write-only, for
        // ingest-side dedup.
        .registration(OutboxRegistration::managed(ProducerMode::Monotonic, SOURCE))
        .topics([TOPIC])
        .event_type_patterns([EVENT_TYPE_WILDCARD])
        // One queue in both arms: the rows the interim arm wrote are this producer's to deliver,
        // before the ones it writes itself.
        .queue(QUEUE_NAME, Partitions::of(PARTITIONS))
        .build()
        .await?;
    for event_type in [
        SkuPublished::TYPE_ID,
        SkuChanged::TYPE_ID,
        SkuRetired::TYPE_ID,
        ApprovalUnitDecided::TYPE_ID,
        ReferenceForceReleased::TYPE_ID,
    ] {
        setup
            .prepare_event_type(&GtsTypeId::new(event_type))
            .await?;
    }
    Ok(Some(setup))
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod broker_tests;
#[cfg(test)]
#[path = "broker_wake_tests.rs"]
mod broker_wake_tests;
