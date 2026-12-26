// TODO: DE0301 - the domain layer uses toolkit_db::DbError, DBRunner and DBProvider,
// like the other gears on this template; remove with the platform-wide refactor.
#![allow(unknown_lints, reason = "dylint lint names are unknown to rustc")]
#![allow(
    de0301_no_infra_in_domain,
    reason = "domain uses toolkit_db types like the other gears on this template until the platform-wide refactor"
)]

/// The database provider every domain service is built on.
pub(crate) type DbProvider = toolkit_db::legacy::DBProvider<toolkit_db::DbError>;

pub mod admin_facts;
pub mod admission;
pub mod deletion;
pub mod erasure;
pub mod error;
pub mod local_client;
pub mod model_client;
pub mod one_step;
pub mod pagination;
pub mod plan;
pub mod planner;
pub mod profile;
pub mod profile_read;
pub mod profile_schema;
pub mod profile_writes;
pub mod record_forget;
pub mod record_intake;
pub mod refusal;
pub mod review_queue;
pub mod schema_service;
pub mod sensitive_data;
pub mod settings_scope;
pub mod subject_access;
pub mod subject_control;
pub(crate) mod subject_reach;
pub mod subject_settings;
pub mod tenant_exit;

#[cfg(test)]
mod admin_facts_test;
#[cfg(test)]
mod admission_test;
#[cfg(test)]
mod deletion_test;
#[cfg(test)]
mod erasure_test;
#[cfg(test)]
mod local_client_test;
#[cfg(test)]
mod pagination_test;
#[cfg(test)]
mod plan_test;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod profile_read_test;
#[cfg(test)]
mod profile_schema_test;
#[cfg(test)]
mod profile_test;
#[cfg(test)]
mod profile_writes_test;
#[cfg(test)]
mod record_forget_test;
#[cfg(test)]
mod record_intake_test;
#[cfg(test)]
mod review_queue_test;
#[cfg(test)]
mod schema_service_test;
#[cfg(test)]
mod sensitive_data_test;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod subject_control_test;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod subject_settings_test;
#[cfg(test)]
mod tenant_exit_test;
