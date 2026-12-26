//! AM as a provider behind the Identity Resolver.
//!
//! The Identity Resolver is a gear of its own. Other gears ask it about users
//! and groups, and the plugin that the deployment has selected answers. AM has one
//! for each of the two contracts:
//!
//! * [`FactsPlugin`] gives the complete facts: the direct groups of a user, and the
//!   state of a group. It does not look at the caller.
//! * [`DirectoryPlugin`] gives the users and groups that one viewer may see, with
//!   their names, and says whether a user belongs to a tenant.
//!
//! Behavior: `docs/user-groups/features/feature-identity-directory.md`.
//!
//! The section `identity_plugin` of the configuration switches AM on as a
//! provider. [`crate::AccountManagementGear`] then publishes one GTS instance
//! for each plugin with its manifest and binds the plugin to it in `init`. The
//! resolver looks for its plugins after every `init`, so AM never asks for the
//! resolver.
//!
//! What is here only translates between the contracts and the domain. The SDK of
//! the resolver does not get into `domain`.

mod directory;
mod error_map;
mod facts;

pub use directory::DirectoryPlugin;
pub use facts::FactsPlugin;

/// The GTS segment of the instance of [`FactsPlugin`].
pub(crate) const FACTS_SEGMENT: &str = "cf.builtin.account_management_identity_resolver.plugin.v1";

/// The GTS segment of the instance of [`DirectoryPlugin`].
pub(crate) const DIRECTORY_SEGMENT: &str =
    "cf.builtin.account_management_identity_directory.plugin.v1";
