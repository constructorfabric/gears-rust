//! Construct's GTS content: its permissions. They are collected in this
//! crate's GTS inventory, and the gear publishes them with the record types of
//! `construct-sdk` (`gts_publication(...)`) before any application `init`, so
//! `init` registers nothing itself.

mod permissions;

#[cfg(test)]
#[path = "permissions_test.rs"]
mod permissions_test;
