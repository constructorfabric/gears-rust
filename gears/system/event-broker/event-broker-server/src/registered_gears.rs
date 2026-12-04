// Copied from PR #6172 (eb-oop-showcase). temporary: replaced when #6172 merges.
//! Links the event-broker gear and, with the `oidc-authn` feature, the gears that authenticate
//! its tenant requests in process.

#[cfg(feature = "oidc-authn")]
use authn_resolver as _;
use event_broker as _;
#[cfg(feature = "oidc-authn")]
use oidc_authn_plugin as _;
