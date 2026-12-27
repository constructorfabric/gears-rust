//! What AM asks Keycloak about one user, however many users the tenant has.
//!
//! The services of AM run over the real Keycloak plugin, and a mock stands for
//! Keycloak. The size of the tenant exists only in that mock. It can list the
//! members of the tenant group page by page, as Keycloak does, so a read that
//! falls back to the listing would work and be seen here.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use account_management::domain::error::DomainError;
use account_management::infra::storage::entity::tenant_idp_metadata;
use account_management_sdk::{IdpPluginClient, ListUsersQuery};
use async_trait::async_trait;
use credstore_sdk::{
    CredStoreClientV1, CredStoreError, GetSecretResponse, SecretRef, SecretValue, SharingMode,
    WritePrecondition,
};
use keycloak_idp_plugin::KeycloakIdpPluginGear;
use sea_orm::ActiveValue;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_db::secure::secure_insert;
use toolkit_security::SecurityContext;
use uuid::Uuid;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use common::driver_log::logged;
use common::membership::{Members, assert_fresh};
use common::{allow_all, build_services_with, empty_metadata_registry, setup_sqlite};

/// Around 10,000, where the plugin gives up on listing a tenant.
const SIZES: [u128; 3] = [9_999, 10_000, 15_000];

const REALM: &str = "platform";
const TENANT_GROUP: Uuid = Uuid::from_u128(0x6E);

fn user_number(n: u128) -> Uuid {
    Uuid::from_u128(0xC1_0000_0000 + n)
}

// ── Keycloak ─────────────────────────────────────────────────────────

/// How Keycloak says that something is not there.
fn not_found(what: &str) -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({ "error": what }))
}

/// A Keycloak whose only tenant has the users `0..users`.
async fn keycloak(tenant: Uuid, users: u128) -> MockServer {
    let server = MockServer::start().await;
    let mount = async |verb: &str, path: &str, answer: ResponseTemplate| {
        let mock = Mock::given(method(verb)).and(path_regex(path));
        mock.respond_with(answer).mount(&server).await;
    };
    let token = json!({ "access_token": "token", "expires_in": 600 });
    let token = ResponseTemplate::new(200).set_body_json(token);
    mount("POST", "/protocol/openid-connect/token$", token).await;
    mount(
        "GET",
        "^/realms/",
        ResponseTemplate::new(200).set_body_string("{}"),
    )
    .await;
    mount("POST", "/logout$", ResponseTemplate::new(204)).await;
    mount("DELETE", "/users/[^/]+$", ResponseTemplate::new(204)).await;
    let groups = json!([{ "id": TENANT_GROUP, "name": "tenant" }]);
    let groups = ResponseTemplate::new(200).set_body_json(groups);
    mount("GET", "/users/[^/]+/groups$", groups).await;

    let user = move |n: u128| {
        json!({
            "id": user_number(n),
            "username": format!("user-{n:05}"),
            "attributes": { "tenant_id": [tenant], "user_type": ["user"] },
        })
    };
    let one = move |request: &Request| {
        let id = request
            .url
            .path_segments()
            .and_then(|mut path| path.next_back());
        let id = id.and_then(|id| Uuid::parse_str(id).ok()).expect("an id");
        (0..users).find(|n| user_number(*n) == id).map_or_else(
            || not_found("User not found"),
            |n| ResponseTemplate::new(200).set_body_json(user(n)),
        )
    };
    Mock::given(method("GET"))
        .and(path_regex("/users/[^/]+$"))
        .respond_with(one)
        .mount(&server)
        .await;
    let page = move |request: &Request| {
        let number = |name: &str| -> u128 {
            let mut query = request.url.query_pairs();
            let value = query.find(|(key, _)| key == name).expect("a parameter").1;
            value.parse().expect("a number")
        };
        let first = number("first");
        let end = users.min(first + number("max"));
        let members: Vec<_> = (first..end).map(user).collect();
        ResponseTemplate::new(200).set_body_json(members)
    };
    Mock::given(method("GET"))
        .and(path_regex("/groups/[^/]+/members$"))
        .respond_with(page)
        .mount(&server)
        .await;
    server
}

/// The requests to the administration of users and groups after the first `seen`
/// ones, without the address of the realm. `seen` counts them from then on.
async fn new_requests(server: &MockServer, seen: &mut usize) -> Vec<String> {
    let requests = server.received_requests().await.expect("they are recorded");
    let below = format!("/admin/realms/{REALM}/");
    let requests = requests.iter().filter_map(|request| {
        let path = request.url.path().strip_prefix(&below)?;
        Some(format!("{} {path}", request.method))
    });
    let new: Vec<_> = requests.skip(*seen).collect();
    *seen += new.len();
    new
}

