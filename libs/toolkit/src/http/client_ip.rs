//! The caller's address as the edge resolved it.
//!
//! The type is defined in `toolkit-security` (a leaf crate, so the access log
//! middleware can read it as well) and re-exported here unchanged.

pub use toolkit_security::ClientIp;
