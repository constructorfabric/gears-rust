// Created: 2026-06-10 by Constructor Tech
//! GTS plugin-spec of the cluster plugin contract (DESIGN §3.4).
//!
//! The type is declared in `toolkit-gts`, whose types the types-registry seeds:
//! the cluster gear is a system gear, which starts before the runtime's
//! publication step and cannot publish a declaration of this crate.

pub use toolkit_gts::ClusterPluginSpecV1;
