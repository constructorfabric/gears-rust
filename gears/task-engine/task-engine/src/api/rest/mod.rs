//! The REST API: `/task-engine/v1`.
//!
//! The routes add nothing to the domain services. A handler reads the
//! request into the SDK model, calls one service method, and writes the
//! answer. Every enum travels as its wire name; a name the engine does not
//! know is refused, and so is a field it does not know.

pub mod admission;
pub mod dto;
pub mod handlers;
pub mod routes;
