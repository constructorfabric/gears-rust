//! REST projection of [`AccountManagementApi`].
//!
//! Carries the HTTP method/path annotations consumed by
//! `#[toolkit::rest_contract]`. With the `rest-client` feature the macro emits
//! `AccountManagementApiRestClient` and its directory-resolving wrapper, which
//! implement the contract over HTTP; with `rest-server` it emits the route
//! registration for the methods not marked `#[server_manual]`.
//!
//! # Tenant plane: `/account-management/v1`
//!
//! [`AccountManagementApiRest`] binds the contract onto the gear's public REST
//! API. Every route already exists as a hand-written `OperationBuilder` route
//! (typed `OData` extraction, `201 Created`, `Cache-Control: no-store` on
//! credentials, listing clamps), so every method is `#[server_manual]` and the
//! gear keeps serving them; the projection makes the generated client speak
//! exactly that wire. The one operation the public API had no route for,
//! [`AccountManagementApi::get_user`], got a hand-written
//! `GET /tenants/{tenant_id}/users/{user_id}`. Every route is authenticated
//! with the caller's bearer token, which the generated client forwards from
//! the `SecurityContext`; AM authorizes the original caller.
//!
//! The SDK types are the wire shapes of these routes: a request body
//! serializes to what the route's request DTO accepts and a route's response
//! body deserializes into the contract's return type.
//!
//! # Queries
//!
//! `list_children` and `list_metadata` take `&ODataQuery`, serialized by its
//! `Serialize` impl from `toolkit-odata` (`$filter`, `$orderby`, `$select`,
//! `limit`, `cursor`). `list_users` takes [`ListUsersQuery`], whose
//! `Serialize` impl renders the typed filter as `$filter` text, `limit` and
//! `cursor`. A filter with no `$filter` spelling fails the call before it is
//! sent.

use gts::GtsTypeId;
use serde_json::Value;
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::client::AccountManagementApi;
use crate::idp_service_account::{
    CreateServiceAccountRequest, IdpServiceAccountCredentials, ServiceAccountList,
};
use crate::idp_user::{IdpNewUser, IdpUser, IdpUserPatch, ListUsersQuery};
use crate::metadata::{MetadataEntry, ResolvedMetadata};
use crate::tenant::{CreateTenantRequest, Tenant, UpdateTenantRequest};

/// HTTP projection of [`AccountManagementApi`] (tenant plane).
#[toolkit::rest_contract(base_path = "/account-management/v1", require_full_coverage)]
pub trait AccountManagementApiRest: AccountManagementApi {
    // -- Tenants --

    /// `POST /account-management/v1/tenants`.
    #[post("/tenants")]
    #[server_manual]
    async fn create_tenant(
        &self,
        ctx: &SecurityContext,
        input: CreateTenantRequest,
    ) -> Result<Tenant, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}`.
    #[get("/tenants/{tenant_id}")]
    #[retryable]
    #[server_manual]
    async fn get_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}/children`.
    #[get("/tenants/{tenant_id}/children")]
    #[retryable]
    #[server_manual]
    async fn list_children(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<Tenant>, CanonicalError>;

    /// `PATCH /account-management/v1/tenants/{tenant_id}`.
    #[patch("/tenants/{tenant_id}")]
    #[server_manual]
    async fn update_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        patch: UpdateTenantRequest,
    ) -> Result<Tenant, CanonicalError>;

    /// `POST /account-management/v1/tenants/{tenant_id}/suspend`.
    #[post("/tenants/{tenant_id}/suspend")]
    #[server_manual]
    async fn suspend_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// `POST /account-management/v1/tenants/{tenant_id}/unsuspend`.
    #[post("/tenants/{tenant_id}/unsuspend")]
    #[server_manual]
    async fn unsuspend_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// `DELETE /account-management/v1/tenants/{tenant_id}` (204).
    #[delete("/tenants/{tenant_id}")]
    #[server_manual]
    async fn delete_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<(), CanonicalError>;

    // -- Users --

    /// `POST /account-management/v1/tenants/{tenant_id}/users`.
    #[post("/tenants/{tenant_id}/users")]
    #[server_manual]
    async fn create_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        payload: IdpNewUser,
    ) -> Result<IdpUser, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}/users/{user_id}`.
    #[get("/tenants/{tenant_id}/users/{user_id}")]
    #[retryable]
    #[server_manual]
    async fn get_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<IdpUser, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}/users`.
    #[get("/tenants/{tenant_id}/users")]
    #[retryable]
    #[server_manual]
    async fn list_users(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: ListUsersQuery,
    ) -> Result<Page<IdpUser>, CanonicalError>;

    /// `DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id}` (204).
    #[delete("/tenants/{tenant_id}/users/{user_id}")]
    #[server_manual]
    async fn delete_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), CanonicalError>;

    /// `PATCH /account-management/v1/tenants/{tenant_id}/users/{user_id}`.
    #[patch("/tenants/{tenant_id}/users/{user_id}")]
    #[server_manual]
    async fn update_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
        patch: IdpUserPatch,
    ) -> Result<IdpUser, CanonicalError>;

    // -- Service accounts --

    /// `POST /account-management/v1/tenants/{tenant_id}/service-accounts`.
    #[post("/tenants/{tenant_id}/service-accounts")]
    #[server_manual]
    async fn create_service_account(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        request: CreateServiceAccountRequest,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}/service-accounts`.
    #[get("/tenants/{tenant_id}/service-accounts")]
    #[retryable]
    #[server_manual]
    async fn list_service_accounts(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<ServiceAccountList, CanonicalError>;

    /// `POST /account-management/v1/tenants/{tenant_id}/service-accounts/{client_id}/rotate-secret`.
    #[post("/tenants/{tenant_id}/service-accounts/{client_id}/rotate-secret")]
    #[server_manual]
    async fn rotate_service_account_secret(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        client_id: &str,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError>;

    /// `DELETE /account-management/v1/tenants/{tenant_id}/service-accounts/{client_id}` (204).
    #[delete("/tenants/{tenant_id}/service-accounts/{client_id}")]
    #[server_manual]
    async fn revoke_service_account(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        client_id: &str,
    ) -> Result<(), CanonicalError>;

    // -- Tenant metadata --

    /// `GET /account-management/v1/tenants/{tenant_id}/metadata/{type_id}`.
    #[get("/tenants/{tenant_id}/metadata/{type_id}")]
    #[retryable]
    #[server_manual]
    async fn get_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<MetadataEntry, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}/metadata/{type_id}/resolved`.
    #[get("/tenants/{tenant_id}/metadata/{type_id}/resolved")]
    #[retryable]
    #[server_manual]
    async fn resolve_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<ResolvedMetadata, CanonicalError>;

    /// `GET /account-management/v1/tenants/{tenant_id}/metadata`.
    #[get("/tenants/{tenant_id}/metadata")]
    #[retryable]
    #[server_manual]
    async fn list_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<MetadataEntry>, CanonicalError>;

    /// `PUT /account-management/v1/tenants/{tenant_id}/metadata/{type_id}`;
    /// the body is the bare `value`.
    #[put("/tenants/{tenant_id}/metadata/{type_id}")]
    #[server_manual]
    async fn upsert_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
        value: Value,
    ) -> Result<MetadataEntry, CanonicalError>;

    /// `DELETE /account-management/v1/tenants/{tenant_id}/metadata/{type_id}` (204).
    #[delete("/tenants/{tenant_id}/metadata/{type_id}")]
    #[server_manual]
    async fn delete_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<(), CanonicalError>;
}
