//! The model list over REST.

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::projection::{PartialItem, Projection, decode_page, remote_query};
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;

use crate::{ModelFields, ModelListExt};

/// The client side of `GET /model-registry/v1/models` with partial items. The
/// gear keeps its hand-written route, so the server is `manual`.
#[toolkit::contract(
    gear = "model-registry",
    version = "v1",
    rest(base_path = "/model-registry/v1", server = manual)
)]
pub trait ModelRowsApi: Send + Sync {
    /// A page of partial models.
    #[idempotency(SafeRead)]
    #[get("/models")]
    async fn list_models(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<PartialItem>, CanonicalError>;
}

/// The remote model list: sends `$select` and decodes the partial items. `C` is
/// a generated client, for a fixed address or for one found in the directory.
pub struct RemoteModels<C>(pub C);

#[async_trait]
impl<C: ModelRowsApi> ModelListExt for RemoteModels<C> {
    async fn list_models_as<P>(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<P>, CanonicalError>
    where
        P: Projection<Fields = ModelFields> + Send,
    {
        let page = self.0.list_models(ctx, &remote_query::<P>(query)?).await?;
        decode_page(page)
    }
}
