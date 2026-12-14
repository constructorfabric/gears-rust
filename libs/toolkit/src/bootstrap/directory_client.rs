//! The `DirectoryService` client of an out-of-process gear under the process
//! TLS settings (ADR-0013, `cpt-cf-adr-encryption-between-processes`).

use anyhow::Result;
use cf_system_sdks::directory::DirectoryGrpcClient;
use toolkit_contract::runtime::tls::ClientTlsContext;
use toolkit_transport_grpc::InternalAuthInterceptor;
use toolkit_transport_grpc::client::{GrpcClientConfig, connect_lazy_with_connector};

/// A lazily connecting directory client for `endpoint` that attaches
/// `interceptor`'s platform credential.
///
/// The endpoint is checked against `tls` first
/// ([`ClientTlsContext::directory_connector`]): under `native` a plaintext
/// endpoint that is not a loopback IP literal, a UDS or a named pipe is
/// refused here, before a channel or a credential exists. An `https`
/// endpoint connects over TLS with the default client bundle; any other one
/// uses tonic's own connector, as before.
///
/// # Errors
/// The endpoint is refused or malformed, the TLS config cannot be built, or
/// the call is made outside a Tokio runtime. Never for an unreachable peer.
pub fn lazy_directory_client(
    endpoint: &str,
    tls: &ClientTlsContext,
    interceptor: InternalAuthInterceptor,
) -> Result<DirectoryGrpcClient> {
    match tls
        .directory_connector(endpoint)
        .map_err(anyhow::Error::msg)?
    {
        Some(connector) => {
            let channel = connect_lazy_with_connector(
                endpoint,
                &GrpcClientConfig::new("directory"),
                connector,
            )?;
            Ok(DirectoryGrpcClient::from_channel_with_interceptor(
                channel,
                interceptor,
            ))
        }
        None => DirectoryGrpcClient::connect_lazy_with_interceptor(endpoint, interceptor),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "directory_client_tests.rs"]
mod tests;