// ── The plugin ───────────────────────────────────────────────────────

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, _: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

/// The secrets of this deployment are in the configuration, so none is read
/// here.
struct NoSecrets;

#[async_trait]
impl CredStoreClientV1 for NoSecrets {
    async fn create(
        &self,
        _: &SecurityContext,
        _: &SecretRef,
        _: SecretValue,
        _: SharingMode,
    ) -> Result<(), CredStoreError> {
        unreachable!("nothing is stored")
    }

    async fn get(
        &self,
        _: &SecurityContext,
        _: &SecretRef,
    ) -> Result<Option<GetSecretResponse>, CredStoreError> {
        Ok(None)
    }

    async fn put(
        &self,
        _: &SecurityContext,
        _: &SecretRef,
        _: SecretValue,
        _: SharingMode,
        _: WritePrecondition,
    ) -> Result<(), CredStoreError> {
        unreachable!("nothing is stored")
    }

    async fn delete(
        &self,
        _: &SecurityContext,
        _: &SecretRef,
        _: WritePrecondition,
    ) -> Result<(), CredStoreError> {
        unreachable!("nothing is stored")
    }
}

/// The client that the gear of the plugin registers.
async fn plugin(server: &MockServer) -> Arc<dyn IdpPluginClient> {
    let config = Config(json!({ "config": {
        "security_context": {},
        "keycloak": {
            "base_url": server.uri(),
            "bootstrap_admin": { "client_secret": "secret" },
            "realm_admin": { "default_shared_realm_secret": "secret" },
        },
        "tenant_facade": {},
        "user_facade": {},
    }}));
    let gear = KeycloakIdpPluginGear;
    let manifest = gear.descriptor().build_gts_manifest(&config);
    let manifest = Arc::new(manifest.expect("the manifest"));
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn CredStoreClientV1>(Arc::new(NoSecrets));
    let ctx = GearCtx::new(
        "keycloak-idp-plugin",
        Uuid::new_v4(),
        Arc::new(config),
        Arc::clone(&hub),
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::clone(&manifest));
    gear.init(&ctx).await.expect("the plugin starts");

    let clients = manifest.documents().iter().filter_map(|(id, _)| {
        hub.try_get_scoped::<dyn IdpPluginClient>(&ClientScope::gts_id(id.as_ref()))
    });
    let [client] = <[_; 1]>::try_from(clients.collect::<Vec<_>>())
        .unwrap_or_else(|other| panic!("{} clients", other.len()));
    client
}

/// What the plugin has stored for the tenant when it was created.
async fn bind_tenant(m: &Members) {
    let binding = json!({
        "version": "v1",
        "realm_name": REALM,
        "realm_binding": "shared",
        "tenant_group_id": TENANT_GROUP,
        "admin_client_id": "keycloak-idp-plugin-realm-admin",
    });
    let row = tenant_idp_metadata::ActiveModel {
        tenant_id: ActiveValue::Set(m.tenant),
        metadata: ActiveValue::Set(Some(binding)),
        updated_at: ActiveValue::Set(OffsetDateTime::now_utc()),
    };
    let conn = m.harness.provider.conn().expect("conn");
    secure_insert::<tenant_idp_metadata::Entity>(row, &allow_all(), &conn)
        .await
        .expect("bind the tenant");
}

// ── The tests ────────────────────────────────────────────────────────

#[tokio::test]
async fn one_user_takes_one_point_request_whatever_the_size_of_the_tenant() {
    for size in SIZES {
        let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
        bind_tenant(&m).await;
        let server = keycloak(m.tenant, size).await;
        let idp = plugin(&server).await;
        let services = build_services_with(&m.harness, Arc::clone(&idp), empty_metadata_registry());
        let users = services.user_service;
        let members = m.service_over(idp);
        let ctx = common::ctx_for(m.tenant);
        let mut seen = 0;

        // The last one in the listing.
        let user = user_number(size - 1);
        let read = format!("GET users/{user}");

        let found = users.get_user(&ctx, m.tenant, user).await;
        assert_eq!(found.expect("the user").id, user);
        assert_eq!(
            new_requests(&server, &mut seen).await,
            std::slice::from_ref(&read),
            "{size}"
        );

        let group = m.group().await;
        assert_fresh(members.add(&ctx, m.tenant, group, user, "key").await);
        assert_eq!(m.of(group).await, [user]);
        assert_eq!(
            new_requests(&server, &mut seen).await,
            std::slice::from_ref(&read),
            "{size}"
        );

        // Nothing but the admission: the tenant has no such user.
        let absent = user_number(size);
        let deleted = users.delete_user(&ctx, m.tenant, absent).await;
        deleted.expect("nothing to do");
        let admission = format!("GET users/{absent}");
        assert_eq!(
            new_requests(&server, &mut seen).await,
            [admission],
            "{size}"
        );

        // The admission comes first. The plugin checks the user again before it
        // deletes, and that takes no listing either.
        let deleted = users.delete_user(&ctx, m.tenant, user).await;
        deleted.expect("deleted");
        let deletion = [
            read.clone(),
            read,
            format!("GET users/{user}/groups"),
            format!("POST users/{user}/logout"),
            format!("DELETE users/{user}"),
        ];
        assert_eq!(new_requests(&server, &mut seen).await, deletion, "{size}");

        // A listing would have been seen. It fails for the larger tenants.
        let listed = users.list_users(&ctx, m.tenant, ListUsersQuery::default());
        assert_eq!(listed.await.is_ok(), size < 10_000, "{size}");
        let requests = new_requests(&server, &mut seen).await;
        let listing = format!("GET groups/{TENANT_GROUP}/members");
        assert!(requests.len() > 1, "{size}: {requests:?}");
        assert!(requests.iter().all(|request| *request == listing));
    }
}

