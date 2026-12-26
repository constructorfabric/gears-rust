#![recursion_limit = "256"]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::doc_markdown)]

// Files that touch process-global state stay separate binaries under `tests/`:
// `inventory` registrations (consumes_local, legacy_only_host, local_client_boot) and the
// global tracing subscriber / OpenTelemetry meter provider (observability, outbox,
// schema_projection) — `set_global_default` succeeds only once per process.
mod common;

mod abstract_type_backends_test;
mod admission_view_test;
mod admission_worker_test;
mod api_rest_test;
mod baseline_precondition_backends_test;
mod bootstrap_endpoint_test;
mod compat_backends_test;
mod compat_test;
mod config_test;
mod data_classification_test;
mod deletion_backends_test;
mod deletion_key_test;
mod deletion_test;
mod dependency_repo_test;
mod dependency_test;
mod discovery_filter_backends_test;
mod discovery_pattern_backends_test;
mod dry_run_batch_backends_test;
mod dry_run_batch_test;
mod dry_run_parity_test;
mod dry_run_test;
mod edge_cases_tests;
mod entity_test;
mod family_test;
mod gts_012_semantics_tests;
mod gts_publication_options_test;
mod gts_store_test;
mod instance_test;
mod legacy_finalization_host_test;
mod migration_backends_test;
mod migration_test;
mod missing_dependencies_test;
mod operation_idempotency_test;
mod outbox_backends_test;
mod partial_admission_backends_test;
mod partial_admission_test;
mod platform_local_client_test;
mod platform_routes_auth_test;
mod projected_read_backends_test;
mod quarantine_test;
mod query_tests;
mod ready_mode_tests;
mod refresh_test;
mod registration_tests;
mod repo_backends_test;
mod repo_test;
mod resolving_client_test;
mod rest_client_contract_test;
mod restart_persistence_test;
mod revalidation_test;
mod revision_race_backends_test;
mod revision_test;
mod rg_gts_type_system_tests;
mod seeding_backends_test;
mod seeding_test;
mod tenant_local_client_test;
mod type_instance_tests;
mod validator_test;
