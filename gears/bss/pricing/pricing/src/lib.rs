//! `PriceBook` pricing gear: runtime and transport skeleton.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// The permission catalog and the event contract are local declarations: `bss-pricing` publishes
// them (`gts_publication(crates = [crate])`).
toolkit_gts::declare_gts_inventory!();

#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod authz;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod domain;
#[doc(hidden)]
pub mod gts;
#[doc(hidden)]
pub mod infra;
#[doc(hidden)]
pub mod module;

#[cfg(test)]
#[path = "source_scan_tests.rs"]
mod source_scan;

#[cfg(test)]
mod test_support;
