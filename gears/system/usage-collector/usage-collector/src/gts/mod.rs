//! Usage-collector's GTS content.
//!
//! Everything declared here goes to this crate's collector
//! (`gts_declarations()`), which the gear publishes through its
//! `gts_publication(...)`: the runtime admits it before any application
//! `init`. One file per content kind keeps this directory navigable
//! (permissions today).

mod permissions;
