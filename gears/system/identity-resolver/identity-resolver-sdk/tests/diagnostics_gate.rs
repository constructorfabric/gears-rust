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
    BEARER, Client, Fixed, GEAR, TENANT, TOKEN, USER, VIEWER, both, clients, clients_with_provider,
    ctx, direct, directories, directory_errors, errors, groups, in_tenant, peer, users, viewer,
};
use identity_resolver_sdk::testing::{
    MockIdentityDirectory, MockIdentityResolver, TestDirectory, TestViewer,
};
use identity_resolver_sdk::{GroupInfo, IdentityResolverApiRestResolvingClient, UserInfo};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{CredentialState, InternalTokenProvider};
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

fn directory() -> Arc<MockIdentityDirectory> {
    let user = UserInfo::new(USER, TENANT)
        .with_username(NAME)
        .with_first_name(NAME)
        .with_last_name(NAME)
        .with_display_name(NAME)
        .with_email(format!("{NAME}@example.com"));
    Arc::new(MockIdentityDirectory::new(
        TestDirectory::new()
            .with_users([user])
            .with_groups([GroupInfo::new(common::GROUP, TENANT, NAME)])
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
    for target in ["sdk", "http"] {
        tracing::info!(target, "capture-control-{target}");
    }

    let service = Arc::new(MockIdentityResolver::default());
    let directory = directory();
    let endpoint = both(&service, &directory).await;
    for (name, client) in clients(&endpoint) {
        let answer = client.get_direct_group_ids(ctx(), direct()).await;
        answer.expect(name);
    }
    for (name, client) in directories(&endpoint) {
        let found = client.get_users(viewer(), users()).await.expect(name);
        assert_eq!(found.users[0].username.as_deref(), Some(NAME));
        let found = client.get_groups(viewer(), groups()).await.expect(name);
        assert_eq!(found.groups[0].name, NAME);
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        assert!(answer.expect(name).in_tenant);
    }
    service.fail_with(CanonicalError::internal(SENTINEL).create());
    directory.fail_with(CanonicalError::internal(SENTINEL).create());
    for (name, client) in clients(&endpoint) {
        errors(&client, name).await;
    }
    for (name, client) in directories(&endpoint) {
        directory_errors(&client, &viewer(), name).await;
    }
    for status in [200, 206, 400, 401, 404, 500, 502, 503, 504] {
        let (endpoint, _) = peer(status, &[("retry-after", "3")], SENTINEL).await;
        for (name, client) in clients(&endpoint) {
            for err in errors(&client, name).await {
                assert!(!format!("{err:?}").contains(SENTINEL), "{status}, {name}");
            }
        }
        for (name, client) in directories(&endpoint) {
            for err in directory_errors(&client, &viewer(), name).await {
                assert!(!format!("{err:?}").contains(SENTINEL), "{status}, {name}");
            }
        }
    }

    // The `Location` of a redirect is text of the peer too.
    for location in [REDIRECT_ABROAD, REDIRECT_HERE] {
        let (endpoint, _) = peer(307, location, "").await;
        for (name, client) in clients(&endpoint) {
            errors(&client, name).await;
        }
        for (name, client) in directories(&endpoint) {
            directory_errors(&client, &viewer(), name).await;
        }
    }

    let refused: Client = Arc::new(IdentityResolverApiRestResolvingClient::new(
        Arc::new(Fixed(endpoint.clone())),
        GEAR,
        ClientTuning::default(),
    ));
    for _ in 0..3 {
        errors(&refused, "plain text").await;
    }

    let broken = || CredentialState::Unavailable("the-file-is-empty".into());
    for (name, client) in clients_with_provider(&endpoint, Some(InternalTokenProvider::new(broken)))
    {
        for _ in 0..3 {
            errors(&client, name).await;
        }
    }

    // The service directory names two endpoints in turn, and none now and then.
    let gone = || CredentialState::Unavailable("the-file-is-gone".into());
    let (other, _) = peer(200, &[], "").await;
    let rotating: Client = Arc::new(IdentityResolverApiRestResolvingClient::new(
        Arc::new(InTurn(
            [Some(endpoint), Some(other), None],
            AtomicUsize::new(0),
        )),
        GEAR,
        ClientTuning {
            require_tls: Some(false),
            ..ClientTuning::default()
        }
        .with_internal_token_provider(Some(InternalTokenProvider::new(gone))),
    ));
    for _ in 0..6 {
        errors(&rotating, "two endpoints").await;
    }

    let log = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
    let warnings = log.matches("require_tls").count();
    assert_eq!(warnings, 1, "one warning for the refused endpoint");
    let warnings = log.matches("the-file-is-empty").count();
    assert_eq!(warnings, 2, "one for each client without a credential");
    let warnings = log.matches("the-file-is-gone").count();
    assert_eq!(
        warnings, 1,
        "one for the client, and not one for each endpoint"
    );
    assert!(log.contains("capture-control-sdk") && log.contains("capture-control-http"));
    assert!(
        log.contains("IdentityResolverApiRest") && log.contains("IdentityDirectoryApiRest"),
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
