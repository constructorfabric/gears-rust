//! The cluster unit (`cluster-oop`, one standalone profile) in the scenario
//! matrix.
//!
//! Platform plane only: every method of the cluster contract takes a
//! `PlatformSecurityContext`. A consumer writes and reads a cache entry through
//! cluster-sdk's `RemoteClusterClient` (the client a deployed consumer gets)
//! with the platform token, at the gRPC endpoint the directory resolved. The
//! credential probes, the valid one included, call the generated
//! `ClusterProfileApi` stub on one channel, so each carries exactly the
//! credential under test and the valid probe is the positive control.

use std::net::SocketAddr;

use anyhow::{Result, bail, ensure};
use cluster_sdk::cache::{PutRequest, Ttl};
use cluster_sdk::grpc::stubs::profile::{
    DescribeProfilesRequest, cluster_profile_api_client::ClusterProfileApiClient,
};
use cluster_sdk::{ClusterClient as _, RemoteClusterClient};
use oop_harness::directory::INTERNAL_TOKEN_HEADER;
use oop_harness::matrix::{
    Credential, DRAIN_TIMEOUT_SECS, Entry, Fixture, GEAR, GearUnit, Locator, Outcome,
};
use oop_harness::{NodeSpec, binary, ports};
use serde_json::json;
use tonic::transport::Channel;
use toolkit_contract::runtime::config::InternalTokenProvider;

const PROFILE: &str = "orders";
const SERVICE: &str = "cluster.profile.v1.ClusterProfileApi";
const KEY: &str = "oop-matrix-probe";

struct Cluster {
    http: SocketAddr,
    grpc: SocketAddr,
}

impl Cluster {
    fn new() -> Result<Self> {
        Ok(Self {
            http: ports::free_loopback_addr()?,
            grpc: ports::free_loopback_addr()?,
        })
    }
}

struct Consumer {
    client: RemoteClusterClient,
    channel: Channel,
}

impl GearUnit for Cluster {
    type Consumer = Consumer;

    fn node(&self, fixture: &Fixture) -> Result<NodeSpec> {
        let binary = binary::validated_env_path("E2E_CLUSTER_BINARY")?;
        let auth = fixture.platform_auth();
        let http = self.http.to_string();
        let grpc = self.grpc.to_string();
        Ok(NodeSpec::new(GEAR, binary).config(move |_ctx, dir| {
            Ok(json!({
                "server": {"home_dir": dir},
                "logging": {"default": {"console_level": "info", "console_format": "json"}},
                "oop_http": {
                    "listen_addr": http, "allow_loopback_advertise": true,
                    "internal_auth": auth, "drain_timeout_secs": DRAIN_TIMEOUT_SECS,
                },
                "gears": {
                    "grpc-hub": {"config": {
                        "listen_addr": grpc, "internal_auth": auth,
                        "internal_auth_enforcement": "required",
                    }},
                    "cluster": {"config": {"profiles": {(PROFILE): {"cache": {"provider": "standalone"}}}}},
                },
            }))
        }))
    }

    fn readyz_base(&self) -> String {
        format!("http://{}", self.http)
    }

    fn entries(&self) -> Vec<Entry> {
        vec![Entry {
            gear_name: "cluster".to_owned(),
            locator: Locator::Grpc {
                service: SERVICE.to_owned(),
            },
            advertised: format!("http://{}", self.grpc),
        }]
    }

    async fn consumer(&self, fixture: &Fixture, endpoints: &[String]) -> Result<Consumer> {
        let [endpoint] = endpoints else {
            bail!("expected one resolved endpoint, got {endpoints:?}");
        };
        let token = InternalTokenProvider::from_token(fixture.platform_token.clone().into());
        Ok(Consumer {
            client: RemoteClusterClient::connect_lazy(endpoint, Some(&token))?,
            channel: tonic::transport::Endpoint::from_shared(endpoint.clone())?
                .connect_timeout(oop_harness::poll::CALL)
                .timeout(oop_harness::poll::CALL)
                .connect_lazy(),
        })
    }

    /// Every cluster method is platform-plane: no route takes a bearer.
    fn has_tenant_plane(&self) -> bool {
        false
    }

    async fn round_trip(&self, _fixture: &Fixture, consumer: &Consumer) -> Result<()> {
        round_trip(&consumer.client).await
    }

    /// `ClusterProfileApi/DescribeProfiles` for the configured profile on one
    /// channel, with exactly the credential under test; the valid answer must
    /// describe that profile.
    async fn probe(
        &self,
        fixture: &Fixture,
        consumer: &Consumer,
        credential: Credential,
    ) -> Result<Outcome> {
        let header = match credential {
            Credential::Valid => Some((INTERNAL_TOKEN_HEADER, fixture.platform_token.clone())),
            Credential::Missing => None,
            Credential::WrongPlatform => {
                Some((INTERNAL_TOKEN_HEADER, fixture.wrong_platform_token.clone()))
            }
            Credential::WrongBearer => {
                Some(("authorization", format!("Bearer {}", fixture.wrong_bearer)))
            }
            Credential::OtherPlane => {
                Some(("authorization", format!("Bearer {}", fixture.owner_token)))
            }
        };
        let mut request = tonic::Request::new(DescribeProfilesRequest {
            profiles: vec![PROFILE.to_owned()],
        });
        if let Some((name, value)) = header {
            request.metadata_mut().insert(name, value.parse()?);
        }
        let answer = ClusterProfileApiClient::new(consumer.channel.clone())
            .describe_profiles(request)
            .await;
        if let Ok(response) = &answer {
            let names: Vec<_> = response
                .get_ref()
                .profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect();
            ensure!(names == [PROFILE], "DescribeProfiles answered {names:?}");
        }
        Ok(Outcome::from_grpc(&answer))
    }
}

/// Writes a fresh value and reads it back through the remote client.
async fn round_trip(client: &RemoteClusterClient) -> Result<()> {
    let cache = client.cache_backend(PROFILE)?;
    let value = uuid::Uuid::new_v4().to_string();
    cache
        .put(PutRequest {
            key: KEY,
            value: value.as_bytes(),
            ttl: Ttl::Indefinite,
        })
        .await?;
    let read = cache.get(KEY).await?.map(|entry| entry.value);
    ensure!(
        read.as_deref() == Some(value.as_bytes()),
        "the cache returned {read:?}, not the value just written"
    );
    Ok(())
}

oop_harness::oop_matrix!(Cluster::new()?);
