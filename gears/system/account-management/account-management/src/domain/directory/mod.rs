//! What one viewer may see of users and user groups, for the gears that ask the
//! Identity Resolver.
//!
//! * [`service`] asks the policy, resolves the tenant, and reads the users from the
//!   identity provider and the groups from the database.
//!
//! The complete facts for authorization are another matter: nobody checks a caller
//! there, see [`crate::domain::user_group::reader`].

pub mod service;
