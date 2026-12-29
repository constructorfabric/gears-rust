//! The backend registry: every `backends` entry built once per process, and
//! the per-topic resolution over it (feature 0005 §2.1).

mod registry;
mod startup;

pub use registry::{BuildError, Registry};
pub use startup::Startup;

#[cfg(test)]
#[path = "registry_tests.rs"]
mod registry_tests;

#[cfg(test)]
#[path = "startup_tests.rs"]
mod startup_tests;
