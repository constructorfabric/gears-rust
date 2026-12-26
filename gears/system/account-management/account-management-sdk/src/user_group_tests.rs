use async_trait::async_trait;
use gts::GtsTypeId;
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::filter::FilterField;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{
    CreateUserGroupRequest, UpdateUserGroupRequest, UserGroupDeletion, UserGroupDeletionOutcome,
    UserGroupFilterField, UserGroupState, UserGroupWriteOptions,
};
use crate::{
    AccountManagementClient, CreateTenantRequest, IdpNewUser, IdpServiceAccountCredentials,
    IdpServiceAccountSummary, IdpUser, IdpUserPatch, ListUsersQuery, MembershipSelector,
    MetadataEntry, Tenant, USER_GROUP_RESOURCE_TYPE, UpdateTenantRequest, UpsertMetadataRequest,
};

#[test]
fn an_update_without_a_field_is_empty() {
    assert!(UpdateUserGroupRequest::new().is_empty());
    assert!(!UpdateUserGroupRequest::new().with_name("Admins").is_empty());
}

#[test]
fn a_request_has_no_idempotency_key_unless_the_caller_sets_one() {
    assert_eq!(UserGroupWriteOptions::default().idempotency_key, None);
    let options = UserGroupWriteOptions::default().with_idempotency_key("import-7");
    assert_eq!(options.idempotency_key.as_deref(), Some("import-7"));
}

#[test]
fn a_list_filters_and_sorts_by_id_and_name_only() {
    let names: Vec<_> = UserGroupFilterField::FIELDS
        .iter()
        .map(FilterField::name)
        .collect();
    assert_eq!(names, ["id", "name"]);
}

#[test]
fn a_state_has_a_stable_spelling() {
    for (state, spelling) in [
        (UserGroupState::Active, "active"),
        (UserGroupState::Deleting, "deleting"),
    ] {
        assert_eq!(serde_json::to_value(state).expect("serialize"), spelling);
    }
}

/// REST answers in the same form.
#[test]
fn a_deletion_has_a_reason_only_when_it_is_blocked() {
    let (operation, group) = (Uuid::from_u128(1), Uuid::from_u128(2));
    for (outcome, reason, expected) in [
        (UserGroupDeletionOutcome::Pending, None, "pending"),
        (
            UserGroupDeletionOutcome::Blocked,
            Some("USER_GROUP_HAS_ASSIGNMENTS"),
            "blocked",
        ),
        (UserGroupDeletionOutcome::Deleted, None, "deleted"),
    ] {
        let deletion =
            UserGroupDeletion::new(operation, group, outcome, reason.map(ToOwned::to_owned));
        let mut json = serde_json::json!({
            "operation_id": operation,
            "group_id": group,
            "outcome": expected,
        });
        if let Some(reason) = reason {
            json["reason"] = reason.into();
        }
        assert_eq!(serde_json::to_value(&deletion).expect("JSON"), json);
        let read: UserGroupDeletion = serde_json::from_value(json).expect("a deletion");
        assert_eq!(read, deletion);
    }
}