/// The token of the plugin is still good, so only the answers about the users say that
/// something is wrong. None of them says that a user is gone.
#[tokio::test]
async fn a_realm_that_is_missing_for_a_moment_takes_no_access_away() {
    let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
    bind_tenant(&m).await;
    let server = keycloak(m.tenant, 1).await;
    let idp = plugin(&server).await;
    let services = build_services_with(&m.harness, Arc::clone(&idp), empty_metadata_registry());
    let users = services.user_service;
    let ctx = common::ctx_for(m.tenant);
    let (group, user) = (m.group().await, user_number(0));
    let members = m.service_over(idp);
    assert_fresh(members.add(&ctx, m.tenant, group, user, "key").await);

    let users_of_the_realm = path_regex(format!("^/admin/realms/{REALM}/users/"));
    // Before every other answer, and for the next two requests only.
    Mock::given(users_of_the_realm)
        .respond_with(not_found("Realm not found."))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    let deleted = users.delete_user(&ctx, m.tenant, user).await;
    let read = users.get_user(&ctx, m.tenant, user).await.map(drop);

    for refused in [deleted, read] {
        assert!(
            matches!(refused, Err(DomainError::IdpUnavailable { .. })),
            "{refused:?}"
        );
    }
    assert_eq!(m.of(group).await, [user]);

    let deleted = users.delete_user(&ctx, m.tenant, user).await;
    deleted.expect("the realm is there again");
    assert!(m.of(group).await.is_empty());
}

/// The plugin says what to correct, and AM whose record it is. An operator finds the
/// one line with the other.
#[tokio::test]
async fn the_two_lines_about_an_invalid_record_have_the_same_digest() {
    let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
    bind_tenant(&m).await;
    let server = keycloak(m.tenant, 1).await;
    let idp = plugin(&server).await;
    let services = build_services_with(&m.harness, Arc::clone(&idp), empty_metadata_registry());
    let (ctx, user) = (common::ctx_for(m.tenant), user_number(0));
    let without_tenant = json!({ "id": user, "username": "user", "attributes": {} });
    Mock::given(path_regex(format!("^/admin/realms/{REALM}/users/")))
        .respond_with(ResponseTemplate::new(200).set_body_json(without_tenant))
        .with_priority(1)
        .mount(&server)
        .await;

    let read = services.user_service.get_user(&ctx, m.tenant, user);
    let (read, log) = logged(read).await;

    assert!(
        matches!(read, Err(DomainError::Internal { .. })),
        "{read:?}"
    );
    let one_line = |target: &str| {
        let [line] = log.lines_of(target)[..] else {
            panic!("one line of `{target}`, got {:?}", log.lines_of(target));
        };
        line.to_owned()
    };
    let digest = |line: &str| {
        let fields = line.split_whitespace();
        let mut of_the_reason = fields.filter(|field| field.starts_with("provider_detail_"));
        (
            of_the_reason.next().map(str::to_owned),
            of_the_reason.next().map(str::to_owned),
        )
    };
    let plugin = one_line("keycloak_idp_plugin.user_binding");
    let am = one_line("am.user.audit");
    assert!(plugin.contains("tenant_id attribute"), "{plugin}");
    assert!(!plugin.contains(&user.to_string()), "{plugin}");
    assert!(am.contains(&user.to_string()), "{am}");
    let (Some(_), Some(_)) = digest(&am) else {
        panic!("no digest in: {am}");
    };
    assert_eq!(digest(&plugin), digest(&am));
}
