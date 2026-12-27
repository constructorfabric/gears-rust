//! The deletion of a user group.
//!
//! Contract: `docs/user-groups/features/feature-retirement.md`.
//!
//! A group that has a role must stay, and only the grant authority knows that.
//! Asking it can fail or take long, so a deletion has two transactions:
//!
//! 1. The group becomes `deleting`, and the deletion is stored. From here on
//!    nobody joins the group and it gets no role, but its members keep what
//!    they have.
//! 2. The grant authority has answered. The group goes with its links, or it
//!    becomes active again. The second transaction checks everything again that
//!    can have changed since the first one.
//!
//! The request tries to do both. When it gets no answer in between, it returns
//! the address of the deletion, and the sweep goes on with it, also after a
//! restart. The stored deletion is the only queue, and it never expires before
//! it is over.
//!
//! * [`model`] holds the value types.
//! * [`transition`] decides what each transaction does with the group.
//! * [`repo`] is the storage port.
//! * [`service`] authorizes the caller, starts a deletion and ends it.
//! * [`sweep`] ends the deletions that no request goes on with.

pub mod model;
pub mod repo;
pub mod service;
pub mod sweep;
pub mod transition;

#[cfg(test)]
pub(crate) mod test_support;