/// Other gears implement the client in their tests. A client written before
/// user groups existed still compiles and refuses the new methods.
#[tokio::test]
async fn a_client_without_user_groups_answers_unimplemented() {
    let client: &dyn AccountManagementClient = &ClientWithoutUserGroups;
    let ctx = SecurityContext::anonymous();
    let (tenant, group, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    let answers = [
        client
            .create_user_group(
                &ctx,
                tenant,
                CreateUserGroupRequest::new("Admins"),
                UserGroupWriteOptions::default(),
            )
            .await
            .err(),
        client.get_user_group(&ctx, tenant, group).await.err(),
        client
            .list_user_groups(&ctx, tenant, ODataQuery::new())
            .await
            .err(),
        client
            .update_user_group(
                &ctx,
                tenant,
                group,
                1,
                UpdateUserGroupRequest::new(),
                UserGroupWriteOptions::default(),
            )
            .await
            .err(),
        client
            .delete_user_group(&ctx, tenant, group, 1, UserGroupWriteOptions::default())
            .await
            .err(),
        client
            .get_user_group_deletion(&ctx, tenant, Uuid::new_v4())
            .await
            .err(),
        client
            .add_user_group_member(&ctx, tenant, group, user, "k".to_owned())
            .await
            .err(),
        client
            .remove_user_group_member(&ctx, tenant, group, user, UserGroupWriteOptions::default())
            .await
            .err(),
        client
            .list_user_group_members(&ctx, tenant, group, ODataQuery::new())
            .await
            .err(),
        client
            .list_user_group_memberships(
                &ctx,
                tenant,
                MembershipSelector::Group(group),
                ODataQuery::new(),
            )
            .await
            .err(),
    ];

    for answer in answers {
        let err = answer.expect("a refusal");
        assert_eq!(err.status_code(), 501);
        assert_eq!(err.resource_type(), Some(USER_GROUP_RESOURCE_TYPE));
    }
}

/// Implements the required methods only. No test calls one of them.
struct ClientWithoutUserGroups;

#[async_trait]
impl AccountManagementClient for ClientWithoutUserGroups {
    async fn create_tenant(
        &self,
        _: &SecurityContext,
        _: CreateTenantRequest,
    ) -> Result<Tenant, CanonicalError> {
        unreachable!()
    }
    async fn get_tenant(&self, _: &SecurityContext, _: Uuid) -> Result<Tenant, CanonicalError> {
        unreachable!()
    }
    async fn list_children(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: &ODataQuery,
    ) -> Result<Page<Tenant>, CanonicalError> {
        unreachable!()
    }
    async fn update_tenant(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: UpdateTenantRequest,
    ) -> Result<Tenant, CanonicalError> {
        unreachable!()
    }
    async fn suspend_tenant(&self, _: &SecurityContext, _: Uuid) -> Result<Tenant, CanonicalError> {
        unreachable!()
    }
    async fn unsuspend_tenant(
        &self,
        _: &SecurityContext,
        _: Uuid,
    ) -> Result<Tenant, CanonicalError> {
        unreachable!()
    }
    async fn delete_tenant(&self, _: &SecurityContext, _: Uuid) -> Result<Tenant, CanonicalError> {
        unreachable!()
    }
    async fn create_user(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: IdpNewUser,
    ) -> Result<IdpUser, CanonicalError> {
        unreachable!()
    }
    async fn get_user(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: Uuid,
    ) -> Result<IdpUser, CanonicalError> {
        unreachable!()
    }
    async fn list_users(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: ListUsersQuery,
    ) -> Result<Page<IdpUser>, CanonicalError> {
        unreachable!()
    }
    async fn delete_user(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: Uuid,
    ) -> Result<(), CanonicalError> {
        unreachable!()
    }
    async fn update_user(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: Uuid,
        _: IdpUserPatch,
    ) -> Result<IdpUser, CanonicalError> {
        unreachable!()
    }
    async fn create_service_account(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: String,
        _: Vec<String>,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError> {
        unreachable!()
    }
    async fn list_service_accounts(
        &self,
        _: &SecurityContext,
        _: Uuid,
    ) -> Result<Vec<IdpServiceAccountSummary>, CanonicalError> {
        unreachable!()
    }
    async fn rotate_service_account_secret(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: &str,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError> {
        unreachable!()
    }
    async fn revoke_service_account(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: &str,
    ) -> Result<(), CanonicalError> {
        unreachable!()
    }
    async fn get_metadata(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: GtsTypeId,
    ) -> Result<MetadataEntry, CanonicalError> {
        unreachable!()
    }
    async fn resolve_metadata(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: GtsTypeId,
    ) -> Result<Option<MetadataEntry>, CanonicalError> {
        unreachable!()
    }
    async fn list_metadata(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: &ODataQuery,
    ) -> Result<Page<MetadataEntry>, CanonicalError> {
        unreachable!()
    }
    async fn upsert_metadata(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: UpsertMetadataRequest,
    ) -> Result<MetadataEntry, CanonicalError> {
        unreachable!()
    }
    async fn delete_metadata(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: GtsTypeId,
    ) -> Result<(), CanonicalError> {
        unreachable!()
    }
}
