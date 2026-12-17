// Link the resolver and the static plugin for inventory registration: a linked
// plugin starts whether configured or not, so no other is linked. Both resolve
// the platform types registry through the directory.
#![allow(unused_imports)]

use static_tr_plugin as _;
use tenant_resolver as _;
