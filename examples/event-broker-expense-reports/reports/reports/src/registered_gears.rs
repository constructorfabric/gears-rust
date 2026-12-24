//! Links every gear the reports service runs in-process, so their `inventory`
//! registrations are present in the binary.

use reports as _;

#[cfg(feature = "oidc-authn")]
use authn_resolver as _;
#[cfg(feature = "oidc-authn")]
use oidc_authn_plugin as _;
