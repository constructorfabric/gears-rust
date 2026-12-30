//! No log line of a client carries the user of a request, a name, a credential or
//! text of a peer.
//!
//! It is a test binary of its own with one test on one thread, so that the
//! capture sees every event of the SDK and of the transport below it.
#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{
    BEARER, Client, Fixed, GEAR, TENANT, TOKEN, USER, VIEWER, clients, errors, in_tenant, peer,
    serve, users, viewer,
};
use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords, TestViewer};
use identity_resolver_sdk::{IdentityResolverApiRestResolvingClient, UserInfo};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;

const SENTINEL: &str = "peer-sentinel-83b0";
const REDIRECT_ABROAD: &[(&str, &str)] = &[(
    "location",
    "http://peer-sentinel-83b0.test/peer-sentinel-83b0",
)];
const REDIRECT_HERE: &[(&str, &str)] = &[("location", "/peer-sentinel-83b0")];
/// A part of every name in this test.
const NAME: &str = "name-sentinel-5d1e";

fn provider() -> Arc<MockIdentityResolver> {
    let user = UserInfo::new(USER, TENANT)
        .with_username(NAME)
        .with_first_name(NAME)
        .with_last_name(NAME)
        .with_display_name(NAME)
        .with_email(format!("{NAME}@example.com"));
    Arc::new(MockIdentityResolver::new(
        TestRecords::new()
            .with_users([user])
            .with_viewers([TestViewer::new(VIEWER, TENANT).with_verification()]),
    ))
}

/// A service directory that gives these answers one after the other.
struct InTurn([Option<String>; 3], AtomicUsize);

#[async_trait]
impl EndpointResolver for InTurn {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        let turn = self.1.fetch_add(1, Ordering::SeqCst);
        Ok(self.0[turn % self.0.len()].clone())
    }
}

/// A log writer into memory.
struct Memory(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Memory {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_log_line_has_a_user_a_name_or_text_of_a_peer() {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&buffer);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || Memory(Arc::clone(&writer)))
        .finish();
    let _scoped = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    // An event of each of two targets: the capture has no filter by target.
    tracing::info!(target: "control_sdk", "capture-control-sdk");
    tracing::info!(target: "control_http", "capture-control-http");

    let service = provider();
    let endpoint = serve(&service).await;
    for (name, client) in clients(&endpoint) {
        let found = client.get_users(viewer(), users()).await.expect(name);
        assert_eq!(found.users[0].username.as_deref(), Some(NAME));
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        assert!(answer.expect(name).in_tenant);
    }
    service.fail_with(CanonicalError::internal(SENTINEL).create());
    for (name, client) in clients(&endpoint) {
        errors(&client, &viewer(), name).await;
    }
    for status in [200, 206, 400, 401, 404, 500, 502, 503, 504] {
        let (endpoint, _) = peer(status, &[("retry-after", "3")], SENTINEL).await;
        for (name, client) in clients(&endpoint) {
            for err in errors(&client, &viewer(), name).await {
                assert!(!format!("{err:?}").contains(SENTINEL), "{status}, {name}");
            }
        }
    }

    // The `Location` of a redirect is text of the peer too.
    for location in [REDIRECT_ABROAD, REDIRECT_HERE] {
        let (endpoint, _) = peer(307, location, "").await;
        for (name, client) in clients(&endpoint) {
            errors(&client, &viewer(), name).await;
        }
    }

    // Plain text, and the client wants TLS: at one endpoint, and at two that the service
    // directory names in turn, with none now and then.
    let (other, _) = peer(200, &[], "").await;
    let in_turn = InTurn(
        [Some(endpoint.clone()), Some(other), None],
        AtomicUsize::new(0),
    );
    let directories: [Arc<dyn EndpointResolver>; 2] =
        [Arc::new(Fixed(endpoint)), Arc::new(in_turn)];
    for directory in directories {
        let refused: Client = Arc::new(IdentityResolverApiRestResolvingClient::new(
            directory,
            GEAR,
            ClientTuning::default(),
        ));
        for _ in 0..6 {
            errors(&refused, &viewer(), "plain text").await;
        }
    }

    let log = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
    let warnings = log.matches("require_tls").count();
    assert_eq!(
        warnings, 2,
        "one for each client, and not one for each call or each endpoint"
    );
    for control in [
        "control_sdk: capture-control-sdk",
        "control_http: capture-control-http",
    ] {
        assert!(
            log.contains(control),
            "the capture has the event of {control}"
        );
    }
    assert!(
        log.contains("IdentityResolverApiRest"),
        "the spans of the clients are in the capture"
    );
    assert!(!log.contains(SENTINEL), "text of a peer is in the log");
    assert!(!log.contains(NAME), "a name is in the log");
    assert!(
        !log.contains(BEARER) && !log.contains(TOKEN),
        "a credential"
    );
    // The middleware of the server is in this process too. It names the viewer of each
    // authenticated request, for every gear of the platform.
    let of_the_host = "toolkit_http_middleware::auth: authentication succeeded";
    let ours: Vec<_> = log.lines().filter(|l| !l.contains(of_the_host)).collect();
    let ours = ours.join("\n");
    for (person, log) in [(USER.0, &log), (VIEWER, &ours)] {
        assert!(!log.contains(&person.to_string()), "a user is in the log");
        assert!(!log.contains(&person.simple().to_string()));
    }
}
