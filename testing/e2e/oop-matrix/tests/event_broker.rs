//! The Event Broker unit (`cf-gears-event-broker-server`, standalone mode,
//! memory backend, `SQLite` metadata) in the scenario matrix.
//!
//! Tenant plane: a consumer creates and reads back a consumer group through
//! the broker's REST SDK client (`RestBroker`) with the fixture tenant
//! bearer; the credential probes send `GET /event-broker/v1/consumer-groups`. The broker
//! validates the bearer through Flight Control's bearer-validation bridge
//! (`--e2e-flight-control`) and asks Flight Control's `AuthZ` resolver for the
//! decision, so a served call crosses both process boundaries.

use std::net::SocketAddr;

use anyhow::{Result, bail, ensure};
use event_broker_sdk::api::EventBrokerApi as _;
use event_broker_sdk::models::CreateConsumerGroupRequest;
use event_broker_sdk::rest::RestBroker;
use oop_harness::directory::INTERNAL_TOKEN_HEADER;
use oop_harness::flight_control::{NODE as FLIGHT_CONTROL, OWNER_SUBJECT, OWNER_TENANT};
use oop_harness::matrix::{
    Credential, DRAIN_TIMEOUT_SECS, Entry, Fixture, GEAR, GearUnit, Locator, Outcome,
};
use oop_harness::{NodeSpec, binary, ports, readiness};
use serde_json::json;
use toolkit_security::SecurityContext;

const TOPIC: &str = "gts.cf.core.events.topic.v1~";
const GROUPS: &str = "/event-broker/v1/consumer-groups";

struct EventBroker {
    http: SocketAddr,
}

impl EventBroker {
    fn new() -> Result<Self> {
        Ok(Self {
            http: ports::free_loopback_addr()?,
        })
    }
}

struct Consumer {
    broker: RestBroker,
    raw: reqwest::Client,
    base: String,
}

impl GearUnit for EventBroker {
    type Consumer = Consumer;

    fn node(&self, fixture: &Fixture) -> Result<NodeSpec> {
        let binary = binary::validated_env_path("E2E_EVENT_BROKER_BINARY")?;
        let auth = fixture.platform_auth();
        let listen = self.http.to_string();
        let base = self.readyz_base();
        Ok(NodeSpec::new(GEAR, binary)
            .env_from("E2E_FLIGHT_CONTROL_ENDPOINT", |ctx| {
                Ok(ctx.endpoint(FLIGHT_CONTROL, "grpc")?.to_owned())
            })
            .config(move |ctx, dir| {
                let gateway = ctx.endpoint(FLIGHT_CONTROL, "gateway")?;
                Ok(json!({
                    "server": {"home_dir": dir},
                    "logging": {"default": {"console_level": "info", "console_format": "json"}},
                    "database": {"servers": {"sqlite": {"engine": "sqlite"}}},
                    "oop_http": {
                        "listen_addr": listen, "advertise_uri": base,
                        "allow_loopback_advertise": true, "auth_disabled": false,
                        "internal_auth": auth, "drain_timeout_secs": DRAIN_TIMEOUT_SECS,
                    },
                    "gears": {"event-broker": {
                        "database": {"server": "sqlite", "file": "event_broker.db"},
                        "clients": {"consumes": {
                            "types-registry": {"endpoint": gateway},
                            "authz-resolver": {"endpoint": gateway},
                        }},
                        "config": {
                            "mode": "standalone",
                            "process": {"cluster": {"mode": "memory"}},
                            "backends": {"main": {"type": "gts.cf.core.events.backend.v1~cf.core.backend.memory.v1~"}},
                            "backend_routing": {(TOPIC): "main"},
                            "topics": {(TOPIC): {}},
                        },
                    }},
                }))
            })
            .args(["--e2e-flight-control", "run"]))
    }

    fn readyz_base(&self) -> String {
        format!("http://{}", self.http)
    }

    fn entries(&self) -> Vec<Entry> {
        vec![Entry {
            gear_name: "event-broker".to_owned(),
            locator: Locator::Rest {
                gear: "event-broker".to_owned(),
            },
            advertised: self.readyz_base(),
        }]
    }

    /// The broker's listener serves tenant routes only (no platform-plane
    /// route exists on it), so a wrong platform token can only be refused for
    /// its missing bearer, which `Missing` already shows.
    fn probes_wrong_platform(&self) -> bool {
        false
    }

    async fn consumer(&self, _fixture: &Fixture, endpoints: &[String]) -> Result<Consumer> {
        let [endpoint] = endpoints else {
            bail!("expected one resolved endpoint, got {endpoints:?}");
        };
        Ok(Consumer {
            broker: RestBroker::new(endpoint.as_str())?,
            raw: readiness::http_client()?,
            base: endpoint.trim_end_matches('/').to_owned(),
        })
    }

    /// Creates a consumer group with a fresh description through the SDK,
    /// reads it back by id and checks that it belongs to the fixture owner.
    async fn round_trip(&self, fixture: &Fixture, consumer: &Consumer) -> Result<()> {
        let ctx = SecurityContext::builder()
            .subject_id(OWNER_SUBJECT)
            .subject_tenant_id(OWNER_TENANT)
            .subject_type("user")
            .bearer_token(fixture.owner_token.clone())
            .build()?;
        let description = uuid::Uuid::new_v4().to_string();
        let created = consumer
            .broker
            .create_consumer_group(
                &ctx,
                CreateConsumerGroupRequest {
                    client_agent: "oop-matrix".to_owned(),
                    description: Some(description.clone()),
                },
            )
            .await?;
        let read = consumer
            .broker
            .get_consumer_group(&ctx, &created.id)
            .await?;
        ensure!(
            read.id == created.id
                && read.description.as_deref() == Some(description.as_str())
                && read.tenant == OWNER_TENANT
                && read.owner_principal == OWNER_SUBJECT,
            "the consumer group read back differs from the one created: {read:?}"
        );
        Ok(())
    }

    /// `GET /event-broker/v1/consumer-groups` on one connection pool, with
    /// exactly the credential under test.
    async fn probe(
        &self,
        fixture: &Fixture,
        consumer: &Consumer,
        credential: Credential,
    ) -> Result<Outcome> {
        let request = consumer.raw.get(format!("{}{GROUPS}", consumer.base));
        let request = match credential {
            Credential::Valid => request.bearer_auth(&fixture.owner_token),
            Credential::Missing => request,
            Credential::WrongPlatform => {
                request.header(INTERNAL_TOKEN_HEADER, &fixture.wrong_platform_token)
            }
            Credential::WrongBearer => request.bearer_auth(&fixture.wrong_bearer),
            Credential::OtherPlane => {
                request.header(INTERNAL_TOKEN_HEADER, &fixture.platform_token)
            }
        };
        Ok(Outcome::from_http(request.send().await?.status()))
    }
}

oop_harness::oop_matrix!(EventBroker::new()?);
