// Created: 2026-04-16 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-gear-scaffold:p1
#![allow(unknown_lints)]
#![allow(de0301_no_infra_in_domain)]

pub mod error;
pub mod group_service;
pub mod membership_guard;
pub mod membership_service;
pub mod metrics;
pub mod read_service;
pub mod repo;
pub mod rg_service;
pub mod tenant_cleanup_service;
pub mod tenant_ownership_service;
pub mod type_catalog;

/// Type alias for the database provider used by domain services.
pub(crate) type DbProvider = toolkit_db::legacy::DBProvider<toolkit_db::DbError>;
