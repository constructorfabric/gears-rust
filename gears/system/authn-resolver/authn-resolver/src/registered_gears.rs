// Link the gears whose `#[toolkit::gear]` inventory registrations must be
// present in this OoP binary: the resolver (this crate's library), its static
// plugin, and the types registry the plugin is selected through.
#![allow(unused_imports)]

use authn_resolver as _;
use static_authn_plugin as _;
use types_registry as _;
