//! Questions to the `DirectoryService` of a Flight Control host, asked with the
//! platform-plane token.
//!
//! Unlike the admission check in [`crate::readiness`], which asserts that a
//! service resolves back to the host itself, these helpers return what the
//! directory answered, so a test can check that a gear running in another
//! process is (or is no longer) resolvable.

use anyhow::Result;
use cf_system_sdks::directory::{
    DirectoryServiceClient, InstanceInfo, ListInstancesRequest, ResolveGrpcServiceRequest,
    ResolveRestServiceRequest,
};
use tonic::transport::Channel;

use crate::poll::CALL;

/// The platform-plane credential header.
pub const INTERNAL_TOKEN_HEADER: &str = "x-toolkit-internal-token";

async fn client(endpoint: &str) -> Result<DirectoryServiceClient<Channel>> {
    let transport = tonic::transport::Endpoint::from_shared(endpoint.to_owned())?
        .connect_timeout(CALL)
        .timeout(CALL)
        .connect()
        .await?;
    Ok(DirectoryServiceClient::new(transport))
}

fn request<T>(message: T, token: &str) -> Result<tonic::Request<T>> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert(INTERNAL_TOKEN_HEADER, token.parse()?);
    Ok(request)
}

/// `None` for `NOT_FOUND`; any other failure is an error.
fn found<T>(answer: Result<T, tonic::Status>) -> Result<Option<T>> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
        Err(status) => Err(status.into()),
    }
}

/// The REST endpoint the directory at `endpoint` resolves `gear` to, or `None`
/// when it knows no serving instance.
pub async fn resolve_rest(endpoint: &str, token: &str, gear: &str) -> Result<Option<String>> {
    let answer = client(endpoint)
        .await?
        .resolve_rest_service(request(
            ResolveRestServiceRequest {
                gear_name: gear.to_owned(),
            },
            token,
        )?)
        .await;
    Ok(found(answer)?.map(|response| response.into_inner().endpoint_uri))
}

/// The gRPC endpoint the directory at `endpoint` resolves `service` to, or
/// `None` when no instance serves it.
pub async fn resolve_grpc(endpoint: &str, token: &str, service: &str) -> Result<Option<String>> {
    let answer = client(endpoint)
        .await?
        .resolve_grpc_service(request(
            ResolveGrpcServiceRequest {
                service_name: service.to_owned(),
            },
            token,
        )?)
        .await;
    Ok(found(answer)?.map(|response| response.into_inner().endpoint_uri))
}

/// The instances of `gear` the directory at `endpoint` lists.
pub async fn instances(endpoint: &str, token: &str, gear: &str) -> Result<Vec<InstanceInfo>> {
    let response = client(endpoint)
        .await?
        .list_instances(request(
            ListInstancesRequest {
                gear_name: gear.to_owned(),
                match_labels: std::collections::HashMap::new(),
            },
            token,
        )?)
        .await?;
    Ok(response.into_inner().instances)
}
