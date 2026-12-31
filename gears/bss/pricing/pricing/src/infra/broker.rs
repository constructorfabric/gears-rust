//! The broker SDK's producer over pricing's outbox queue (D-400, D-576; Products' twin).
//!
//! `prepare_producer` asks the broker the `ClientHub` holds for everything the producer needs,
//! and changes nothing: [`super::delivery`] calls it until it succeeds, and only then hands the
//! queue over.
//!
//! @cpt-dod:cpt-cf-bss-pricing-dod-outbox-toolkit:p1
use super::{
    events::{
        ApprovalUnitDecided, PARTITIONS, PlanRevisionPublished, PricesPublished, QUEUE, SOURCE,
        TOPIC,
    },
    reference_events::{PlanReferenceLost, PriceBookEntryReferenceLost},
};
use anyhow::Context;
use bss_products_sdk::PRICING_SYSTEM_ACTOR;
use event_broker_sdk::{EventBrokerApi, GtsTypeId, OutboxRegistration, OutboxSetup, ProducerMode};
use tenant_resolver_sdk::{GetRootTenantOptions, PlatformTenantResolverApi, TenantStatus};
use toolkit::client_hub::ClientHubError;
use toolkit_db::outbox::Partitions;
use toolkit_gts::{GtsSchema, gts_id};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

/// Every pricing event type this producer declares.
const EVENT_TYPE_WILDCARD: &str = gts_id!("cf.core.events.event.v1~cf.bss.pricing.*");

/// The identity the producer presents to the broker (D-576): pricing's system actor, as a platform
/// service principal of the platform root tenant.
///
/// The broker and the shipped policy plugins refuse a caller without a tenant, and the root is the
/// one tenant above every tenant an event is about. The service subject type and the first-party
/// token scope are the ones the Settings Service presents to the broker: a policy that classifies
/// principals, or checks token scopes, would refuse the call without them. They grant nothing. Under a
/// policy that works by grants, the `produce` grants do; the shipped static and tenant-resolver
/// plugins read no such grant.
fn producer_identity(root: Uuid) -> anyhow::Result<SecurityContext> {
    SecurityContext::builder()
        .subject_id(PRICING_SYSTEM_ACTOR)
        .subject_type(crate::authz::SERVICE_SUBJECT_TYPES[0])
        .subject_tenant_id(root)
        .token_scopes(vec!["*".to_owned()])
        .build()
        .context("bss-pricing: the producer's identity could not be built")
}

/// The platform root tenant, from the platform's tenant resolver.
/// # Errors
/// No resolver, a resolver that cannot name the root, or an answer that is not an active root.
async fn root_tenant(hub: &toolkit::ClientHub) -> anyhow::Result<Uuid> {
    let root = hub
        .get::<dyn PlatformTenantResolverApi>()
        .context("bss-pricing: no tenant resolver names the producer's tenant")?
        .get_root_tenant(
            PlatformSecurityContext::outbound_marker(),
            GetRootTenantOptions::new(),
        )
        .await
        .context("bss-pricing: the platform root tenant could not be read")?
        .tenant;
    anyhow::ensure!(
        !root.id.0.is_nil() && root.parent_id.is_none() && root.status == TenantStatus::Active,
        "bss-pricing: the tenant resolver names no active root tenant"
    );
    Ok(root.id.0)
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
                .context("bss-pricing: the ClientHub holds an unusable EventBrokerApi"));
        }
    };
    let setup = OutboxSetup::builder()
        .broker(broker)
        .db(db)
        .security_context(producer_identity(root_tenant(hub).await?)?)
        .source(SOURCE)
        // No version in the agent: a stored registration compares it verbatim.
        .client_agent(SOURCE)
        .registration(OutboxRegistration::managed(ProducerMode::Monotonic, SOURCE))
        .topics([TOPIC])
        .event_type_patterns([EVENT_TYPE_WILDCARD])
        // One queue in both arms: the rows the interim arm wrote are this producer's to deliver,
        // before the ones it writes itself.
        .queue(QUEUE, Partitions::of(PARTITIONS))
        .build()
        .await?;
    for event_type in [
        PriceBookEntryReferenceLost::TYPE_ID,
        PlanReferenceLost::TYPE_ID,
        PricesPublished::TYPE_ID,
        PlanRevisionPublished::TYPE_ID,
        ApprovalUnitDecided::TYPE_ID,
    ] {
        setup
            .prepare_event_type(&GtsTypeId::new(event_type))
            .await?;
    }
    Ok(Some(setup))
}
