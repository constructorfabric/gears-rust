//! REST handler functions for the Account Management gear.

pub mod common;
pub mod conversions;
pub mod me;
pub mod metadata;
pub mod service_accounts;
pub mod tenants;
pub mod user_group_members;
pub mod user_groups;
pub mod users;

pub(crate) use conversions::{
    get_child_conversion, get_own_conversion, list_child_conversions, list_own_conversions,
    patch_child_conversion, patch_own_conversion, request_child_conversion, request_own_conversion,
};
pub(crate) use me::get_me;
pub(crate) use metadata::{
    delete_metadata, get_metadata, list_metadata, resolve_metadata, upsert_metadata,
};
pub(crate) use service_accounts::{
    create_service_account, list_service_accounts, revoke_service_account,
    rotate_service_account_secret,
};
pub(crate) use tenants::{
    create_tenant, delete_tenant, erase_tenant, get_tenant, list_tenant_children, suspend_tenant,
    unsuspend_tenant, update_tenant,
};
pub(crate) use user_group_members::{
    add_user_group_member, list_user_group_members, list_user_group_memberships,
    remove_user_group_member,
};
pub(crate) use user_groups::{
    create_user_group, delete_user_group, get_user_group, get_user_group_deletion,
    list_user_groups, update_user_group,
};
pub(crate) use users::{create_user, delete_user, list_users, update_user};
