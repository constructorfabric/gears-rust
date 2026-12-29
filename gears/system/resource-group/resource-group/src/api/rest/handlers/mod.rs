// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-gear-scaffold:p1
//! Handlers of the `ResourceGroupApi` routes. Bodies are the SDK's own types,
//! except that groups are sent as `resource_group_sdk::rest::wire` types.

use std::sync::Arc;

use resource_group_sdk::ResourceGroupApi;
use toolkit_security::SecurityContext;
use tracing::{debug, info};

mod groups;
mod memberships;

/// The service behind the routes: the gear's local implementation, given by
/// the host. It is not a `ClientHub` lookup, because a hub entry wired to a
/// remote provider would forward the request instead of serving it.
type Api = Arc<dyn ResourceGroupApi>;

pub(crate) use groups::create_group;
pub(crate) use groups::delete_group;
pub(crate) use groups::delete_group_cascade;
pub(crate) use groups::get_group;
pub(crate) use groups::get_group_ancestors;
pub(crate) use groups::get_group_descendants;
pub(crate) use groups::list_groups;
pub(crate) use groups::update_group;
pub(crate) use memberships::add_membership;
pub(crate) use memberships::list_memberships;
pub(crate) use memberships::remove_membership;
pub(crate) use memberships::remove_resource_memberships;
