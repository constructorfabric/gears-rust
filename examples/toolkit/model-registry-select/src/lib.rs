//! A typed `$select` on `GET /model-registry/v1/models`.
//!
//! A consumer names the fields it needs as a struct:
//!
//! ```
//! use model_registry_select::{ModelFields, Projection};
//!
//! #[derive(Projection)]
//! #[projection(of = ModelFields)]
//! struct ModelSummary {
//!     id: uuid::Uuid,
//!     name: String,
//!     base_url: Option<String>,
//! }
//!
//! use toolkit_odata::Projection as _;
//! assert_eq!(ModelSummary::SELECT, ["id", "name", "info.base_url"]);
//! ```
//!
//! and calls [`ModelListExt::list_models_as`] on the local SDK client or on
//! [`RemoteModels`]. Both give the same `Page<ModelSummary>`. The SDK trait,
//! its implementations and mocks stay as they are.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use model_registry_sdk::{ApprovalState, ModelEntryV1, ModelRegistryClientV1, SharingMode};
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::projection::{Projection as Select, local_query, project_page};
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

pub use toolkit_odata_macros::Projection;

#[cfg(feature = "rest-client")]
mod remote;
#[cfg(feature = "rest-client")]
pub use remote::{
    ModelRowsApi, ModelRowsApiRestClient, ModelRowsApiRestResolvingClient, RemoteModels,
};

toolkit_odata::selectable_fields! {
    /// The selectable fields of the model list: each one by its place in the
    /// JSON item and in [`ModelEntryV1`].
    pub struct ModelFields of ModelEntryV1 {
        id: Uuid = "id" => model.id;
        tenant_id: Uuid = "tenant_id" => model.tenant_id;
        provider_id: Uuid = "provider_id" => model.provider_id;
        name: String = "name" => model.name;
        canonical_id: String = "canonical_id" => model.canonical_id;
        sharing_mode: SharingMode = "sharing_mode" => model.sharing_mode;
        approval_state: ApprovalState = "approval.state" => model.approval.state;
        display_name: String = "info.display_name" => model.info.display_name;
        base_url: Option<String> = "info.base_url" => model.info.base_url, none_when_omitted;
        family: Option<String> = "info.family" => model.info.family, none_when_omitted;
        sort_order: i32 = "info.sort_order" => model.info.sort_order;
        version: i64 = "version" => model.version;
        created_at: DateTime<Utc> = "created_at" => model.created_at;
        created_by: Uuid = "created_by" => model.created_by;
        updated_at: DateTime<Utc> = "updated_at" => model.updated_at;
        updated_by: Uuid = "updated_by" => model.updated_by;
        inherited: bool = "inherited" => inherited;
        shadowed: bool = "shadowed" => shadowed;
        provider_enabled: bool = "provider_enabled" => provider_enabled;
        available_for_eval: bool = "available_for_eval" => available_for_eval;
    }
}

/// The model list with a typed result.
///
/// It is an extension trait because a generic method would make
/// [`ModelRegistryClientV1`] unusable as `dyn`.
#[async_trait]
pub trait ModelListExt: Sync {
    /// The page of `list_models` for `query`, reduced to the fields of `P`.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `query` has a `$select` of its own; otherwise the
    /// errors of `list_models`.
    async fn list_models_as<P>(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<P>, CanonicalError>
    where
        P: Select<Fields = ModelFields> + Send;
}

/// Local: reads full rows and keeps the selected fields.
#[async_trait]
impl<T: ModelRegistryClientV1 + ?Sized> ModelListExt for T {
    async fn list_models_as<P>(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<P>, CanonicalError>
    where
        P: Select<Fields = ModelFields> + Send,
    {
        let page = self.list_models(ctx, &local_query(query)?).await?;
        Ok(project_page(page))
    }
}
