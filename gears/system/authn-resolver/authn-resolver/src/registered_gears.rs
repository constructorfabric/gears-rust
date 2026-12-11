// Link the gears whose `#[toolkit::gear]` inventory registrations must be
// present in this OoP binary: the resolver (this crate's library) and its static
// plugin. The types registry is not linked: both gears consume the platform's
// registry through the directory.
#![allow(unused_imports)]

use authn_resolver as _;
use static_authn_plugin as _;
