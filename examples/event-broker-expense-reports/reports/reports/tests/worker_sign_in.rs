//! A worker signs each tenant's client in at the test identity provider, over
//! TLS with the CA from its configuration, and the shipped OIDC plugin
//! validates the first token.

mod common;

use std::net::TcpListener;

use event_broker_sdk::rest::RestTls;
use reports::worker::{SignInFailure, WorkerIdentityError, WorkerSignInSetupError};
use serde_json::json;
use toolkit_security::tls::{TlsBundle, TlsBundleSpec};

use common::{
    AUDIENCE, CLIENT_A, CLIENT_B, REALM, SignInFixture, TENANT_A, TENANT_B, WORKER, within,
    worker_a_secret, worker_tenant,
};

#[tokio::test]
async fn a_worker_signs_in_as_its_tenants_service_client() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in();

    let identity = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
        .await
        .expect("worker-a should sign in");
    within(identity.shutdown()).await;

    // The expiry is the issued token's; only its presence is checked here.
    assert!(
        identity.context.expires_at().is_some(),
        "{:?}",
        identity.context
    );
    let mut context =
        serde_json::to_value(&identity.context).expect("the context should serialize");
    if let Some(fields) = context.as_object_mut() {
        fields.remove("expires_at");
    }
    assert_eq!(
        (identity.tenant_id, context),
        (
            TENANT_A,
            json!({
                "subject_id": "22000000-0000-4000-8000-000000000001",
                "subject_type": WORKER,
                "subject_tenant_id": "a0000000-0000-4000-8000-000000000001",
                "token_scopes": [],
            }),
        )
    );
    assert_eq!(
        (
            fixture.idp.client_credentials_requests(CLIENT_A),
            fixture.idp.client_credentials_requests(CLIENT_B),
        ),
        (1, 0)
    );
}

#[tokio::test]
async fn a_refused_or_wrong_client_secret_fails_with_kind_refused() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in();
    let planted_secret = "planted-wrong-secret-for-worker-a";

    let wrong_secret = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, planted_secret)))
        .await
        .err();
    fixture.idp.refuse_client(CLIENT_A);
    let refused_client =
        within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
            .await
            .err();

    let refused = WorkerIdentityError {
        tenant_id: TENANT_A,
        client_id: CLIENT_A.to_owned(),
        kind: SignInFailure::Refused { status: 401 },
    };
    assert_eq!(
        (wrong_secret.clone(), refused_client.clone()),
        (Some(refused.clone()), Some(refused))
    );
    let rendered = [wrong_secret, refused_client]
        .into_iter()
        .flatten()
        .flat_map(|error| [error.to_string(), format!("{error:?}")])
        .collect::<Vec<_>>();
    assert_eq!(
        rendered
            .iter()
            .filter(|text| text.contains(planted_secret) || text.contains(worker_a_secret()))
            .collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 2);
}

#[tokio::test]
async fn an_unreachable_identity_provider_fails_with_kind_unreachable() {
    let fixture = SignInFixture::spawn().await;
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port should bind");
        listener
            .local_addr()
            .expect("a bound listener has an address")
            .port()
    };
    let sign_in = fixture.sign_in_at(
        &format!("https://127.0.0.1:{port}/realms/{REALM}"),
        AUDIENCE,
    );

    let error = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
        .await
        .err();

    assert_eq!(
        error,
        Some(WorkerIdentityError {
            tenant_id: TENANT_A,
            client_id: CLIENT_A.to_owned(),
            kind: SignInFailure::Unreachable,
        })
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 0);
}

#[tokio::test]
async fn a_token_the_authn_resolver_refuses_fails_with_kind_not_accepted() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in_at(&fixture.idp.issuer(), "another-audience");

    let error = within(sign_in.sign_in(&worker_tenant(TENANT_A, CLIENT_A, worker_a_secret())))
        .await
        .err();

    assert_eq!(
        error,
        Some(WorkerIdentityError {
            tenant_id: TENANT_A,
            client_id: CLIENT_A.to_owned(),
            kind: SignInFailure::NotAccepted,
        })
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 1);
}

/// A TLS policy that refuses the configured plaintext `broker_url` stops start-up
/// before any tenant signs in; the standalone default keeps accepting it.
#[tokio::test]
async fn a_tls_policy_that_refuses_the_broker_url_stops_start_up() {
    let fixture = SignInFixture::spawn().await;
    let trust = TlsBundle::load(
        "broker",
        TlsBundleSpec::new(None, None, Some(fixture.ca_bundle.clone())),
    )
    .unwrap_or_else(|error| panic!("the CA bundle should load as a TLS bundle: {error}"));

    let refused = fixture.sign_in().with_broker_tls(RestTls::bundle(trust));
    let Err(WorkerSignInSetupError::BrokerRefused { source }) = refused else {
        panic!("an https-only policy must refuse http://broker.example.test:8080");
    };
    let reason = source.to_string();
    assert!(reason.contains("over https"), "{reason}");
    assert!(!reason.contains("broker.example.test"), "{reason}");

    let standalone = fixture.sign_in().with_broker_tls(RestTls::default());
    assert!(standalone.is_ok(), "{:?}", standalone.err());
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 0);
}

#[tokio::test]
async fn a_token_of_another_tenant_fails_with_kind_not_accepted() {
    let fixture = SignInFixture::spawn().await;
    let sign_in = fixture.sign_in();

    let error = within(sign_in.sign_in(&worker_tenant(TENANT_B, CLIENT_A, worker_a_secret())))
        .await
        .err();

    assert_eq!(
        error,
        Some(WorkerIdentityError {
            tenant_id: TENANT_B,
            client_id: CLIENT_A.to_owned(),
            kind: SignInFailure::NotAccepted,
        })
    );
    assert_eq!(fixture.idp.client_credentials_requests(CLIENT_A), 1);
}
