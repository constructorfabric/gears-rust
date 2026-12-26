//! Domain layer of the identity resolver.

pub mod directory;
pub mod error;
pub mod local_client;
pub mod plugin;
pub mod ports;
pub mod service;

pub use directory::DirectoryService;
pub use error::DomainError;
pub use local_client::{IdentityDirectoryLocalClient, IdentityResolverLocalClient};
pub use ports::{Operation, Outcome, ResolverMetrics};
pub use service::Service;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) mod test_support;
