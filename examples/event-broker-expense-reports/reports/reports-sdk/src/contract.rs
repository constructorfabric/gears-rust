//! THE CONTRACT. Read this file first.
//!
//! One topic carries the expense-report events of every tenant. Tenants are kept
//! apart by each event's `subject_tenant` and by the broker's authorization
//! policy, which it applies on every publish and every read; the topic itself is
//! not split per tenant.
//!
//! Events carry only facts that never change: identifiers and what the user
//! submitted. State that changes (a report's totals, its status, how many reports
//! a tenant has) is never in an event; a consumer reads it from the reports
//! service's REST API by the ids the event carries.
//!
//! Each declaration below is written out in full. The topic id repeats in all four
//! on purpose: a reader copies one declaration at a time.

use event_broker_sdk::gts::{EventV1, EventV1Traits, TopicV1};
use toolkit_gts::gts_id;
use toolkit_gts::local::{gts_instance, gts_type_schema};
use uuid::Uuid;

// The topic every expense-report event is published to. How many partitions it
// has is broker configuration, not part of the topic. `retention: None` keeps
// events for the broker's configured default.
gts_instance! {
    TopicV1 {
        id: gts_id!("cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"),
        description: "Expense report processing, every tenant".to_owned(),
        retention: None,
    }
}

/// A user asks for an expense report. The user who submits it owns it; the
/// report workers read it.
///
/// Partitioned by the event's `/id`, so one tenant's requests spread over every
/// partition. The default `/subject_tenant` would put a whole tenant on one
/// partition, and two worker replicas could not share its load.
///
/// The broker checks `data` against this schema at publish
/// (`event-broker/src/domain/specification.rs`, `check_against_schema`), so an
/// amount outside 1..=1,000,000 cents is refused before any worker sees it.
#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"),
    description = "A user submitted travel and meal amounts for an expense report.",
    properties = "travel_cents,meals_cents",
    traits = EventV1Traits::builder()
        .with_topic(gts_id!("cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"))
        .with_allowed_subject_types([gts_id!("fabrikam.finance.reports.report.v1~")])
        .with_partition_key("/id")
        .build(),
)]
pub struct ReportRequestedV1 {
    #[schemars(range(min = 1, max = 1_000_000))]
    pub travel_cents: u32,
    #[schemars(range(min = 1, max = 1_000_000))]
    pub meals_cents: u32,
}
pub type ReportRequested = EventV1<ReportRequestedV1>;

/// A user's expense report is ready. It carries the report's id and nothing
/// else; the report itself is read from the reports service.
#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"),
    description = "A user's expense report is ready to read.",
    properties = "report_id",
    traits = EventV1Traits::builder()
        .with_topic(gts_id!("cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"))
        .with_allowed_subject_types([gts_id!("fabrikam.finance.reports.report.v1~")])
        .build(),
)]
pub struct ReportReadyV1 {
    pub report_id: Uuid,
}
pub type ReportReady = EventV1<ReportReadyV1>;

/// An expense report was completed in the tenant. It has no owner, so every user
/// of the tenant reads it, and data with no fields (`{}`): the tenant's report
/// count is read from the reports service.
#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"),
    description = "An expense report was completed in the tenant.",
    properties = "",
    traits = EventV1Traits::builder()
        .with_topic(gts_id!("cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"))
        .with_allowed_subject_types([gts_id!("fabrikam.finance.reports.activity.v1~")])
        .build(),
)]
pub struct ReportCompletedV1;
pub type ReportCompleted = EventV1<ReportCompletedV1>;
