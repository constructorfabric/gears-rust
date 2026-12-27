use super::*;
use crate::config::UserFacadeConfig;
use crate::domain::credstore::CredStoreReader;
use crate::domain::kc::transport::KcTransport;
use crate::domain::system_actor::build_system_ctx;
use crate::domain::test_support::{
    ConfigurableStubCS, StubCredStore, keycloak_cfg, make_metadata, noop_failure_metrics,
    noop_metadata_metrics, noop_user_metrics,
};
use crate::infra::kc_http::ReqwestKcTransport;
use account_management_sdk::idp_user::{
    IdpDeprovisionUserRequest, IdpGetUserRequest, IdpListUsersRequest, IdpNewUser,
    IdpProvisionUserRequest, IdpTenantContext, IdpUpdateUserRequest, IdpUserAttribute,
    IdpUserFilterField, IdpUserPagination, IdpUserPatch,
};
use credstore_sdk::CredStoreClientV1;
use gts::GtsTypeId;
use toolkit_odata::filter::{FilterNode, FilterOp, ODataValue};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn user_facade_cfg() -> UserFacadeConfig {
    UserFacadeConfig {
        default_user_required_actions: vec!["VERIFY_EMAIL".into()],
        list_users_page_limit_default: 50,
        list_users_page_limit_max: 200,
        session_revoke_on_deprovision: true,
        additional_user_types: Vec::new(),
    }
}

fn build_facade_with_cs(server: &MockServer, cs: Arc<dyn CredStoreClientV1>) -> UserFacade {
    build_facade_with_cs_and_cfg(server, cs, user_facade_cfg())
}

fn build_facade_with_cs_and_cfg(
    server: &MockServer,
    cs: Arc<dyn CredStoreClientV1>,
    user_cfg: UserFacadeConfig,
) -> UserFacade {
    let kc_cfg = keycloak_cfg(&server.uri());
    let realm_admin_cfg = kc_cfg.realm_admin.clone();

    let cs_reader = CredStoreReader::new(cs, build_system_ctx(Uuid::nil()));
    let transport: Arc<dyn KcTransport> = Arc::new(ReqwestKcTransport::new(reqwest::Client::new()));
    let factory = Arc::new(KeycloakAdminClientFactory::new(
        kc_cfg,
        transport,
        cs_reader,
        Arc::new(crate::domain::test_support::NoopMetrics),
    ));
    UserFacade::new(
        user_cfg,
        realm_admin_cfg,
        factory,
        Arc::new(MetadataCodec),
        noop_user_metrics(),
        noop_metadata_metrics(),
        noop_failure_metrics(),
    )
}

fn build_facade(server: &MockServer) -> UserFacade {
    build_facade_with_cs(server, Arc::new(StubCredStore))
}

fn build_facade_with_required_actions(
    server: &MockServer,
    required_actions: Vec<String>,
) -> UserFacade {
    let cfg = UserFacadeConfig {
        default_user_required_actions: required_actions,
        ..user_facade_cfg()
    };
    build_facade_with_cs_and_cfg(server, Arc::new(StubCredStore), cfg)
}

fn provision_user_req(
    tenant_id: Uuid,
    metadata: Option<serde_json::Value>,
    username: &str,
    email: Option<&str>,
) -> IdpProvisionUserRequest {
    let mut payload = IdpNewUser::new(username);
    if let Some(e) = email {
        payload = payload.with_email(e);
    }
    IdpProvisionUserRequest::new(
        IdpTenantContext::new(
            tenant_id,
            "stub-tenant",
            GtsTypeId::new("gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"),
            metadata,
        ),
        payload,
    )
}

/// Mount the realm-admin token endpoint so the factory's
/// `realm_client(...)` call succeeds. Shared/default-realm tests only
/// need this realm's endpoint; Adopted tests can call it again with
/// a different `realm_under_test`.
async fn mount_token_endpoint(server: &MockServer, realm_under_test: &str) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/realms/{realm_under_test}/protocol/openid-connect/token"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "t-realm",
            "expires_in": 600
        })))
        .mount(server)
        .await;
}

// -----------------------------------------------------------------
// Phase 12 — provision_user
// -----------------------------------------------------------------

#[tokio::test]
async fn provision_user_happy_path_default_shared_realm_returns_idp_user() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();

        // Step 4: POST /users → 201 (no body required — we re-discover
        // the UUID via the username probe).
        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        // Step 5: GET /users?username=...&exact=true → [{ id }].
        Mock::given(method("GET"))
            .and(path("/admin/realms/platform/users"))
            .and(query_param("username", "alice"))
            .and(query_param("exact", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": user_uuid.to_string()}
            ])))
            .mount(&server)
            .await;

        // Step 6: PUT /users/{user}/groups/{tenant_group} → 204.
        Mock::given(method("PUT"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/groups/{group_uuid}"
            )))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            "alice",
            Some("alice@example.com"),
        );

        let user = facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect("provision_user ok");
        assert_eq!(user.id, user_uuid);
        assert_eq!(user.username, "alice");
        assert_eq!(user.email.as_deref(), Some("alice@example.com"));
    })
    .await;
}

/// Regression for the `VERIFY_EMAIL`/`emailVerified` coupling bug.
///
/// When the operator opts users into `VERIFY_EMAIL` via
/// `default_user_required_actions`, the POST /users body MUST send
/// `emailVerified=false` — otherwise KC silently skips the action and the
/// operator-configured gate becomes a no-op. The two fields share a single
/// source of truth in [`UserFacade::create_user`].
#[tokio::test]
async fn provision_user_with_verify_email_sends_email_verified_false() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();

        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/platform/users"))
            .and(query_param("username", "alice"))
            .and(query_param("exact", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": user_uuid.to_string()}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/groups/{group_uuid}"
            )))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade_with_required_actions(&server, vec!["VERIFY_EMAIL".into()]);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            "alice",
            Some("alice@example.com"),
        );

        facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect("provision_user ok");

        let received = server.received_requests().await.unwrap();
        let post = received
            .iter()
            .find(|r| r.method.as_str() == "POST" && r.url.path() == "/admin/realms/platform/users")
            .expect("POST /users must be sent");
        let body: serde_json::Value =
            serde_json::from_slice(&post.body).expect("POST body is JSON");
        assert_eq!(
            body.get("emailVerified"),
            Some(&serde_json::Value::Bool(false)),
            "VERIFY_EMAIL in required_actions => emailVerified MUST be false",
        );
        assert_eq!(
            body.get("requiredActions"),
            Some(&serde_json::json!(["VERIFY_EMAIL"])),
            "required_actions must be forwarded verbatim",
        );
    })
    .await;
}

/// Counterpart to [`provision_user_with_verify_email_sends_email_verified_false`].
///
/// When the operator clears `default_user_required_actions` (dev/E2E
/// posture), AM is treated as authoritative for the email and the POST
/// /users body MUST send `emailVerified=true` so the password grant on
/// freshly-provisioned users works without a manual KC admin step.
#[tokio::test]
async fn provision_user_without_required_actions_sends_email_verified_true() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();

        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/platform/users"))
            .and(query_param("username", "alice"))
            .and(query_param("exact", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": user_uuid.to_string()}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/groups/{group_uuid}"
            )))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade_with_required_actions(&server, vec![]);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            "alice",
            Some("alice@example.com"),
        );

        facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect("provision_user ok");

        let received = server.received_requests().await.unwrap();
        let post = received
            .iter()
            .find(|r| r.method.as_str() == "POST" && r.url.path() == "/admin/realms/platform/users")
            .expect("POST /users must be sent");
        let body: serde_json::Value =
            serde_json::from_slice(&post.body).expect("POST body is JSON");
        assert_eq!(
            body.get("emailVerified"),
            Some(&serde_json::Value::Bool(true)),
            "empty required_actions => AM authoritative => emailVerified MUST be true",
        );
        assert_eq!(
            body.get("requiredActions"),
            Some(&serde_json::json!([])),
            "required_actions must be forwarded verbatim (empty array)",
        );
    })
    .await;
}

#[tokio::test]
async fn provision_user_in_adopted_realm_uses_openbao_ref() {
    let server = MockServer::start().await;
    mount_token_endpoint(&server, "partner-acme").await;

    let tenant_uuid = Uuid::new_v4();
    let group_uuid = Uuid::new_v4();
    let user_uuid = Uuid::new_v4();

    Mock::given(method("POST"))
        .and(path("/admin/realms/partner-acme/users"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/realms/partner-acme/users"))
        .and(query_param("username", "bob"))
        .and(query_param("exact", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": user_uuid.to_string()}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!(
            "/admin/realms/partner-acme/users/{user_uuid}/groups/{group_uuid}"
        )))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    // OpenBao stub returns the per-realm admin secret keyed by the
    // templated SecretRef.
    let cs = Arc::new(ConfigurableStubCS::with_entry(
        "keycloak-idp-realm-admin-partner-acme-secret",
        "per-realm-ra-secret",
    ));
    let facade = build_facade_with_cs(&server, cs);
    let ctx = build_system_ctx(Uuid::nil());
    let req = provision_user_req(
        tenant_uuid,
        Some(make_metadata(
            "partner-acme",
            RealmBinding::Adopted,
            group_uuid,
            Some("keycloak-idp-realm-admin-partner-acme-secret"),
        )),
        "bob",
        None,
    );

    let user = facade
        .provision_user_inner(&ctx, &req)
        .await
        .expect("provision_user ok");
    assert_eq!(user.id, user_uuid);
    assert_eq!(user.username, "bob");
    assert!(user.email.is_none());
}

#[tokio::test]
async fn provision_user_with_duplicate_username_returns_rejected() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        // POST /users → 409 Conflict (duplicate).
        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(
                ResponseTemplate::new(409).set_body_string("User exists with same username"),
            )
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            "alice",
            None,
        );

        let err = facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect_err("duplicate must error");
        // every 409 rides the typed duplicate lane. This mock
        // returns a plain-text (non-JSON) body, so the attribution is the
        // honest unattributed token, not a misread field.
        assert!(
            matches!(
                err,
                PluginError::UserOpDuplicate {
                    field: account_management_sdk::IdpUserDuplicateField::UsernameOrEmail,
                    ref detail,
                } if detail.contains("409")
            ),
            "expected UserOpDuplicate(UsernameOrEmail) with 409 detail, got {err:?}",
        );
    })
    .await;
}

/// Regression for B-H1. When KC echoes the request
/// payload back in a 4xx error body, secret-shaped strings
/// (`password=`, `client_secret=`, etc.) MUST be redacted before
/// landing in `UserOpRejected.detail` — `detail` rides downstream to
/// AM logs and may end up in user-facing error envelopes. The capture
/// path is `redact_secrets(&truncate_2kb(&body_text))`; missing
/// redaction was the round-4 finding.
#[tokio::test]
async fn provision_user_4xx_body_redacts_leaked_password() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(409).set_body_string(
                r#"{"error":"Conflict","echo":{"password":"hunter2-leak-me-not"}}"#,
            ))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            "alice",
            None,
        );

        let err = facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect_err("409 must error");
        //  moved 409s to the typed duplicate lane; the B-H1
        // redaction guarantee must hold on its `detail` all the same.
        assert!(
            matches!(
                &err,
                PluginError::UserOpDuplicate { detail, .. }
                    if !detail.contains("hunter2-leak-me-not")
                        && detail.contains("<redacted>")
            ),
            "expected UserOpDuplicate with `hunter2-leak-me-not` masked as `<redacted>` (B-H1 regression), got {err:?}",
        );
    })
    .await;
}

#[tokio::test]
async fn provision_user_with_5xx_returns_unavailable() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        // POST /users → 503 Service Unavailable.
        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            "alice",
            None,
        );

        let err = facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect_err("5xx must error");
        assert!(
            matches!(err, PluginError::UserOpUnavailable { ref detail } if detail.contains("503")),
            "expected UserOpUnavailable{{ detail contains 503 }}, got {err:?}",
        );
    })
    .await;
}

/// `add_user_to_group` returns 404 (tenant group disappeared mid-saga)
/// AFTER `create_user` succeeded → the freshly-created KC user is an
/// orphan. The facade MUST issue a best-effort `delete_user` compensation
/// and propagate the original group-add error.
///
/// Wiremock `.expect(1)` on the DELETE pins the contract: compensation
/// fires exactly once. Without the compensation logic, the test catches
/// a regression that re-introduces dangling KC users.
#[tokio::test]
async fn provision_user_orphan_compensation_calls_delete_on_group_add_failure() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();

        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/platform/users"))
            .and(query_param("username", "alice"))
            .and(query_param("exact", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": user_uuid.to_string()}
            ])))
            .mount(&server)
            .await;
        // PUT (group bind) → 404: tenant group disappeared.
        Mock::given(method("PUT"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/groups/{group_uuid}"
            )))
            .respond_with(ResponseTemplate::new(404).set_body_string("group missing"))
            .mount(&server)
            .await;
        // DELETE (compensation) → 204. `.expect(1)` is the contract:
        // compensation MUST fire exactly once on this code path.
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            "alice",
            None,
        );

        let err = facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect_err("group-add 404 must error after compensation");
        // Primary error propagated — not masked by the compensation call.
        assert!(
            matches!(err, PluginError::UserOpRejected { ref detail } if detail.contains("404")),
            "expected UserOpRejected{{ detail contains 404 }}, got {err:?}",
        );
        // wiremock's `.expect(1)` is verified on drop — the test passes
        // only if the DELETE fired exactly once.
    })
    .await;
}

/// Compensation `delete_user` itself fails → primary group-add error
/// still propagates without being masked. The "orphan-user
/// compensation FAILED" warn log path runs but doesn't change the
/// caller-visible failure (operators see the primary cause first).
#[tokio::test]
async fn provision_user_orphan_compensation_failure_does_not_mask_primary_error() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();

        Mock::given(method("POST"))
            .and(path("/admin/realms/platform/users"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/platform/users"))
            .and(query_param("username", "alice"))
            .and(query_param("exact", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": user_uuid.to_string()}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/groups/{group_uuid}"
            )))
            .respond_with(ResponseTemplate::new(404).set_body_string("group missing"))
            .mount(&server)
            .await;
        // DELETE compensation FAILS with 500 — drives the warn-level
        // "compensation FAILED" log path. The primary error must still
        // propagate verbatim. Don't `.expect(N)` — `delete_user` runs
        // through `execute_with_retry` and 5xx triggers the standard
        // retry policy, so the exact call count is policy-dependent;
        // what matters here is the propagated error.
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(500).set_body_string("kc boom"))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = provision_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            "alice",
            None,
        );

        let err = facade
            .provision_user_inner(&ctx, &req)
            .await
            .expect_err("primary group-add error must propagate even when compensation fails");
        // The primary `UserOpRejected{tenant group disappeared}` from
        // `add_user_to_group`'s 404 path is what surfaces — the 500 on
        // DELETE is logged but not raised, so the caller sees the
        // original cause.
        assert!(
            matches!(err, PluginError::UserOpRejected { ref detail } if detail.contains("404")),
            "compensation failure masked the primary error: {err:?}",
        );
    })
    .await;
}

#[tokio::test]
async fn provision_user_with_malformed_metadata_returns_rejected() {
    let server = MockServer::start().await;
    // No HTTP mocks needed — failure short-circuits before any KC call.
    let facade = build_facade(&server);
    let ctx = build_system_ctx(Uuid::nil());
    let req = provision_user_req(
        Uuid::new_v4(),
        // Garbage metadata — missing required keys.
        Some(serde_json::json!({"version": "v1", "realm_name": "platform"})),
        "alice",
        None,
    );

    let err = facade
        .provision_user_inner(&ctx, &req)
        .await
        .expect_err("malformed metadata must error");
    // The inner method propagates `MetadataDecode` verbatim so the
    // metrics adapter can observe the `version_observed` label;
    // `translate_user_op_failure` (idp_impl.rs) is what converts it to
    // `UserOpRejected{ detail: "metadata decode failed: ..." }` at the
    // outer IDP boundary. Asserting on the variant keeps this test
    // focused on the facade layer's actual contract.
    assert!(
        matches!(err, PluginError::MetadataDecode(_)),
        "expected PluginError::MetadataDecode(_), got {err:?}",
    );
}

// -----------------------------------------------------------------
// Phase 13 — deprovision_user / list_users
// -----------------------------------------------------------------

/// Build a facade with a tweaked [`UserFacadeConfig`] — Phase 13
/// tests flip `session_revoke_on_deprovision` per scenario.
fn build_facade_with_user_cfg(server: &MockServer, user_cfg: UserFacadeConfig) -> UserFacade {
    let kc_cfg = keycloak_cfg(&server.uri());
    let realm_admin_cfg = kc_cfg.realm_admin.clone();

    let cs_reader = CredStoreReader::new(Arc::new(StubCredStore), build_system_ctx(Uuid::nil()));
    let transport: Arc<dyn KcTransport> = Arc::new(ReqwestKcTransport::new(reqwest::Client::new()));
    let factory = Arc::new(KeycloakAdminClientFactory::new(
        kc_cfg,
        transport,
        cs_reader,
        Arc::new(crate::domain::test_support::NoopMetrics),
    ));
    UserFacade::new(
        user_cfg,
        realm_admin_cfg,
        factory,
        Arc::new(MetadataCodec),
        noop_user_metrics(),
        noop_metadata_metrics(),
        noop_failure_metrics(),
    )
}

/// Mount the KC `GET /admin/realms/{realm}/users/{user_uuid}` mock that
/// the binding-check step (`read_user_owner_tenant`) consumes before any
/// destructive call. Returns a minimal user representation with
/// `attributes.tenant_id = [tenant_id]` so the check accepts the binding.
///
/// Tests that need to exercise the binding-MISMATCH branch should NOT call
/// this helper — they should mount their own response (e.g. 404, or a body
/// with a different `tenant_id`) so `read_user_owner_tenant` returns
/// `Ok(None)` / `Ok(Some(other_uuid))` and the saga skips the delete.
async fn mount_user_binding_returns(
    server: &MockServer,
    realm: &str,
    user_uuid: Uuid,
    tenant_id: Uuid,
) {
    Mock::given(method("GET"))
        .and(path(format!("/admin/realms/{realm}/users/{user_uuid}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": user_uuid.to_string(),
            "attributes": {
                "tenant_id": [tenant_id.to_string()],
                "user_type": ["user"],
            },
        })))
        .mount(server)
        .await;
}

/// The answer to a read of the user's groups. Keycloak 26.2 and later gives
/// this full list whatever `first` and `max` say.
fn user_groups(group_ids: &[Uuid]) -> ResponseTemplate {
    let groups: Vec<serde_json::Value> = group_ids
        .iter()
        .map(|id| serde_json::json!({ "id": id.to_string(), "name": id.to_string() }))
        .collect();
    ResponseTemplate::new(200).set_body_json(groups)
}

/// Mount the user's groups for the membership check that `deprovision_user`
/// makes before it touches the user.
async fn mount_user_groups(server: &MockServer, user_uuid: Uuid, group_ids: &[Uuid]) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/admin/realms/platform/users/{user_uuid}/groups"
        )))
        .respond_with(user_groups(group_ids))
        .mount(server)
        .await;
}

fn deprovision_user_req(
    tenant_id: Uuid,
    metadata: Option<serde_json::Value>,
    user_id: Uuid,
) -> IdpDeprovisionUserRequest {
    IdpDeprovisionUserRequest::new(
        IdpTenantContext::new(
            tenant_id,
            "stub-tenant",
            GtsTypeId::new("gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"),
            metadata,
        ),
        user_id,
    )
}

fn list_users_req(
    tenant_id: Uuid,
    metadata: Option<serde_json::Value>,
    pagination: IdpUserPagination,
    user_id_filter: Option<Uuid>,
) -> IdpListUsersRequest {
    let mut req = IdpListUsersRequest::new(
        IdpTenantContext::new(
            tenant_id,
            "stub-tenant",
            GtsTypeId::new("gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"),
            metadata,
        ),
        pagination,
    );
    if let Some(filter) = user_id_filter {
        req = req.with_filter(FilterNode::binary(
            IdpUserFilterField::Id,
            FilterOp::Eq,
            ODataValue::Uuid(filter),
        ));
    }
    req
}

#[tokio::test]
async fn deprovision_user_happy_path_returns_ok() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_id = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        let group_id = Uuid::new_v4();
        // Binding check: GET /users/{user_uuid} returns the user with the
        // matching tenant_id attribute, so deprovision proceeds.
        mount_user_binding_returns(&server, "platform", user_uuid, tenant_id).await;
        mount_user_groups(&server, user_uuid, &[group_id]).await;
        // Session revoke disabled → no /logout mock needed.
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let user_cfg = UserFacadeConfig {
            session_revoke_on_deprovision: false,
            ..user_facade_cfg()
        };
        let facade = build_facade_with_user_cfg(&server, user_cfg);
        let ctx = build_system_ctx(Uuid::nil());
        let req = deprovision_user_req(
            tenant_id,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_id,
                None,
            )),
            user_uuid,
        );

        facade
            .deprovision_user_inner(&ctx, &req)
            .await
            .expect("deprovision_user ok");
    })
    .await;
}

#[tokio::test]
async fn deprovision_user_with_session_revoke_calls_logout_then_delete() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_id = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        let group_id = Uuid::new_v4();
        // Binding check passes (matching tenant_id) → revoke + delete proceed.
        mount_user_binding_returns(&server, "platform", user_uuid, tenant_id).await;
        mount_user_groups(&server, user_uuid, &[group_id]).await;
        // session_revoke enabled by default in `user_facade_cfg`.
        Mock::given(method("POST"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/logout"
            )))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = deprovision_user_req(
            tenant_id,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_id,
                None,
            )),
            user_uuid,
        );

        facade
            .deprovision_user_inner(&ctx, &req)
            .await
            .expect("deprovision_user ok");
        // `.expect(1)` on each mock asserts call ordering implicitly:
        // both endpoints saw exactly one request.
    })
    .await;
}

/// How Keycloak answers any request about a user that the realm does not have.
fn no_such_user() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(serde_json::json!({ "error": "User not found" }))
}

/// Answers with 404 or 410 that say nothing about the user. The first one is Keycloak's
/// for a realm that is missing or only half restored, and the others come from what
/// stands before Keycloak while it starts.
fn no_word_about_the_user() -> [(&'static str, ResponseTemplate); 7] {
    let json = |body: serde_json::Value| ResponseTemplate::new(404).set_body_json(body);
    [
        (
            "a missing realm",
            json(serde_json::json!({ "error": "Realm not found." })),
        ),
        ("no body", ResponseTemplate::new(404)),
        (
            "a page",
            ResponseTemplate::new(404).set_body_string("<h1>User not found</h1>"),
        ),
        (
            "the bare text",
            ResponseTemplate::new(404).set_body_string("User not found"),
        ),
        (
            "another field",
            json(serde_json::json!({ "message": "User not found" })),
        ),
        (
            "a list",
            json(serde_json::json!(["error", "User not found"])),
        ),
        (
            "gone",
            ResponseTemplate::new(410)
                .set_body_json(serde_json::json!({ "error": "User not found" })),
        ),
    ]
}

/// Whoever gets an `Ok` here takes the user's access away. So it needs Keycloak's own
/// word that the user is gone, in both requests that can say so.
#[tokio::test]
async fn deprovision_user_is_not_confirmed_by_any_other_404() {
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async {
        for reads_the_user in [false, true] {
            for (case, response) in no_word_about_the_user() {
                let server = MockServer::start().await;
                mount_token_endpoint(&server, "platform").await;
                let (tenant_id, user_id, group_id) =
                    (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                let user_path = format!("/admin/realms/platform/users/{user_id}");
                if reads_the_user {
                    mount_user_binding_returns(&server, "platform", user_id, tenant_id).await;
                    mount_user_groups(&server, user_id, &[group_id]).await;
                } else {
                    Mock::given(method("GET"))
                        .and(path(user_path.clone()))
                        .respond_with(response.clone())
                        .mount(&server)
                        .await;
                }
                Mock::given(method("DELETE"))
                    .and(path(user_path))
                    .respond_with(response)
                    .expect(u64::from(reads_the_user))
                    .mount(&server)
                    .await;
                let metadata = make_metadata("platform", RealmBinding::Shared, group_id, None);
                let req = deprovision_user_req(tenant_id, Some(metadata), user_id);

                let err = build_facade(&server)
                    .deprovision_user_inner(&build_system_ctx(Uuid::nil()), &req)
                    .await
                    .expect_err(case);

                assert!(
                    matches!(err, PluginError::UserOpUnavailable { .. }),
                    "{case}, reads the user: {reads_the_user}: {err:?}"
                );
            }
        }
    })
    .await;
}

#[tokio::test]
async fn deprovision_user_vendor_404_returns_ok() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_id = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        let group_id = Uuid::new_v4();
        // Binding check passes — even if a concurrent deleter races us, the
        // user still has its tenant_id attribute at this exact moment.
        // The KC-side delete then 404s because the concurrent deleter
        // already cleared the row — that is the idempotent-absent path
        // this test pins.
        mount_user_binding_returns(&server, "platform", user_uuid, tenant_id).await;
        mount_user_groups(&server, user_uuid, &[group_id]).await;
        // Logout returns 404 too (user already gone) — best-effort,
        // continues to DELETE.
        Mock::given(method("POST"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/logout"
            )))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(no_such_user())
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = deprovision_user_req(
            tenant_id,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_id,
                None,
            )),
            user_uuid,
        );

        facade
            .deprovision_user_inner(&ctx, &req)
            .await
            .expect("404 must be idempotent ok");
    })
    .await;
}

#[tokio::test]
async fn deprovision_user_5xx_returns_unavailable() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_id = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        let group_id = Uuid::new_v4();
        // Binding check passes so the failure surface is unambiguously
        // the DELETE step (not the new pre-check).
        mount_user_binding_returns(&server, "platform", user_uuid, tenant_id).await;
        mount_user_groups(&server, user_uuid, &[group_id]).await;
        // Disable session-revoke so the failure surface is unambiguously
        // the DELETE step.
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
            .mount(&server)
            .await;

        let user_cfg = UserFacadeConfig {
            session_revoke_on_deprovision: false,
            ..user_facade_cfg()
        };
        let facade = build_facade_with_user_cfg(&server, user_cfg);
        let ctx = build_system_ctx(Uuid::nil());
        let req = deprovision_user_req(
            tenant_id,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_id,
                None,
            )),
            user_uuid,
        );

        let err = facade
            .deprovision_user_inner(&ctx, &req)
            .await
            .expect_err("5xx must error");
        assert!(
            matches!(err, PluginError::UserOpUnavailable { ref detail } if detail.contains("503")),
            "expected UserOpUnavailable{{ detail contains 503 }}, got {err:?}",
        );
    })
    .await;
}

/// Regression: cross-tenant deprovision is silently skipped (no destructive
/// KC call) when the stored `tenant_id` attribute on the user does not match
/// the request's `tenant_context.tenant_id`.
///
/// This pins the security fix that closed
/// `tests/e2e/.../test_delete_user_in_wrong_tenant_rejected_for_scoped_user`
/// (e2e xfail strict). Before the fix, AM's User-resource PEP grants
/// `User.delete` on `OWNER_TENANT_ID` derived from the URL path; the IMPL
/// then forwarded `user_id` to KC without verifying the binding, so any
/// caller authorised for `User.delete` on their own tenant could delete a
/// user owned by ANY other tenant by routing through their own `tenant_id`
/// path. Users are KC-stored (`ADR-0005`) so the SQL constraint the `AuthZ`
/// resolver emits never applies — the binding check must be explicit.
///
/// What this test asserts:
///   * The KC `GET /users/{user_uuid}` mock returns a user with a `tenant_id`
///     attribute set to a UUID that DIFFERS from the request's `tenant_id`.
///   * `deprovision_user_inner` returns `Ok(())` — same shape as the genuine
///     idempotent-absent path, so AM surfaces HTTP 204 to the caller
///     (enumeration-resistant; caller cannot distinguish "wrong tenant"
///     from "already deleted").
///   * NO `DELETE /users/{user_uuid}` request is issued — the destructive
///     call is skipped entirely. `.expect(0)` on the DELETE mock fails the
///     test the moment the binding check is bypassed.
///   * NO `POST /users/{user_uuid}/logout` request either — same reason.
#[tokio::test]
async fn deprovision_user_skips_delete_when_binding_mismatches() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let user_uuid = Uuid::new_v4();
        let request_tenant_id = Uuid::new_v4();
        // Crucial: the user's stored tenant_id is DIFFERENT — this is the
        // cross-tenant scenario where alice (in request_tenant_id) is
        // trying to delete bob (owned by user_actual_tenant_id).
        let user_actual_tenant_id = Uuid::new_v4();
        assert_ne!(
            request_tenant_id, user_actual_tenant_id,
            "test setup invariant: tenants must differ"
        );
        mount_user_binding_returns(&server, "platform", user_uuid, user_actual_tenant_id).await;
        // Both destructive calls MUST NOT be issued — `.expect(0)` blows up
        // the test instantly if the binding-check skip ever regresses.
        Mock::given(method("POST"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/logout"
            )))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = deprovision_user_req(
            request_tenant_id,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
        );

        // Enumeration-resistant: Ok(()) shape — caller cannot distinguish
        // this from a real already-absent deprovision.
        facade
            .deprovision_user_inner(&ctx, &req)
            .await
            .expect("binding mismatch must return Ok (idempotent-absent shape)");
    })
    .await;
}

/// Regression companion: user absent from KC entirely (GET → 404) also
/// short-circuits to the idempotent-absent path, with no DELETE issued.
#[tokio::test]
async fn deprovision_user_skips_delete_when_user_absent_in_kc() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let user_uuid = Uuid::new_v4();
        let tenant_id = Uuid::new_v4();
        // GET /users/{uuid} → 404 (user not in KC). Binding check collapses
        // to Ok(None) which short-circuits the delete.
        Mock::given(method("GET"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(no_such_user())
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = deprovision_user_req(
            tenant_id,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
        );

        facade
            .deprovision_user_inner(&ctx, &req)
            .await
            .expect("user-absent must return Ok (idempotent-absent)");
    })
    .await;
}

/// Deprovision a user bound to the tenant by its attributes, with session
/// revocation on and Keycloak ready to accept the logout and the delete.
/// `groups_response` answers the read of the user's groups. Returns the result
/// and every Admin API request that was made, below the address of the user.
async fn deprovision_with_groups_response(
    group_id: Uuid,
    groups_response: ResponseTemplate,
) -> (Result<(), PluginError>, Vec<String>) {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::from_u128(0xAD));
        // Exactly the attributes `bind_admin_user_to_tenant` writes.
        mount_user_binding_returns(&server, "platform", user_id, tenant_id).await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_id}/groups"
            )))
            .respond_with(groups_response)
            .mount(&server)
            .await;
        for (verb, tail) in [("POST", "/logout"), ("DELETE", "")] {
            Mock::given(method(verb))
                .and(path(format!(
                    "/admin/realms/platform/users/{user_id}{tail}"
                )))
                .respond_with(ResponseTemplate::new(204))
                .mount(&server)
                .await;
        }

        let result = build_facade(&server)
            .deprovision_user_inner(
                &build_system_ctx(Uuid::nil()),
                &deprovision_user_req(
                    tenant_id,
                    Some(make_metadata(
                        "platform",
                        RealmBinding::Shared,
                        group_id,
                        None,
                    )),
                    user_id,
                ),
            )
            .await;
        let admin_calls = server
            .received_requests()
            .await
            .expect("request recording is on")
            .iter()
            .filter_map(|r| {
                let user = format!("/admin/realms/platform/users/{user_id}");
                let (_, below) = r.url.as_str().split_once(&user)?;
                Some(format!("{} {below}", r.method))
            })
            .collect();
        (result, admin_calls)
    })
    .await
}

/// The platform administrator bound at bootstrap carries the tenant's
/// attributes but never joins its group. Deleting that user cannot be undone
/// and can lock everybody out, so the attributes alone never authorize it.
#[tokio::test]
async fn deprovision_user_refuses_a_user_outside_the_tenant_group() {
    for (case, groups) in [
        ("many other groups", many_groups()),
        ("only another group", vec![Uuid::new_v4()]),
        ("no group", Vec::new()),
    ] {
        let (result, admin_calls) =
            deprovision_with_groups_response(Uuid::new_v4(), user_groups(&groups)).await;

        let err = result.expect_err(case);
        assert!(
            matches!(err, PluginError::UserOpRejected { .. }),
            "{case}: expected UserOpRejected, got {err:?}"
        );
        assert_eq!(
            admin_calls,
            ["GET ", "GET /groups"],
            "{case}: one read of the groups, neither a logout nor a delete"
        );
    }
}

/// A group read that failed says nothing about the membership. It must
/// neither refuse the user for good nor let the deletion through. That holds
/// for a 404 as well: a deletion that races another one is retried and then
/// finds no user.
#[tokio::test]
async fn deprovision_user_with_a_failed_group_read_is_unavailable() {
    for (case, response) in [
        ("5xx", ResponseTemplate::new(503)),
        ("403", ResponseTemplate::new(403)),
        ("404", ResponseTemplate::new(404)),
        (
            "not JSON",
            ResponseTemplate::new(200).set_body_string("<html>"),
        ),
        (
            "a group without an id",
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "name": "acme" }])),
        ),
    ] {
        let (result, admin_calls) =
            deprovision_with_groups_response(Uuid::new_v4(), response).await;

        let err = result.expect_err(case);
        assert!(
            matches!(err, PluginError::UserOpUnavailable { .. }),
            "{case}: expected UserOpUnavailable, got {err:?}"
        );
        assert!(
            admin_calls.iter().all(|call| call.starts_with("GET ")),
            "{case}: neither a logout nor a delete is sent, got {admin_calls:?}"
        );
    }
}

/// More groups than one page of the Admin API has by default.
fn many_groups() -> Vec<Uuid> {
    std::iter::repeat_with(Uuid::new_v4).take(150).collect()
}

#[tokio::test]
async fn deprovision_user_finds_the_tenant_group_behind_many_others_with_one_request() {
    let mut groups = many_groups();
    let group_id = Uuid::new_v4();
    groups.push(group_id);

    let (result, admin_calls) =
        deprovision_with_groups_response(group_id, user_groups(&groups)).await;

    result.expect("a member is deleted");
    assert_eq!(
        admin_calls,
        ["GET ", "GET /groups", "POST /logout", "DELETE "]
    );
}

#[tokio::test]
async fn list_users_happy_path_returns_page() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();
        let u3 = Uuid::new_v4();
        // `top = 2`, 3-member fixture (fits one page) → has_more=true after
        // the drain → next_cursor must be set.
        // Items are sorted by the default (username ASC, id ASC) client-side.
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "0"))
            // Plugin drains the full membership a page at a time, fetching
            // `list_users_page_limit_max` rows per KC call (test cfg sets it
            // to 200). Small fixtures fit in the first page, so a single
            // `first=0` call still serves the request.
            .and(query_param("max", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": u1.to_string(), "username": "alice", "email": "alice@example.com", "createdTimestamp": 1_716_400_000_000_i64},
                {"id": u2.to_string(), "username": "bob", "firstName": "Bob", "lastName": "Builder", "createdTimestamp": 1_716_400_001_000_i64},
                {"id": u3.to_string(), "username": "carol", "createdTimestamp": 1_716_400_002_000_i64},
            ])))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = list_users_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            IdpUserPagination::new(2, None).expect("valid pagination"),
            None,
        );

        let page = facade
            .list_users_inner(&ctx, &req)
            .await
            .expect("list_users ok");
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].id, u1);
        assert_eq!(page.items[0].username, "alice");
        assert_eq!(page.items[0].email.as_deref(), Some("alice@example.com"));
        assert_eq!(page.items[1].id, u2);
        assert_eq!(page.items[1].display_name.as_deref(), Some("Bob Builder"));
        assert_eq!(page.page_info.limit, 2);
        assert!(
            page.page_info.next_cursor.is_some(),
            "has_more=true must produce a next_cursor",
        );
    })
    .await;
}

#[tokio::test]
async fn list_users_with_cursor_continues_from_tiebreaker() {
    // DESIGN "Interactions & Sequences": both page requests hit KC with first=0; cursor carries
    // the last emitted user's (username, id) key tuple and client-side
    // filtering skips the already-returned users.
    //
    // Both fetches are identical (first=0&max=3), so we mount a single
    // permissive mock that returns all 3 users on every call, and rely on
    // client-side skip to produce the correct second page.
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        // Use fixed UUIDs so we can assert on the second page items.
        let u1 = Uuid::parse_str("aaaaaaaa-0000-0000-0000-000000000001").unwrap();
        let u2 = Uuid::parse_str("aaaaaaaa-0000-0000-0000-000000000002").unwrap();
        let u3 = Uuid::parse_str("aaaaaaaa-0000-0000-0000-000000000003").unwrap();

        // Single mock for both pages: KC always returns all 3 users.
        // Creation order is the REVERSE of username order, so the walk
        // proves the sort key is `username`, not `createdTimestamp`.
        // sorted order: u1("a") < u2("b") < u3("c").
        // Page 1: limit=2, no cursor → emit u1,u2; cursor encodes u2.
        // Page 2: limit=2, cursor=("b",u2) → skip u1,u2 → emit u3 only.
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "0"))
            // Plugin drains the full membership a page at a time, fetching
            // `list_users_page_limit_max` rows per KC call (test cfg sets it
            // to 200). Small fixtures fit in the first page, so a single
            // `first=0` call still serves the request.
            .and(query_param("max", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": u3.to_string(), "username": "c", "createdTimestamp": 1000_i64},
                {"id": u2.to_string(), "username": "b", "createdTimestamp": 2000_i64},
                {"id": u1.to_string(), "username": "a", "createdTimestamp": 3000_i64},
            ])))
            .expect(2) // page 1 + page 2 each call the same endpoint
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let metadata = Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            group_uuid,
            None,
        ));

        // Page 1.
        let req1 = list_users_req(
            tenant_uuid,
            metadata.clone(),
            IdpUserPagination::new(2, None).expect("valid pagination"),
            None,
        );
        let page1 = facade
            .list_users_inner(&ctx, &req1)
            .await
            .expect("page 1 ok");
        assert_eq!(page1.items.len(), 2);
        assert_eq!(page1.items[0].id, u1);
        assert_eq!(page1.items[1].id, u2);
        let cursor = page1
            .page_info
            .next_cursor
            .clone()
            .expect("page 1 produced cursor");

        // Verify cursor encodes u2's key tuple under the default order.
        let decoded = UserFacade::decode_cursor(&cursor, &default_order()).expect("cursor decodes");
        assert_eq!(decoded.last_key, vec!["b".to_owned(), u2.to_string()]);

        // Page 2 — re-issue with cursor; client-side skip removes u1,u2.
        let req2 = list_users_req(
            tenant_uuid,
            metadata,
            IdpUserPagination::new(2, Some(cursor)).expect("valid pagination"),
            None,
        );
        let page2 = facade
            .list_users_inner(&ctx, &req2)
            .await
            .expect("page 2 ok");
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].id, u3);
        assert!(
            page2.page_info.next_cursor.is_none(),
            "last page must not produce a next_cursor",
        );
    })
    .await;
}

#[tokio::test]
async fn list_users_cursor_filter_mismatch_returns_rejected() {
    let server = MockServer::start().await;
    // No KC mocks needed — failure short-circuits before fetching members.

    // Encode a cursor whose `filter_hash` was computed against
    // `user_id_filter = Some(filter_a)`; the request will then ask
    // with `user_id_filter = Some(filter_b)`.
    let tenant_uuid = Uuid::new_v4();
    let filter_a = Uuid::new_v4();
    let filter_b = Uuid::new_v4();
    let group_uuid = Uuid::new_v4();
    let stale_cursor = UserFacade::encode_cursor(
        &ListUsersCursor {
            filter_hash: UserFacade::filter_hash(
                tenant_uuid,
                "platform",
                Some(filter_a),
                &StringMatcher::Always,
            ),
            last_key: vec!["alice".into(), filter_a.to_string()],
            truncated: Vec::new(),
        },
        &default_order(),
    );

    let facade = build_facade(&server);
    let ctx = build_system_ctx(Uuid::nil());
    let req = list_users_req(
        tenant_uuid,
        Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            group_uuid,
            None,
        )),
        IdpUserPagination::new(2, Some(stale_cursor)).expect("valid pagination"),
        Some(filter_b),
    );

    let err = facade
        .list_users_inner(&ctx, &req)
        .await
        .expect_err("filter mismatch must error");
    assert!(
        matches!(err, PluginError::UserOpRejected { ref detail } if detail == "invalid cursor"),
        "expected UserOpRejected{{ detail == 'invalid cursor' }}, got {err:?}",
    );
}

#[tokio::test]
async fn list_users_5xx_returns_unavailable() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = list_users_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            IdpUserPagination::default(),
            None,
        );

        let err = facade
            .list_users_inner(&ctx, &req)
            .await
            .expect_err("5xx must error");
        assert!(
            matches!(err, PluginError::UserOpUnavailable { ref detail } if detail.contains("503")),
            "expected UserOpUnavailable{{ detail contains 503 }}, got {err:?}",
        );
    })
    .await;
}

// -----------------------------------------------------------------
// Tasks 8+9 — cursor codec round-trips and list_users tiebreaker
// -----------------------------------------------------------------

// The plugin only emits a cursor when `has_more=true`, which means at
// least one row was emitted and its key tuple is known. The "first
// page" case is "no cursor at all" — covered implicitly by every test
// that calls `list_users_inner` without a cursor.

/// Effective order for a request that carries no `order`.
fn default_order() -> ListUsersOrder {
    ListUsersOrder::resolve(None).expect("default order is supported")
}

#[test]
fn cursor_round_trip_with_tiebreaker() {
    let c = ListUsersCursor {
        filter_hash: "abc123".into(),
        last_key: vec![
            "alice".into(),
            "9c4a6b2e-0000-0000-0000-000000000001".into(),
        ],
        truncated: Vec::new(),
    };
    let encoded = UserFacade::encode_cursor(&c, &default_order());
    let decoded = UserFacade::decode_cursor(&encoded, &default_order()).expect("decodes");
    assert_eq!(decoded, c);
}

/// `CursorV1` envelope is wire-compatible with `toolkit_odata::CursorV1`:
/// the AM handler `lower_odata_to_list_users_query` MUST be able to
/// parse our cursor through the same `CursorV1::decode` path it uses
/// for tenant `list_children`. Verify the plugin's emitted cursor
/// decodes cleanly as `CursorV1` and carries the documented
/// `(o, s, d)` triple plus the `(username, id)` key tuple.
#[test]
fn cursor_wire_shape_is_cursor_v1_compatible() {
    use toolkit_odata::{CursorV1, SortDir};
    let c = ListUsersCursor {
        filter_hash: "abc123".into(),
        last_key: vec![
            "alice".into(),
            "9c4a6b2e-0000-0000-0000-000000000001".into(),
        ],
        truncated: Vec::new(),
    };
    let encoded = UserFacade::encode_cursor(&c, &default_order());
    let parsed = CursorV1::decode(&encoded).expect("encoded cursor MUST be a valid CursorV1");
    assert_eq!(parsed.o, SortDir::Asc);
    assert_eq!(parsed.s, "+username,+id");
    assert_eq!(parsed.d, "fwd");
    assert_eq!(parsed.f.as_deref(), Some("abc123"));
    assert_eq!(parsed.k, c.last_key);
}

/// The order a cursor pins is caller input to AM: on a continuation
/// request the users handler recovers it from `s` and refuses any field
/// outside `IdpUserFilterField` with a 400. Every order the plugin can
/// emit must therefore name allow-listed fields only — `created_at`
/// pinned here broke paging past page 1.
#[test]
fn cursor_order_pin_names_only_allow_listed_fields() {
    use toolkit_odata::{CursorV1, ODataOrderBy, OrderKey, SortDir};
    let allowed: Vec<&str> = IdpUserFilterField::FIELDS
        .iter()
        .map(FilterField::name)
        .collect();
    let mut orders = vec![None];
    for field in IdpUserFilterField::FIELDS {
        for dir in [SortDir::Asc, SortDir::Desc] {
            orders.push(Some(ODataOrderBy(vec![OrderKey {
                field: field.name().to_owned(),
                dir,
            }])));
        }
    }
    for requested in orders {
        let order = ListUsersOrder::resolve(requested.as_ref()).expect("allow-listed order");
        let encoded = UserFacade::encode_cursor(
            &ListUsersCursor {
                filter_hash: "abc123".into(),
                last_key: vec![String::new(); order.keys.len()],
                truncated: Vec::new(),
            },
            &order,
        );
        let parsed = CursorV1::decode(&encoded).expect("valid CursorV1");
        let recovered = ODataOrderBy::from_signed_tokens(&parsed.s).expect("signed tokens parse");
        for key in &recovered.0 {
            assert!(
                allowed.contains(&key.field.as_str()),
                "cursor for {requested:?} pins `{}`, which AM rejects (allowed: {allowed:?})",
                key.field,
            );
        }
        assert_eq!(
            recovered.0.last().map(|k| k.field.as_str()),
            Some("id"),
            "the pinned order must end in the `id` tiebreaker",
        );
    }
}

/// Cursors emitted under one `(o, s)` order-pin MUST be rejected
/// when sent back with a different order shape. Forging a `CursorV1`
/// with the wrong `s` (e.g. another endpoint's cursor accidentally
/// reused) surfaces as `UserOpRejected("invalid cursor")`.
#[test]
fn cursor_decode_rejects_mismatched_order_pin() {
    use toolkit_odata::{CursorV1, SortDir};
    let forged = CursorV1 {
        k: vec!["alice".into(), Uuid::nil().to_string()],
        o: SortDir::Desc,          // mismatched
        s: "-username,+id".into(), // mismatched
        f: Some("abc123".into()),
        d: "fwd".into(),
    }
    .encode()
    .expect("forged cursor encodes");
    let err = UserFacade::decode_cursor(&forged, &default_order())
        .expect_err("mismatched order rejected");
    assert!(matches!(err, PluginError::UserOpRejected { .. }));
}

/// A cursor minted by a build that pinned the fixed
/// `(createdTimestamp ASC, id ASC)` order carries a creation-time
/// position, which is meaningless in a `username` walk. Reject it as
/// `invalid cursor` so the caller restarts instead of skipping rows.
#[test]
fn cursor_decode_rejects_created_at_order_pin() {
    use toolkit_odata::{CursorV1, SortDir};
    let stale = CursorV1 {
        k: vec!["1716400000000".into(), Uuid::nil().to_string()],
        o: SortDir::Asc,
        s: "+created_at,+id".into(),
        f: Some("abc123".into()),
        d: "fwd".into(),
    }
    .encode()
    .expect("stale cursor encodes");
    let err = UserFacade::decode_cursor(&stale, &default_order())
        .expect_err("created_at order pin rejected");
    assert!(matches!(err, PluginError::UserOpRejected { .. }));
}

/// `CursorV1` with absent `f` (no filter context) is structurally
/// invalid for our envelope — the plugin always sets a filter hash
/// (even for "no filter" requests, it hashes the `tenant_id` +
/// `realm_name` + empty filter set). Reject so a hand-rolled or
/// foreign cursor doesn't silently bypass filter-pinning.
#[test]
fn cursor_decode_rejects_missing_filter_hash() {
    use toolkit_odata::{CursorV1, SortDir};
    let forged = CursorV1 {
        k: vec!["alice".into(), Uuid::nil().to_string()],
        o: SortDir::Asc,
        s: "+username,+id".into(),
        f: None, // missing
        d: "fwd".into(),
    }
    .encode()
    .expect("forged cursor encodes");
    let err = UserFacade::decode_cursor(&forged, &default_order()).expect_err("missing f rejected");
    assert!(matches!(err, PluginError::UserOpRejected { .. }));
}

#[tokio::test]
async fn list_users_emits_cursor_when_more_results_exist() {
    use uuid::uuid;
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        // limit=2, 3-member fixture (fits one page) → has_more=true.
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "0"))
            // Plugin drains the full membership a page at a time, fetching
            // `list_users_page_limit_max` rows per KC call (test cfg sets it
            // to 200). Small fixtures fit in the first page, so a single
            // `first=0` call still serves the request.
            .and(query_param("max", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "9c4a6b2e-0000-0000-0000-000000000001", "username": "u1", "createdTimestamp": 1_716_400_000_000_i64},
                {"id": "9c4a6b2e-0000-0000-0000-000000000002", "username": "u2", "createdTimestamp": 1_716_400_001_000_i64},
                {"id": "9c4a6b2e-0000-0000-0000-000000000003", "username": "u3", "createdTimestamp": 1_716_400_002_000_i64},
            ])))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = list_users_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            IdpUserPagination::new(2, None).expect("valid pagination"),
            None,
        );

        let page = facade.list_users_inner(&ctx, &req).await.expect("ok");
        assert_eq!(page.items.len(), 2, "must emit exactly limit=2 items");
        assert!(
            page.page_info.next_cursor.is_some(),
            "next_cursor must be set when more results exist",
        );
        let next = UserFacade::decode_cursor(
            page.page_info.next_cursor.as_ref().unwrap(),
            &default_order(),
        )
        .expect("decodes");
        assert_eq!(
            next.last_key,
            vec![
                "u2".to_owned(),
                uuid!("9c4a6b2e-0000-0000-0000-000000000002").to_string(),
            ],
        );
    })
    .await;
}

#[tokio::test]
async fn list_users_no_cursor_on_last_page() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        // limit=10, 2-member fixture (one short page) → has_more=false.
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "9c4a6b2e-0000-0000-0000-000000000001", "username": "u1", "createdTimestamp": 1_716_400_000_000_i64},
                {"id": "9c4a6b2e-0000-0000-0000-000000000002", "username": "u2", "createdTimestamp": 1_716_400_001_000_i64},
            ])))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let req = list_users_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            IdpUserPagination::new(10, None).expect("valid pagination"),
            None,
        );

        let page = facade.list_users_inner(&ctx, &req).await.expect("ok");
        assert_eq!(page.items.len(), 2);
        assert!(
            page.page_info.next_cursor.is_none(),
            "next_cursor must be None on last page",
        );
    })
    .await;
}

#[tokio::test]
async fn list_users_drains_members_past_first_page() {
    // regression: a member KC orders past the first members page
    // must still be reachable via pagination. With
    // `list_users_page_limit_max = 2` the facade pages the group in windows
    // of 2; the third member lives in the SECOND KC window (first=2). The
    // pre-fix single-window fetch (first=0 only) dropped it from every page
    // — create-then-list returned 201 yet the user never appeared.
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let tenant_uuid = Uuid::new_v4();
        let group_uuid = Uuid::new_v4();
        let u1 = Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000001").unwrap();
        let u2 = Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000002").unwrap();
        let u3 = Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000003").unwrap();

        // First window (first=0, full page of 2) → drain continues.
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "0"))
            .and(query_param("max", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": u1.to_string(), "username": "u1", "createdTimestamp": 1000_i64},
                {"id": u2.to_string(), "username": "u2", "createdTimestamp": 2000_i64},
            ])))
            .mount(&server)
            .await;
        // Second window (first=2, short page of 1) → drain stops here.
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "2"))
            .and(query_param("max", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": u3.to_string(), "username": "u3", "createdTimestamp": 3000_i64},
            ])))
            .mount(&server)
            .await;

        let user_cfg = UserFacadeConfig {
            list_users_page_limit_max: 2,
            ..user_facade_cfg()
        };
        let facade = build_facade_with_user_cfg(&server, user_cfg);
        let ctx = build_system_ctx(Uuid::nil());
        let metadata = Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            group_uuid,
            None,
        ));

        // Page 1: limit clamped to 2 → [u1, u2], cursor at u2, has_more.
        let req1 = list_users_req(
            tenant_uuid,
            metadata.clone(),
            IdpUserPagination::new(10, None).expect("valid pagination"),
            None,
        );
        let page1 = facade
            .list_users_inner(&ctx, &req1)
            .await
            .expect("page 1 ok");
        assert_eq!(
            page1.items.iter().map(|u| u.id).collect::<Vec<_>>(),
            vec![u1, u2],
        );
        let cursor = page1
            .page_info
            .next_cursor
            .clone()
            .expect("page 1 produced a cursor");

        // Page 2: the second-window member MUST appear (the bug: it never did).
        let req2 = list_users_req(
            tenant_uuid,
            metadata,
            IdpUserPagination::new(10, Some(cursor)).expect("valid pagination"),
            None,
        );
        let page2 = facade
            .list_users_inner(&ctx, &req2)
            .await
            .expect("page 2 ok");
        assert_eq!(
            page2.items.iter().map(|u| u.id).collect::<Vec<_>>(),
            vec![u3],
            "member in the second KC window must be reachable via pagination",
        );
        assert!(
            page2.page_info.next_cursor.is_none(),
            "u3 is the last row - no further cursor",
        );
    })
    .await;
}

#[tokio::test]
async fn list_users_filter_finds_member_past_first_page() {
    // regression: `$filter=username eq '<name>'` must find a user
    // even when KC orders it past the first members page. The filter is
    // applied client-side over the DRAINED set, so the drain must pull the
    // second window first; the pre-fix single-window fetch returned an
    // empty result for a user that plainly exists in the group.
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        let target = Uuid::parse_str("cccccccc-0000-0000-0000-000000000003").unwrap();

        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "0"))
            .and(query_param("max", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "cccccccc-0000-0000-0000-000000000001", "username": "alice", "createdTimestamp": 1000_i64},
                {"id": "cccccccc-0000-0000-0000-000000000002", "username": "bob", "createdTimestamp": 2000_i64},
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .and(query_param("first", "2"))
            .and(query_param("max", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": target.to_string(), "username": "rty.fgh", "createdTimestamp": 3000_i64},
            ])))
            .mount(&server)
            .await;

        let user_cfg = UserFacadeConfig {
            list_users_page_limit_max: 2,
            ..user_facade_cfg()
        };
        let facade = build_facade_with_user_cfg(&server, user_cfg);
        let ctx = build_system_ctx(Uuid::nil());
        let req = list_users_req(
            Uuid::new_v4(),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                group_uuid,
                None,
            )),
            IdpUserPagination::new(10, None).expect("valid pagination"),
            None,
        )
        .with_filter(FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Eq,
            ODataValue::String("rty.fgh".into()),
        ));

        let page = facade
            .list_users_inner(&ctx, &req)
            .await
            .expect("list ok");
        assert_eq!(
            page.items.iter().map(|u| u.id).collect::<Vec<_>>(),
            vec![target],
            "username filter must find a member living past the first KC window",
        );
    })
    .await;
}

/// Order AM forwards on a users continuation request: recovered from the
/// cursor's `s` (the `OData` extractor rejects `cursor + $orderby`),
/// checked against the `IdpUserFilterField` allow-list exactly as the
/// users handler's `ensure_known_order_fields` does (a miss there is the
/// 400 `invalid cursor order: unknown field`), then given the `id`
/// tiebreaker the AM service appends before SPI dispatch.
fn am_continuation_order(cursor: &str) -> ODataOrderBy {
    let parsed = CursorV1::decode(cursor).expect("AM's extractor decodes the cursor");
    let order =
        ODataOrderBy::from_signed_tokens(&parsed.s).expect("AM recovers the order from `s`");
    let allowed: Vec<&str> = IdpUserFilterField::FIELDS
        .iter()
        .map(FilterField::name)
        .collect();
    for key in &order.0 {
        assert!(
            allowed.contains(&key.field.as_str()),
            "AM's users handler rejects this cursor with 400: unknown field `{}` (allowed: {allowed:?})",
            key.field,
        );
    }
    order.ensure_tiebreaker("id", SortDir::Asc)
}

/// Walk every page the way AM drives the plugin: page 1 with the order
/// AM injects, each later page with the order AM recovers from the
/// previous `next_cursor`. Returns the ids in visit order plus every
/// cursor's `s` pin.
async fn walk_like_am(
    facade: &UserFacade,
    tenant_id: Uuid,
    metadata: Option<serde_json::Value>,
    top: u32,
    first_order: ODataOrderBy,
) -> (Vec<Uuid>, Vec<String>) {
    let ctx = build_system_ctx(Uuid::nil());
    let mut visited = Vec::new();
    let mut pins = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let order = match cursor.as_deref() {
            Some(c) => am_continuation_order(c),
            None => first_order.clone(),
        };
        let req = list_users_req(
            tenant_id,
            metadata.clone(),
            IdpUserPagination::new(top, cursor.clone()).expect("valid pagination"),
            None,
        )
        .with_order(order);
        let page = facade
            .list_users_inner(&ctx, &req)
            .await
            .expect("every page of the walk must succeed");
        visited.extend(page.items.iter().map(|u| u.id));
        match page.page_info.next_cursor {
            Some(next) => {
                pins.push(CursorV1::decode(&next).expect("valid CursorV1").s);
                cursor = Some(next);
            }
            None => return (visited, pins),
        }
        assert!(visited.len() <= 100, "walk does not terminate");
    }
}

#[tokio::test]
async fn list_users_walk_through_am_continuation_visits_every_user() {
    // regression: the plugin pinned `+created_at,+id` in every cursor,
    // which AM's users handler rejects on the continuation request
    // (`created_at` is not an `IdpUserFilterField`), so no caller could
    // list past page 1. The walk below drives page 2+ with the order AM
    // recovers from the cursor and must reach every member exactly once,
    // in `username` order (creation order deliberately disagrees).
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        let ids: Vec<Uuid> = (1..=5)
            .map(|n| Uuid::parse_str(&format!("dddddddd-0000-0000-0000-00000000000{n}")).unwrap())
            .collect();
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": ids[3].to_string(), "username": "dave", "createdTimestamp": 1000_i64},
                {"id": ids[0].to_string(), "username": "alice", "createdTimestamp": 5000_i64},
                {"id": ids[4].to_string(), "username": "erin", "createdTimestamp": 2000_i64},
                {"id": ids[2].to_string(), "username": "carol", "createdTimestamp": 4000_i64},
                {"id": ids[1].to_string(), "username": "bob", "createdTimestamp": 3000_i64},
            ])))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let metadata = Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            group_uuid,
            None,
        ));
        // AM injects `username ASC` + the `id ASC` tiebreaker on page 1.
        let injected = ODataOrderBy(vec![OrderKey {
            field: "username".into(),
            dir: SortDir::Asc,
        }])
        .ensure_tiebreaker("id", SortDir::Asc);

        let (visited, pins) = walk_like_am(&facade, Uuid::new_v4(), metadata, 2, injected).await;
        assert_eq!(visited, ids, "every member once, in username order");
        assert_eq!(pins, vec!["+username,+id", "+username,+id"]);
    })
    .await;
}

#[tokio::test]
async fn list_users_honors_requested_order_across_pages() {
    // DESIGN "Interactions & Sequences": ordering is honored, not fixed.
    // `last_name DESC` with a tie (broken by `id ASC`) and an absent
    // value (projects as "", so it sorts last under DESC).
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        let smith_a = Uuid::parse_str("eeeeeeee-0000-0000-0000-000000000001").unwrap();
        let smith_b = Uuid::parse_str("eeeeeeee-0000-0000-0000-000000000002").unwrap();
        let jones = Uuid::parse_str("eeeeeeee-0000-0000-0000-000000000003").unwrap();
        let nameless = Uuid::parse_str("eeeeeeee-0000-0000-0000-000000000004").unwrap();
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": nameless.to_string(), "username": "a", "lastName": ""},
                {"id": jones.to_string(), "username": "b", "lastName": "Jones"},
                {"id": smith_b.to_string(), "username": "c", "lastName": "Smith"},
                {"id": smith_a.to_string(), "username": "d", "lastName": "Smith"},
            ])))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let metadata = Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            group_uuid,
            None,
        ));
        let requested = ODataOrderBy(vec![OrderKey {
            field: "last_name".into(),
            dir: SortDir::Desc,
        }])
        .ensure_tiebreaker("id", SortDir::Asc);

        let (visited, pins) = walk_like_am(&facade, Uuid::new_v4(), metadata, 1, requested).await;
        assert_eq!(visited, vec![smith_a, smith_b, jones, nameless]);
        assert_eq!(pins, vec!["-last_name,+id"; 3]);
    })
    .await;
}

#[tokio::test]
async fn list_users_rejects_order_field_outside_allow_list() {
    // DESIGN "Interactions & Sequences": a key outside
    // `IdpUserFilterField` arriving over the SPI is
    // `UnsupportedOperation` before any provider call. No KC mocks
    // are mounted — reaching KC would surface as `UserOpUnavailable`.
    let server = MockServer::start().await;
    let facade = build_facade(&server);
    let ctx = build_system_ctx(Uuid::nil());
    let req = list_users_req(
        Uuid::new_v4(),
        Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            Uuid::new_v4(),
            None,
        )),
        IdpUserPagination::new(2, None).expect("valid pagination"),
        None,
    )
    .with_order(ODataOrderBy(vec![OrderKey {
        field: "created_at".into(),
        dir: SortDir::Asc,
    }]));

    let err = facade
        .list_users_inner(&ctx, &req)
        .await
        .expect_err("created_at is not an order key");
    assert!(
        matches!(err, PluginError::UserOpUnsupported { ref detail } if detail.contains("created_at")),
        "expected UserOpUnsupported naming created_at, got {err:?}",
    );
}

#[tokio::test]
async fn list_users_rejects_cursor_issued_under_other_order() {
    // Changing the order mid-walk invalidates the cursor: its key tuple
    // is a position in the old order, not the new one.
    let server = MockServer::start().await;
    let tenant_uuid = Uuid::new_v4();
    let cursor = UserFacade::encode_cursor(
        &ListUsersCursor {
            filter_hash: UserFacade::filter_hash(
                tenant_uuid,
                "platform",
                None,
                &StringMatcher::Always,
            ),
            last_key: vec!["alice".into(), Uuid::nil().to_string()],
            truncated: Vec::new(),
        },
        &default_order(),
    );

    let facade = build_facade(&server);
    let ctx = build_system_ctx(Uuid::nil());
    let req = list_users_req(
        tenant_uuid,
        Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            Uuid::new_v4(),
            None,
        )),
        IdpUserPagination::new(2, Some(cursor)).expect("valid pagination"),
        None,
    )
    .with_order(
        ODataOrderBy(vec![OrderKey {
            field: "email".into(),
            dir: SortDir::Asc,
        }])
        .ensure_tiebreaker("id", SortDir::Asc),
    );

    let err = facade
        .list_users_inner(&ctx, &req)
        .await
        .expect_err("order drift must reject the cursor");
    assert!(
        matches!(err, PluginError::UserOpRejected { ref detail } if detail == "invalid cursor"),
        "expected UserOpRejected{{ detail == 'invalid cursor' }}, got {err:?}",
    );
}

/// `ORDER BY display_name, first_name, last_name, id` — every profile
/// key that can carry a long value, so the full tuple overflows.
fn long_profile_order() -> ODataOrderBy {
    ODataOrderBy(
        ["display_name", "first_name", "last_name"]
            .into_iter()
            .map(|field| OrderKey {
                field: field.into(),
                dir: SortDir::Asc,
            })
            .collect(),
    )
    .ensure_tiebreaker("id", SortDir::Asc)
}

#[test]
fn bounded_cursor_fits_continuation_limit_for_worst_case_keys() {
    // Every allow-listed key at once, each profile value 255 four-byte
    // chars (emoji) or 255 quotes (each JSON-escaped to two bytes): the full
    // tuple is far past `MAX_CURSOR_LEN`, so values must be cut.
    let mut keys: Vec<OrderKey> = [
        "display_name",
        "first_name",
        "last_name",
        "username",
        "email",
    ]
    .into_iter()
    .map(|field| OrderKey {
        field: field.into(),
        dir: SortDir::Desc,
    })
    .collect();
    keys.push(OrderKey {
        field: "id".into(),
        dir: SortDir::Asc,
    });
    let order = ListUsersOrder::resolve(Some(&ODataOrderBy(keys))).expect("allow-listed order");
    let id = Uuid::new_v4().to_string();
    for long in ["\u{1f600}".repeat(255), "\"".repeat(255)] {
        let last_key = vec![
            format!("{long} {long}"),
            long.clone(),
            long.clone(),
            long.clone(),
            long.clone(),
            id.clone(),
        ];
        let encoded = UserFacade::bounded_cursor("abc123", &last_key, &order);
        IdpUserPagination::new(1, Some(encoded.clone()))
            .expect("AM must accept the cursor the plugin emits");

        let decoded = UserFacade::decode_cursor(&encoded, &order).expect("decodes");
        assert_eq!(decoded.filter_hash, "abc123");
        assert!(!decoded.truncated.is_empty(), "the full tuple does not fit");
        assert!(!decoded.truncated.contains(&5), "the id value is never cut");
        assert_eq!(decoded.last_key[5], id);
        for (stored, full) in decoded.last_key.iter().zip(&last_key) {
            assert!(full.starts_with(stored.as_str()));
        }
    }
}

#[test]
fn bounded_cursor_keeps_full_key_when_it_fits() {
    let last_key = vec!["alice".to_owned(), Uuid::nil().to_string()];
    let encoded = UserFacade::bounded_cursor("abc123", &last_key, &default_order());
    assert_eq!(
        CursorV1::decode(&encoded).expect("valid CursorV1").k,
        last_key,
        "no truncation mask on a cursor that fits",
    );
}

#[test]
fn cursor_decode_rejects_malformed_truncation_mask() {
    // Default order is `(username, id)`: a mask must have one flag per
    // key, flag only `username`, and flag at least one key.
    for mask in ["01", "00", "1", "100", "x0"] {
        let forged = CursorV1 {
            k: vec!["ali".into(), Uuid::nil().to_string(), mask.into()],
            o: SortDir::Asc,
            s: "+username,+id".into(),
            f: Some("abc123".into()),
            d: "fwd".into(),
        }
        .encode()
        .expect("forged cursor encodes");
        let err = UserFacade::decode_cursor(&forged, &default_order())
            .expect_err("malformed mask rejected");
        assert!(
            matches!(err, PluginError::UserOpRejected { .. }),
            "mask {mask:?}: {err:?}"
        );
    }
}

#[tokio::test]
async fn list_users_walks_long_unicode_keys_within_cursor_limit() {
    // regression: the cursor carried every sort value in full, so long
    // CJK names across `display_name, first_name, last_name` produced a
    // ~4.3 KB `next_cursor` that AM's `IdpUserPagination::new` rejects
    // (`CursorTooLong`, max 4096) — following it returned 400. The rows
    // differ only in their last character, past the point where the
    // bounded cursor cuts `display_name`, so page 2+ must resume from
    // the cursor's row by id rather than by the truncated values.
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        let first_name = "\u{540d}".repeat(255);
        let ids: Vec<Uuid> = (1..=3)
            .map(|n| Uuid::parse_str(&format!("ffffffff-0000-0000-0000-00000000000{n}")).unwrap())
            .collect();
        // Last chars U+4E00 < U+4E01 < U+4E03 (three CJK numerals);
        // listed out of order.
        let members: Vec<serde_json::Value> = [(2, '\u{4e03}'), (0, '\u{4e00}'), (1, '\u{4e01}')]
            .into_iter()
            .map(|(idx, last_char)| {
                serde_json::json!({
                    "id": ids[idx].to_string(),
                    "username": format!("user{idx}"),
                    "firstName": first_name,
                    "lastName": format!("{}{last_char}", "\u{59d3}".repeat(254)),
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(members))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let tenant_id = Uuid::new_v4();
        let metadata = Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            group_uuid,
            None,
        ));

        let first_page = facade
            .list_users_inner(
                &build_system_ctx(Uuid::nil()),
                &list_users_req(
                    tenant_id,
                    metadata.clone(),
                    IdpUserPagination::new(1, None).expect("valid pagination"),
                    None,
                )
                .with_order(long_profile_order()),
            )
            .await
            .expect("page 1");
        let next = first_page.page_info.next_cursor.expect("more rows remain");
        assert!(next.len() <= IdpUserPagination::MAX_CURSOR_LEN);
        assert_eq!(
            CursorV1::decode(&next).expect("valid CursorV1").k.len(),
            5,
            "four key values plus the truncation mask",
        );

        // `walk_like_am` feeds every cursor through
        // `IdpUserPagination::new`, which enforces `MAX_CURSOR_LEN`.
        let (visited, pins) =
            walk_like_am(&facade, tenant_id, metadata, 1, long_profile_order()).await;
        assert_eq!(visited, ids, "every member once, in display_name order");
        assert_eq!(pins, vec!["+display_name,+first_name,+last_name,+id"; 2]);
    })
    .await;
}

#[tokio::test]
async fn list_users_truncated_cursor_without_its_row_resumes_from_stored_prefix() {
    // The cursor's row left the group between pages, so its full key is
    // gone. Rows clearly before the stored prefix stay skipped; rows
    // that extend the prefix cannot be placed and are re-emitted rather
    // than risk being skipped.
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;

        let group_uuid = Uuid::new_v4();
        let before = Uuid::new_v4();
        let equal_to_prefix = Uuid::new_v4();
        let extends_a = Uuid::new_v4();
        let extends_b = Uuid::new_v4();
        let after = Uuid::new_v4();
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group_uuid}/members"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": after.to_string(), "username": "zed"},
                {"id": extends_b.to_string(), "username": "mmmy"},
                {"id": before.to_string(), "username": "alice"},
                {"id": extends_a.to_string(), "username": "mmmx"},
                {"id": equal_to_prefix.to_string(), "username": "mmm"},
            ])))
            .mount(&server)
            .await;

        let tenant_id = Uuid::new_v4();
        let cursor = UserFacade::encode_cursor(
            &ListUsersCursor {
                filter_hash: UserFacade::filter_hash(
                    tenant_id,
                    "platform",
                    None,
                    &StringMatcher::Always,
                ),
                last_key: vec!["mmm".into(), Uuid::new_v4().to_string()],
                truncated: vec![0],
            },
            &default_order(),
        );

        let facade = build_facade(&server);
        let page = facade
            .list_users_inner(
                &build_system_ctx(Uuid::nil()),
                &list_users_req(
                    tenant_id,
                    Some(make_metadata(
                        "platform",
                        RealmBinding::Shared,
                        group_uuid,
                        None,
                    )),
                    IdpUserPagination::new(10, Some(cursor)).expect("valid pagination"),
                    None,
                ),
            )
            .await
            .expect("continuation succeeds");
        let ids: Vec<Uuid> = page.items.iter().map(|u| u.id).collect();
        assert_eq!(ids, vec![extends_a, extends_b, after]);
    })
    .await;
}

// =============================================================================
// build_string_matcher — $filter lowering tests
//
// Pins the FilterNode → StringMatcher lowering: the supported operator
// subset (`eq` / `contains` / `and` / `or` on string fields; `id eq`
// folded to `Always`) plus the UnsupportedOperation (501) surface for
// shapes the /users contract does not support. Helper-level tests (no
// wiremock) — symmetric with the `extract_id_filter` tests.
// =============================================================================

fn lit_string(v: &str) -> ODataValue {
    ODataValue::String(v.into())
}

#[test]
fn build_string_matcher_none_is_always() {
    let got = UserFacade::build_string_matcher(None).expect("no filter is valid");
    assert_eq!(got, StringMatcher::Always);
}

#[test]
fn build_string_matcher_id_only_is_always() {
    // `id eq <uuid>` is captured by `extract_id_filter`; at the top
    // level it lowers to `Always` so the string predicate is a no-op.
    let node = FilterNode::binary(
        IdpUserFilterField::Id,
        FilterOp::Eq,
        ODataValue::Uuid(Uuid::new_v4()),
    );
    let got = UserFacade::build_string_matcher(Some(&node))
        .expect("id-eq alone is supported via extract_id_filter");
    assert_eq!(got, StringMatcher::Always);
}

#[test]
fn build_string_matcher_single_eq_on_username() {
    let node = FilterNode::binary(
        IdpUserFilterField::Username,
        FilterOp::Eq,
        lit_string("alice"),
    );
    let got = UserFacade::build_string_matcher(Some(&node)).expect("supported");
    assert_eq!(
        got,
        StringMatcher::Field {
            field: IdpUserFilterField::Username,
            op: StringMatchOp::Eq,
            needle: "alice".into(),
        }
    );
}

#[test]
fn build_string_matcher_contains_on_username() {
    // `contains` is the user-search operator — previously 501.
    let node = FilterNode::binary(
        IdpUserFilterField::Username,
        FilterOp::Contains,
        lit_string("ali"),
    );
    let got = UserFacade::build_string_matcher(Some(&node)).expect("contains is supported");
    assert_eq!(
        got,
        StringMatcher::Field {
            field: IdpUserFilterField::Username,
            op: StringMatchOp::Contains,
            needle: "ali".into(),
        }
    );
}

#[test]
#[allow(clippy::panic)] // test-only assertion: panic on unsupported field reveals codegen drift
fn build_string_matcher_each_supported_string_field() {
    for field in [
        IdpUserFilterField::Username,
        IdpUserFilterField::Email,
        IdpUserFilterField::FirstName,
        IdpUserFilterField::LastName,
        IdpUserFilterField::DisplayName,
    ] {
        let node = FilterNode::binary(field, FilterOp::Eq, lit_string("v"));
        let got = UserFacade::build_string_matcher(Some(&node))
            .unwrap_or_else(|e| panic!("field {field:?} should be supported, got {e:?}"));
        assert_eq!(
            got,
            StringMatcher::Field {
                field,
                op: StringMatchOp::Eq,
                needle: "v".into(),
            },
            "field {field:?} lowered to the wrong clause"
        );
    }
}

#[test]
fn build_string_matcher_and_is_conjunction() {
    let node = FilterNode::and(vec![
        FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Eq,
            lit_string("alice"),
        ),
        FilterNode::binary(IdpUserFilterField::Email, FilterOp::Eq, lit_string("a@b")),
    ]);
    let got = UserFacade::build_string_matcher(Some(&node)).expect("supported");
    assert_eq!(
        got,
        StringMatcher::All(vec![
            StringMatcher::Field {
                field: IdpUserFilterField::Username,
                op: StringMatchOp::Eq,
                needle: "alice".into(),
            },
            StringMatcher::Field {
                field: IdpUserFilterField::Email,
                op: StringMatchOp::Eq,
                needle: "a@b".into(),
            },
        ])
    );
}

#[test]
fn build_string_matcher_or_of_contains_is_disjunction() {
    // The exact shape the Users-list search screen sends:
    // `contains(username,'a') or contains(email,'a') or contains(display_name,'a')`.
    let node = FilterNode::or(vec![
        FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Contains,
            lit_string("a"),
        ),
        FilterNode::binary(
            IdpUserFilterField::Email,
            FilterOp::Contains,
            lit_string("a"),
        ),
        FilterNode::binary(
            IdpUserFilterField::DisplayName,
            FilterOp::Contains,
            lit_string("a"),
        ),
    ]);
    let got = UserFacade::build_string_matcher(Some(&node)).expect("or of contains is supported");
    assert_eq!(
        got,
        StringMatcher::Any(vec![
            StringMatcher::Field {
                field: IdpUserFilterField::Username,
                op: StringMatchOp::Contains,
                needle: "a".into(),
            },
            StringMatcher::Field {
                field: IdpUserFilterField::Email,
                op: StringMatchOp::Contains,
                needle: "a".into(),
            },
            StringMatcher::Field {
                field: IdpUserFilterField::DisplayName,
                op: StringMatchOp::Contains,
                needle: "a".into(),
            },
        ])
    );
}

#[test]
fn build_string_matcher_id_combined_with_username_under_and() {
    // `id eq <uuid> and username eq 'alice'` → All[Always, Field(username)].
    let node = FilterNode::and(vec![
        FilterNode::binary(
            IdpUserFilterField::Id,
            FilterOp::Eq,
            ODataValue::Uuid(Uuid::new_v4()),
        ),
        FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Eq,
            lit_string("alice"),
        ),
    ]);
    let got = UserFacade::build_string_matcher(Some(&node)).expect("supported combo");
    assert_eq!(
        got,
        StringMatcher::All(vec![
            StringMatcher::Always,
            StringMatcher::Field {
                field: IdpUserFilterField::Username,
                op: StringMatchOp::Eq,
                needle: "alice".into(),
            },
        ])
    );
}

#[test]
fn build_string_matcher_rejects_id_eq_inside_or() {
    // `id` cannot be hoisted out of a disjunction → explicit 501.
    let node = FilterNode::or(vec![
        FilterNode::binary(
            IdpUserFilterField::Id,
            FilterOp::Eq,
            ODataValue::Uuid(Uuid::new_v4()),
        ),
        FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Eq,
            lit_string("alice"),
        ),
    ]);
    let err = UserFacade::build_string_matcher(Some(&node)).expect_err("id-in-or unsupported");
    assert!(matches!(err, PluginError::UserOpUnsupported { .. }));
}

#[test]
fn build_string_matcher_rejects_ne() {
    let node = FilterNode::binary(
        IdpUserFilterField::Username,
        FilterOp::Ne,
        lit_string("alice"),
    );
    let err = UserFacade::build_string_matcher(Some(&node)).expect_err("ne is unsupported");
    assert!(matches!(err, PluginError::UserOpUnsupported { .. }));
    assert!(
        err.to_string().contains("ne"),
        "detail should name op: {err}"
    );
}

#[test]
#[allow(clippy::panic)] // test-only assertion: panic on unexpected Ok signals contract drift
fn build_string_matcher_rejects_startswith_and_endswith() {
    // `contains` is now supported; the other substring ops are not.
    for op in [FilterOp::StartsWith, FilterOp::EndsWith] {
        let node = FilterNode::binary(IdpUserFilterField::Username, op, lit_string("a"));
        let Err(err) = UserFacade::build_string_matcher(Some(&node)) else {
            panic!("op {op:?} must be UnsupportedOperation")
        };
        assert!(matches!(err, PluginError::UserOpUnsupported { .. }));
    }
}

#[test]
fn build_string_matcher_rejects_in_list() {
    let node = FilterNode::InList {
        field: IdpUserFilterField::Username,
        values: vec![lit_string("alice"), lit_string("bob")],
    };
    let err = UserFacade::build_string_matcher(Some(&node)).expect_err("in unsupported");
    assert!(matches!(err, PluginError::UserOpUnsupported { .. }));
}

#[test]
fn id_set_matcher_is_exact_and_hashes_the_normalized_set() {
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let node = FilterNode::InList {
        field: IdpUserFilterField::Id,
        values: vec![
            ODataValue::Uuid(second),
            ODataValue::Uuid(first),
            ODataValue::Uuid(second),
        ],
    };
    let matcher = UserFacade::build_string_matcher(Some(&node)).expect("UUID set supported");
    assert_eq!(
        matcher,
        StringMatcher::IdSet([first, second].into_iter().collect())
    );
    let user: UserRep =
        serde_json::from_value(serde_json::json!({"id": first, "username": "alice"}))
            .expect("user");
    assert!(matcher.matches(&user));
    let unrelated: UserRep =
        serde_json::from_value(serde_json::json!({"id": Uuid::from_u128(3), "username": "alice"}))
            .expect("user");
    assert!(!matcher.matches(&unrelated));
    let reordered = StringMatcher::IdSet([second, first].into_iter().collect());
    let hash = UserFacade::filter_hash(Uuid::nil(), "platform", None, &matcher);
    assert_eq!(
        hash,
        UserFacade::filter_hash(Uuid::nil(), "platform", None, &reordered)
    );
    assert_ne!(
        hash,
        UserFacade::filter_hash(
            Uuid::nil(),
            "platform",
            None,
            &StringMatcher::IdSet([first].into_iter().collect())
        )
    );
    assert!(!StringMatcher::IdSet(std::collections::BTreeSet::new()).matches(&user));
    let and = FilterNode::and(vec![
        node.clone(),
        FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Eq,
            lit_string("bob"),
        ),
    ]);
    assert!(
        !UserFacade::build_string_matcher(Some(&and))
            .expect("AND")
            .matches(&user)
    );
    let or = FilterNode::or(vec![
        node,
        FilterNode::binary(
            IdpUserFilterField::Username,
            FilterOp::Eq,
            lit_string("bob"),
        ),
    ]);
    assert!(
        UserFacade::build_string_matcher(Some(&or))
            .expect("OR")
            .matches(&user)
    );
}

#[test]
fn id_set_matcher_refuses_non_uuid_values_without_widening_the_filter() {
    let node = FilterNode::InList {
        field: IdpUserFilterField::Id,
        values: vec![
            ODataValue::Uuid(Uuid::from_u128(1)),
            lit_string("not-a-uuid"),
        ],
    };
    assert!(matches!(
        UserFacade::build_string_matcher(Some(&node)),
        Err(PluginError::UserOpUnsupported { .. })
    ));
}

#[tokio::test]
async fn batch_user_ids_share_one_membership_read_and_exclude_unrequested_users() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let group = Uuid::new_v4();
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let absent = Uuid::from_u128(4);
        Mock::given(method("GET"))
            .and(path(format!("/admin/realms/platform/groups/{group}/members")))
            .and(query_param("first", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": first, "username": "alice", "createdTimestamp": 1000},
                {"id": second, "username": "bob", "firstName": "Bob", "lastName": "Builder", "createdTimestamp": 2000},
                {"id": Uuid::from_u128(3), "username": "unrequested", "createdTimestamp": 3000}
            ])))
            .expect(1)
            .mount(&server).await;
        let query = account_management_sdk::ListUsersQuery::with_ids([second, first, absent]).expect("batch");
        let req = list_users_req(Uuid::new_v4(), Some(make_metadata("platform", RealmBinding::Shared, group, None)), query.pagination, None)
            .with_filter(query.filter.expect("ID set"));
        let page = build_facade(&server).list_users_inner(&build_system_ctx(Uuid::nil()), &req).await.expect("batch lookup");
        assert_eq!(page.items.iter().map(|user| user.id).collect::<Vec<_>>(), [first, second]);
        assert_eq!(page.items[1].display_name.as_deref(), Some("Bob Builder"));
        assert!(page.page_info.next_cursor.is_none());
        server.verify().await;
    }).await;
}

#[tokio::test]
async fn membership_safety_cap_returns_unavailable_not_false_absence() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let group = Uuid::new_v4();
        let batch: Vec<_> = (1..=200).map(|id| serde_json::json!({"id": Uuid::from_u128(id), "username": "member", "createdTimestamp": 1000})).collect();
        Mock::given(method("GET"))
            .and(path(format!("/admin/realms/platform/groups/{group}/members")))
            .respond_with(ResponseTemplate::new(200).set_body_json(batch))
            .expect(u64::try_from(MEMBERS_DRAIN_HARD_CAP.div_ceil(200)).expect("request count"))
            .mount(&server).await;
        let query = account_management_sdk::ListUsersQuery::with_ids([Uuid::from_u128(201)]).expect("batch");
        let req = list_users_req(Uuid::new_v4(), Some(make_metadata("platform", RealmBinding::Shared, group, None)), query.pagination, None)
            .with_filter(query.filter.expect("ID set"));
        let result = build_facade(&server).list_users_inner(&build_system_ctx(Uuid::nil()), &req).await;
        assert!(matches!(result, Err(PluginError::UserOpUnavailable { .. })));
        server.verify().await;
    }).await;
}

/// ID-set cursors resume the same normalized set and refuse a changed set
/// before any provider call, even when both sets have the same cardinality.
#[tokio::test]
async fn batch_user_ids_paginate_and_pin_the_normalized_filter() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant = Uuid::new_v4();
        let group = Uuid::new_v4();
        let ids = [Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3)];
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/groups/{group}/members"
            )))
            .and(query_param("first", "0"))
            .and(query_param("max", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": ids[2], "username": "unrequested", "createdTimestamp": 500},
                {"id": ids[0], "username": "alice", "createdTimestamp": 1000},
                {"id": ids[1], "username": "bob", "createdTimestamp": 1000}
            ])))
            .expect(2)
            .mount(&server)
            .await;
        let facade = build_facade(&server);
        let ctx = build_system_ctx(tenant);
        let metadata = Some(make_metadata("platform", RealmBinding::Shared, group, None));
        let query =
            account_management_sdk::ListUsersQuery::with_ids([ids[0], ids[1]]).expect("batch");
        let first_request = list_users_req(
            tenant,
            metadata.clone(),
            IdpUserPagination::new(1, None).expect("page"),
            None,
        )
        .with_filter(query.filter.expect("ID filter"));
        let first = facade
            .list_users_inner(&ctx, &first_request)
            .await
            .expect("first page");
        assert_eq!(
            first.items.iter().map(|user| user.id).collect::<Vec<_>>(),
            [ids[0]]
        );
        let cursor = first.page_info.next_cursor.expect("continuation");

        let reordered = FilterNode::InList {
            field: IdpUserFilterField::Id,
            values: vec![
                ODataValue::Uuid(ids[1]),
                ODataValue::Uuid(ids[0]),
                ODataValue::Uuid(ids[1]),
            ],
        };
        let second_request = list_users_req(
            tenant,
            metadata.clone(),
            IdpUserPagination::new(1, Some(cursor.clone())).expect("page"),
            None,
        )
        .with_filter(reordered);
        let second = facade
            .list_users_inner(&ctx, &second_request)
            .await
            .expect("second page");
        assert_eq!(
            second.items.iter().map(|user| user.id).collect::<Vec<_>>(),
            [ids[1]]
        );
        assert!(second.page_info.next_cursor.is_none());

        let changed =
            account_management_sdk::ListUsersQuery::with_ids([ids[0], ids[2]]).expect("batch");
        let changed_request = list_users_req(
            tenant,
            metadata,
            IdpUserPagination::new(1, Some(cursor)).expect("page"),
            None,
        )
        .with_filter(changed.filter.expect("ID filter"));
        assert!(matches!(
            facade.list_users_inner(&ctx, &changed_request).await,
            Err(PluginError::UserOpRejected { .. })
        ));
    })
    .await;
}

#[test]
fn build_string_matcher_rejects_not() {
    let inner = FilterNode::binary(
        IdpUserFilterField::Username,
        FilterOp::Eq,
        lit_string("alice"),
    );
    let node = FilterNode::not(inner);
    let err = UserFacade::build_string_matcher(Some(&node)).expect_err("not unsupported");
    assert!(matches!(err, PluginError::UserOpUnsupported { .. }));
}

#[test]
fn build_string_matcher_rejects_non_string_literal_on_string_field() {
    // Username is a string field; a Uuid literal is a type mismatch the
    // AM-side validator usually catches first, but the plugin's
    // belt-and-braces check rejects it explicitly too.
    let node = FilterNode::binary(
        IdpUserFilterField::Username,
        FilterOp::Eq,
        ODataValue::Uuid(Uuid::new_v4()),
    );
    let err = UserFacade::build_string_matcher(Some(&node)).expect_err("type mismatch");
    assert!(matches!(err, PluginError::UserOpUnsupported { .. }));
}

// =============================================================================
// StringMatcher::matches — predicate evaluation tests
// =============================================================================

fn make_rep(
    id: Uuid,
    username: &str,
    email: Option<&str>,
    first: Option<&str>,
    last: Option<&str>,
) -> UserRep {
    UserRep {
        id,
        username: Some(username.into()),
        email: email.map(str::to_owned),
        first_name: first.map(str::to_owned),
        last_name: last.map(str::to_owned),
    }
}

fn eq(field: IdpUserFilterField, needle: &str) -> StringMatcher {
    StringMatcher::Field {
        field,
        op: StringMatchOp::Eq,
        needle: needle.into(),
    }
}

fn contains(field: IdpUserFilterField, needle: &str) -> StringMatcher {
    StringMatcher::Field {
        field,
        op: StringMatchOp::Contains,
        needle: needle.into(),
    }
}

#[test]
fn matches_always_matches_every_rep() {
    let rep = make_rep(Uuid::new_v4(), "alice", Some("a@b"), Some("A"), Some("B"));
    assert!(StringMatcher::Always.matches(&rep));
}

#[test]
fn matches_eq_is_case_sensitive_exact() {
    let rep = make_rep(Uuid::new_v4(), "alice", None, None, None);
    assert!(eq(IdpUserFilterField::Username, "alice").matches(&rep));
    assert!(
        !eq(IdpUserFilterField::Username, "Alice").matches(&rep),
        "eq is case-sensitive"
    );
    assert!(!eq(IdpUserFilterField::Username, "bob").matches(&rep));
}

#[test]
fn matches_contains_is_case_insensitive_substring() {
    let rep = make_rep(
        Uuid::new_v4(),
        "alice",
        Some("Alice@Example.COM"),
        None,
        None,
    );
    assert!(
        contains(IdpUserFilterField::Username, "LIC").matches(&rep),
        "case-insensitive substring on username"
    );
    assert!(
        contains(IdpUserFilterField::Email, "example").matches(&rep),
        "case-insensitive substring on email"
    );
    assert!(!contains(IdpUserFilterField::Username, "xyz").matches(&rep));
}

#[test]
fn matches_display_name_derived_from_first_and_last() {
    // `display_name` is not on UserRep — derived as `"first last"`
    // when both are present (mirrors `user_rep_to_idp_user`).
    let rep = make_rep(Uuid::new_v4(), "u", None, Some("Alice"), Some("Liddell"));
    assert!(eq(IdpUserFilterField::DisplayName, "Alice Liddell").matches(&rep));
    assert!(contains(IdpUserFilterField::DisplayName, "lid").matches(&rep));
}

#[test]
fn matches_absent_field_never_satisfies_a_clause() {
    let rep = make_rep(Uuid::new_v4(), "u", None, None, None);
    assert!(!eq(IdpUserFilterField::Email, "a@b").matches(&rep));
    assert!(!contains(IdpUserFilterField::Email, "a").matches(&rep));
}

#[test]
fn matches_all_is_conjunction() {
    let rep = make_rep(Uuid::new_v4(), "alice", Some("a@b"), None, None);
    let all_ok = StringMatcher::All(vec![
        eq(IdpUserFilterField::Username, "alice"),
        eq(IdpUserFilterField::Email, "a@b"),
    ]);
    assert!(all_ok.matches(&rep));
    let one_bad = StringMatcher::All(vec![
        eq(IdpUserFilterField::Username, "alice"),
        eq(IdpUserFilterField::Email, "other"),
    ]);
    assert!(!one_bad.matches(&rep));
}

#[test]
fn matches_any_is_disjunction_frontend_search_shape() {
    // `contains(username,'a') or contains(email,'a') or contains(display_name,'a')`.
    let search = StringMatcher::Any(vec![
        contains(IdpUserFilterField::Username, "a"),
        contains(IdpUserFilterField::Email, "a"),
        contains(IdpUserFilterField::DisplayName, "a"),
    ]);
    // Matches via email even though username/display-name lack 'a'.
    let rep = make_rep(Uuid::new_v4(), "zzz", Some("qa@x"), None, None);
    assert!(search.matches(&rep));
    // No 'a' anywhere → no match.
    let rep2 = make_rep(Uuid::new_v4(), "zzz", Some("q@x"), Some("Bob"), Some("Lee"));
    assert!(!search.matches(&rep2));
}

// =============================================================================
// filter_hash — cursor pinning extension tests
// =============================================================================

#[test]
fn filter_hash_changes_when_string_filter_added() {
    let tenant = Uuid::new_v4();
    let h0 = UserFacade::filter_hash(tenant, "platform", None, &StringMatcher::Always);
    let h1 = UserFacade::filter_hash(
        tenant,
        "platform",
        None,
        &eq(IdpUserFilterField::Username, "alice"),
    );
    assert_ne!(
        h0, h1,
        "adding a string filter MUST change the hash so the previous \
         cursor is rejected as `invalid cursor`",
    );
}

#[test]
fn filter_hash_changes_when_string_filter_value_changes() {
    let tenant = Uuid::new_v4();
    let h1 = UserFacade::filter_hash(
        tenant,
        "platform",
        None,
        &eq(IdpUserFilterField::Username, "alice"),
    );
    let h2 = UserFacade::filter_hash(
        tenant,
        "platform",
        None,
        &eq(IdpUserFilterField::Username, "bob"),
    );
    assert_ne!(h1, h2, "changing the filter value MUST change the hash");
}

#[test]
fn filter_hash_changes_when_operator_changes() {
    // A cursor minted under `username eq 'a'` must be rejected under
    // `username contains 'a'` — the op is part of the filter identity.
    let tenant = Uuid::new_v4();
    let h_eq = UserFacade::filter_hash(
        tenant,
        "platform",
        None,
        &eq(IdpUserFilterField::Username, "a"),
    );
    let h_contains = UserFacade::filter_hash(
        tenant,
        "platform",
        None,
        &contains(IdpUserFilterField::Username, "a"),
    );
    assert_ne!(h_eq, h_contains, "eq vs contains MUST change the hash");
}

#[test]
fn filter_hash_changes_between_and_and_or() {
    let tenant = Uuid::new_v4();
    let clauses = || {
        vec![
            contains(IdpUserFilterField::Username, "a"),
            contains(IdpUserFilterField::Email, "a"),
        ]
    };
    let h_and = UserFacade::filter_hash(tenant, "platform", None, &StringMatcher::All(clauses()));
    let h_or = UserFacade::filter_hash(tenant, "platform", None, &StringMatcher::Any(clauses()));
    assert_ne!(h_and, h_or, "and vs or over the same clauses MUST differ");
}

#[test]
fn filter_hash_distinguishes_some_empty_string_from_none() {
    let tenant = Uuid::new_v4();
    let h_none = UserFacade::filter_hash(tenant, "platform", None, &StringMatcher::Always);
    let h_empty = UserFacade::filter_hash(
        tenant,
        "platform",
        None,
        &eq(IdpUserFilterField::Username, ""),
    );
    assert_ne!(
        h_none, h_empty,
        "`username eq ''` and no filter MUST hash differently",
    );
}

/// `realm_name` is folded into the hash so a tenant whose realm
/// rebinds mid-pagination produces a different cursor signature —
/// `invalid cursor` reject on the continuation request, same path
/// as a filter/tenant change. Pre-CursorV1 this was an explicit
/// `decoded.realm_name != metadata.realm_name` check on the plugin
/// side; the hash fold replaces it.
#[test]
fn filter_hash_changes_when_realm_name_changes() {
    let tenant = Uuid::new_v4();
    let h_a = UserFacade::filter_hash(tenant, "platform", None, &StringMatcher::Always);
    let h_b = UserFacade::filter_hash(tenant, "partner-acme", None, &StringMatcher::Always);
    assert_ne!(
        h_a, h_b,
        "realm rebind MUST change the hash (replaces the pre-CursorV1 \
         explicit realm-name equality check)",
    );
}

// ---------------------------------------------------------------------------
// KC response classification for user-create rejections.
// ---------------------------------------------------------------------------

#[test]
fn kc_conflict_classifies_duplicate_username() {
    let body = r#"{"errorMessage":"User exists with same username"}"#;
    assert_eq!(
        classify_kc_conflict(body),
        account_management_sdk::IdpUserDuplicateField::Username
    );
}

#[test]
fn kc_conflict_classifies_duplicate_email() {
    let body = r#"{"errorMessage":"User exists with same email"}"#;
    assert_eq!(
        classify_kc_conflict(body),
        account_management_sdk::IdpUserDuplicateField::Email
    );
}

// KC's ModelDuplicateException path emits the combined constant — on
// KC 26 it is the ONLY 409 `createUser` produces directly. A message
// naming both nouns must NOT be misattributed to username (the
// contains("username") check running first).
#[test]
fn kc_conflict_combined_message_is_username_or_email() {
    let body = r#"{"errorMessage":"User exists with same username or email"}"#;
    assert_eq!(
        classify_kc_conflict(body),
        account_management_sdk::IdpUserDuplicateField::UsernameOrEmail
    );
}

// The 409 status alone is the uniqueness signal: unknown wording,
// non-JSON proxy bodies, and JSON without `errorMessage` all stay in
// the duplicate lane with the honest unattributed field — wording
// drift can degrade the field token, never the 409 status.
#[test]
fn kc_conflict_unrecognised_body_is_unattributed_duplicate() {
    use account_management_sdk::IdpUserDuplicateField as F;
    assert_eq!(
        classify_kc_conflict(r#"{"errorMessage":"Some vendor surprise"}"#),
        F::UsernameOrEmail
    );
    assert_eq!(
        classify_kc_conflict("<html>proxy error</html>"),
        F::UsernameOrEmail
    );
    assert_eq!(
        classify_kc_conflict(r#"{"error":"conflict"}"#),
        F::UsernameOrEmail
    );
}

#[test]
fn kc_password_policy_reject_both_shapes_detected() {
    // Admin user-create with embedded credential (KC errorMessage shape).
    assert!(is_kc_password_policy_reject(
        r#"{"errorMessage":"Password policy not met"}"#
    ));
    // Credential-endpoint shape (`error` = invalidPassword* constant).
    assert!(is_kc_password_policy_reject(
        r#"{"error":"invalidPasswordMinLengthMessage","error_description":"Invalid password: minimum length 12"}"#
    ));
    // errorMessage carrying the invalidPassword* constant directly.
    assert!(is_kc_password_policy_reject(
        r#"{"errorMessage":"invalidPasswordMinDigitsMessage"}"#
    ));
}

#[test]
fn kc_password_policy_ignores_other_400s() {
    assert!(!is_kc_password_policy_reject(
        r#"{"errorMessage":"unrecognized field"}"#
    ));
    assert!(!is_kc_password_policy_reject("not json"));
    assert!(!is_kc_password_policy_reject(
        r#"{"error":"unknown_error"}"#
    ));
}

// -----------------------------------------------------------------
// update_user
// -----------------------------------------------------------------

fn update_user_req(
    tenant_id: Uuid,
    metadata: Option<serde_json::Value>,
    user_id: Uuid,
    patch: IdpUserPatch,
) -> IdpUpdateUserRequest {
    IdpUpdateUserRequest::new(
        IdpTenantContext::new(
            tenant_id,
            "stub-tenant",
            GtsTypeId::new("gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"),
            metadata,
        ),
        user_id,
        patch,
    )
}

/// Mount `GET /users/{id}` returning a representation bound to
/// `bound_tenant`. Serves BOTH reads in the update saga: the binding
/// check (which needs `attributes.tenant_id`) and the post-update
/// projection (which needs the profile fields) — unknown keys are
/// ignored by each decoder.
async fn mount_user_get(
    server: &MockServer,
    user_id: Uuid,
    bound_tenant: Uuid,
    profile: serde_json::Value,
) {
    let mut body = serde_json::json!({
        "id": user_id.to_string(),
        "attributes": { "tenant_id": [bound_tenant.to_string()] },
    });
    let extra = profile.as_object().expect("profile must be a JSON object");
    let base = body.as_object_mut().expect("body is a JSON object");
    for (k, v) in extra {
        base.insert(k.clone(), v.clone());
    }
    Mock::given(method("GET"))
        .and(path(format!("/admin/realms/platform/users/{user_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn update_user_happy_path_projects_the_reread_representation() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({
                "username": "alice",
                "email": "alice@example.com",
                "firstName": "Alice",
                "lastName": "Partner",
            }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.first_name = Some(Some("Alice".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let user = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect("update_user ok");
        assert_eq!(user.id, user_uuid);
        assert_eq!(user.username, "alice");
        // The pair is projected alongside the composed display name: a
        // caller that patches `first_name` must be able to read it back.
        assert_eq!(user.first_name.as_deref(), Some("Alice"));
        assert_eq!(user.last_name.as_deref(), Some("Partner"));
        assert_eq!(user.display_name.as_deref(), Some("Alice Partner"));
    })
    .await;
}

/// Cross-tenant PATCH is the BOLA case for this endpoint: users live in
/// KC, so the `AuthZ` SQL clamp that protects AM-DB writes never sees this
/// path and the stored `tenant_id` attribute is the only defence. A user
/// bound to another tenant MUST look exactly like a missing user — a
/// distinguishable error would turn the endpoint into a cross-tenant
/// existence oracle — and no write may be issued.
#[tokio::test]
async fn update_user_cross_tenant_is_not_found_and_issues_no_write() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let caller_tenant = Uuid::new_v4();
        let owner_tenant = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        // The user exists, but belongs to a different tenant.
        mount_user_get(
            &server,
            user_uuid,
            owner_tenant,
            serde_json::json!({ "username": "victim" }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.email = Some(Some("attacker@example.com".to_owned()));
        let req = update_user_req(
            caller_tenant,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("cross-tenant update must fail");
        assert!(
            matches!(err, PluginError::UserOpNotFound { .. }),
            "cross-tenant update MUST be indistinguishable from absent, got {err:?}"
        );
        let received = server.received_requests().await.unwrap();
        assert!(
            !received.iter().any(|r| r.method.as_str() == "PUT"),
            "no write may be issued once the binding check fails"
        );
    })
    .await;
}

/// `display_name` is derived from KC's `firstName`/`lastName` pair and is
/// not a writable provider attribute, so it is refused before any KC
/// round trip rather than silently dropped.
#[tokio::test]
async fn update_user_display_name_is_refused_without_touching_kc() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.display_name = Some(Some("Alice P.".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("display_name is not writable");
        assert!(
            matches!(err, PluginError::UserOpFieldNotWritable { .. }),
            "expected FieldNotWritable(display_name), got {err:?}"
        );
        if let PluginError::UserOpFieldNotWritable { fields, .. } = &err {
            assert_eq!(*fields, vec![IdpUserAttribute::DisplayName]);
        }
        let received = server.received_requests().await.unwrap();
        assert!(
            !received
                .iter()
                .any(|r| r.url.path().contains("/admin/realms/")),
            "a statically-unwritable field must cost no KC round trip"
        );
    })
    .await;
}

/// KC's declarative user profile reports read-only attributes per field;
/// that `field` is authoritative and must reach AM as the violation
/// target so a client can disable exactly that input.
#[tokio::test]
async fn update_user_kc_read_only_field_maps_to_field_not_writable() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({ "username": "alice" }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [
                    {"field": "email", "errorMessage": "error-user-attribute-read-only"}
                ]
            })))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        // Two attributes touched, so the per-field `errors[]` entry — not
        // single-attribute inference — is what localises the failure.
        let mut patch = IdpUserPatch::new();
        patch.email = Some(Some("new@example.com".to_owned()));
        patch.first_name = Some(Some("Alice".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("read-only attribute must fail");
        assert!(
            matches!(err, PluginError::UserOpFieldNotWritable { .. }),
            "expected FieldNotWritable(email) from the per-field errors[], got {err:?}"
        );
        if let PluginError::UserOpFieldNotWritable { fields, .. } = &err {
            assert_eq!(*fields, vec![IdpUserAttribute::Email]);
        }
    })
    .await;
}

/// A clear (`Some(None)`) is sent to KC as the empty string — `null` is
/// indistinguishable from "absent" to KC and would silently no-op — while
/// untouched fields stay out of the body entirely so KC leaves them alone.
#[tokio::test]
async fn update_user_clear_sends_empty_string_and_omits_untouched_fields() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({ "username": "alice" }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.email = Some(None);
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );
        facade
            .update_user_inner(&ctx, &req)
            .await
            .expect("update_user ok");

        let received = server.received_requests().await.unwrap();
        let put = received
            .iter()
            .find(|r| r.method.as_str() == "PUT")
            .expect("PUT /users/{id} must be sent");
        let body: serde_json::Value = serde_json::from_slice(&put.body).expect("PUT body is JSON");
        assert_eq!(
            body.get("email"),
            Some(&serde_json::Value::String(String::new())),
            "a clear MUST be an empty string, not null: {body}"
        );
        assert!(
            body.get("firstName").is_none() && body.get("lastName").is_none(),
            "untouched fields MUST be absent so KC leaves them unchanged: {body}"
        );
    })
    .await;
}

/// KC can store a cleared profile field as the empty string, so the
/// post-update read may carry `""` for `email`, `firstName`, and `lastName`.
/// Every one of them MUST project as absent: a clear that reads back as `""`
/// would break the merge-patch contract that `null` removes the field.
#[tokio::test]
async fn update_user_projects_blank_profile_fields_as_absent() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({
                "username": "alice",
                "email": "",
                "firstName": "",
                "lastName": "",
            }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.email = Some(None);
        patch.first_name = Some(None);
        patch.last_name = Some(None);
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let user = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect("update_user ok");
        assert_eq!(user.email, None, "a blank email MUST project as absent");
        assert_eq!(
            user.first_name, None,
            "a blank firstName MUST project as absent"
        );
        assert_eq!(
            user.last_name, None,
            "a blank lastName MUST project as absent"
        );
        assert_eq!(
            user.display_name, None,
            "no display name can be composed from blank names"
        );
    })
    .await;
}

/// A password-only patch has no user-profile fields, so the profile PUT
/// is skipped entirely and only the credential endpoint is called.
#[tokio::test]
async fn update_user_password_only_skips_profile_put() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({ "username": "alice" }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_uuid}/reset-password"
            )))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let patch = IdpUserPatch::new().with_password("s3cret-value", true);
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );
        facade
            .update_user_inner(&ctx, &req)
            .await
            .expect("update_user ok");

        let received = server.received_requests().await.unwrap();
        let profile_puts = received
            .iter()
            .filter(|r| {
                r.method.as_str() == "PUT"
                    && r.url.path() == format!("/admin/realms/platform/users/{user_uuid}")
            })
            .count();
        assert_eq!(
            profile_puts, 0,
            "a password-only patch must not issue a profile PUT"
        );
        let reset = received
            .iter()
            .find(|r| r.url.path().ends_with("/reset-password"))
            .expect("reset-password must be called");
        let body: serde_json::Value = serde_json::from_slice(&reset.body).expect("body is JSON");
        assert_eq!(body.get("temporary"), Some(&serde_json::Value::Bool(true)));
    })
    .await;
}

/// One row of a write-failure table: a label for the assertion message,
/// the mocked KC response, and the predicate the resulting error must meet.
type WriteFailureCase = (&'static str, ResponseTemplate, fn(&PluginError) -> bool);

/// Run one `update_user` whose binding read succeeds and whose write to
/// `put_path` (relative to the user resource, `""` for the profile PUT)
/// answers with `response`, and return the resulting error.
///
/// Each call gets its own mock server, so a table of cases cannot leak
/// mounted responses into one another. The caller must already hold the
/// `TEST_REALM_ADMIN_SECRET` env var the token endpoint needs.
async fn update_user_err_for_write_response(
    put_path: &str,
    patch: IdpUserPatch,
    response: ResponseTemplate,
) -> PluginError {
    let server = MockServer::start().await;
    mount_token_endpoint(&server, "platform").await;
    let tenant_uuid = Uuid::new_v4();
    let user_uuid = Uuid::new_v4();
    mount_user_get(
        &server,
        user_uuid,
        tenant_uuid,
        serde_json::json!({ "username": "alice" }),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path(format!(
            "/admin/realms/platform/users/{user_uuid}{put_path}"
        )))
        .respond_with(response)
        .mount(&server)
        .await;

    let facade = build_facade(&server);
    let ctx = build_system_ctx(Uuid::nil());
    let req = update_user_req(
        tenant_uuid,
        Some(make_metadata(
            "platform",
            RealmBinding::Shared,
            Uuid::new_v4(),
            None,
        )),
        user_uuid,
        patch,
    );
    facade
        .update_user_inner(&ctx, &req)
        .await
        .expect_err("the mocked write failure must surface as an error")
}

/// Every non-2xx, non-401 answer to the profile `PUT /users/{id}` maps to
/// one typed failure: a concurrent delete is `NotFound` (never success), a
/// 400 that is neither a read-only nor a password-policy refusal is a
/// terminal `Rejected`, and a 5xx is the retryable `Unavailable` lane.
#[tokio::test]
async fn update_user_profile_put_failures_map_to_typed_errors() {
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async {
        let cases: [WriteFailureCase; 4] = [
            ("404 after a concurrent delete", no_such_user(), |e| {
                matches!(e, PluginError::UserOpNotFound { .. })
            }),
            ("404 of a proxy", ResponseTemplate::new(404), |e| {
                matches!(e, PluginError::UserOpUnavailable { .. })
            }),
            (
                "400 that is not a read-only refusal",
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({ "errorMessage": "invalidEmailMessage" })),
                |e| matches!(e, PluginError::UserOpRejected { .. }),
            ),
            (
                "500 from KC",
                ResponseTemplate::new(500).set_body_string("kc boom"),
                |e| matches!(e, PluginError::UserOpUnavailable { .. }),
            ),
        ];
        for (label, response, expected) in cases {
            let mut patch = IdpUserPatch::new();
            patch.first_name = Some(Some("Alice".to_owned()));
            let err = update_user_err_for_write_response("", patch, response).await;
            assert!(expected(&err), "{label}: unexpected error {err:?}");
        }
    })
    .await;
}

/// The credential write is a separate call with its own classification: a
/// policy refusal (KC's `invalidPassword*` key) is `PasswordPolicy` so AM
/// can point at the `password` field, any other 400 is `Rejected`, a
/// concurrent delete is `NotFound`, and a 5xx is `Unavailable`. No detail
/// may ever carry the plaintext that was sent.
#[tokio::test]
async fn update_user_reset_password_failures_map_to_typed_errors() {
    const PLAINTEXT: &str = "s3cret-value";
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async {
        let cases: [WriteFailureCase; 5] = [
            (
                "400 password-policy refusal",
                ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": "invalidPasswordMinLengthMessage",
                    "error_description": "Invalid password: minimum length 12."
                })),
                |e| matches!(e, PluginError::UserOpPasswordPolicy { .. }),
            ),
            (
                "400 that is not a policy refusal",
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({ "errorMessage": "unknown_error" })),
                |e| matches!(e, PluginError::UserOpRejected { .. }),
            ),
            ("404 after a concurrent delete", no_such_user(), |e| {
                matches!(e, PluginError::UserOpNotFound { .. })
            }),
            ("404 of a proxy", ResponseTemplate::new(404), |e| {
                matches!(e, PluginError::UserOpUnavailable { .. })
            }),
            (
                "500 from KC",
                ResponseTemplate::new(500).set_body_string("kc boom"),
                |e| matches!(e, PluginError::UserOpUnavailable { .. }),
            ),
        ];
        for (label, response, expected) in cases {
            let patch = IdpUserPatch::new().with_password(PLAINTEXT, false);
            let err = update_user_err_for_write_response("/reset-password", patch, response).await;
            assert!(expected(&err), "{label}: unexpected error {err:?}");
            assert!(
                !format!("{err:?}").contains(PLAINTEXT),
                "{label}: the plaintext password leaked into the error: {err:?}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn update_user_absent_user_is_not_found() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        // Binding read 404s → no usable binding → absent.
        Mock::given(method("GET"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(no_such_user())
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.email = Some(Some("ghost@example.com".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("absent user must fail");
        assert!(
            matches!(err, PluginError::UserOpNotFound { .. }),
            "expected UserOpNotFound, got {err:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn update_user_rename_collision_is_duplicate() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({ "username": "bob" }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
                "errorMessage": "User exists with same username"
            })))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let patch = IdpUserPatch::new().with_username("alice");
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("collision must fail");
        assert!(
            matches!(
                err,
                PluginError::UserOpDuplicate {
                    field: account_management_sdk::IdpUserDuplicateField::Username,
                    ..
                }
            ),
            "expected UserOpDuplicate(username), got {err:?}"
        );
    })
    .await;
}

#[test]
fn kc_read_only_classifier_prefers_the_named_field() {
    // Per-field shape wins even when several attributes were touched.
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"errors":[{"field":"lastName","errorMessage":"error-user-attribute-read-only"}]}"#,
            &[IdpUserAttribute::Email, IdpUserAttribute::LastName],
        ),
        vec![IdpUserAttribute::LastName]
    );
}

/// `errors[]` can carry one entry per locked attribute; every named field
/// MUST be collected, not just the first, so a multi-field patch is refused
/// with the whole locked set in one failure.
#[test]
fn kc_read_only_classifier_collects_every_named_field() {
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"errors":[
                {"field":"username","errorMessage":"error-user-attribute-read-only"},
                {"field":"email","errorMessage":"error-user-attribute-read-only"}
            ]}"#,
            &[IdpUserAttribute::Username, IdpUserAttribute::Email],
        ),
        vec![IdpUserAttribute::Username, IdpUserAttribute::Email]
    );
}

#[test]
fn kc_read_only_classifier_infers_only_when_unambiguous() {
    // Read-only KEY with no `field` named + exactly one touched attribute →
    // the refusal can only be about that one, so it is attributed.
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"errorMessage":"error-user-attribute-read-only"}"#,
            &[IdpUserAttribute::Email],
        ),
        vec![IdpUserAttribute::Email]
    );
    // Same body but several touched → not attributable; the caller falls back
    // to the generic rejection lane rather than blaming an arbitrary field.
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"errorMessage":"error-user-attribute-read-only"}"#,
            &[IdpUserAttribute::Email, IdpUserAttribute::FirstName],
        ),
        Vec::new()
    );
}

/// The pre-24 `ReadOnlyAttributesUnsupportedException` prose is deliberately
/// NOT recognised: this plugin targets KC 26, where every read-only refusal
/// carries a message key, so a phrase test could only add false positives on
/// unrelated 400s whose text happens to contain "read only".
///
/// Pinned so a future "be more lenient" change has to argue with this test
/// rather than quietly reintroduce substring matching.
#[test]
fn kc_read_only_classifier_does_not_match_prose() {
    for body in [
        r#"{"errorMessage":"Update of read-only attribute rejected"}"#,
        r#"{"errorMessage":"attribute is read only"}"#,
        r#"{"errorMessage":"this field is readonly"}"#,
        // The dangerous shape: an unrelated failure that merely mentions the
        // phrase must never be reported as a locked field.
        r#"{"errorMessage":"cannot link read-only federated store"}"#,
    ] {
        assert_eq!(
            classify_kc_read_only_reject(body, &[IdpUserAttribute::Email]),
            Vec::new(),
            "prose must not classify as a read-only reject: {body}"
        );
    }
}

#[test]
fn kc_read_only_classifier_ignores_other_400s() {
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"errorMessage":"invalid email format"}"#,
            &[IdpUserAttribute::Email],
        ),
        Vec::new()
    );
    assert_eq!(
        classify_kc_read_only_reject("not json", &[IdpUserAttribute::Email]),
        Vec::new()
    );
}

/// Pre-flight refuses a non-writable attribute from the structured
/// `userProfileMetadata.attributes[].readOnly` flags, WITHOUT attempting the
/// write. This is the primary mechanism; parsing a rejection is the fallback.
///
/// Refusing before the PUT also means a multi-field patch containing one locked
/// field cannot land half-applied.
#[tokio::test]
async fn update_user_preflight_refuses_read_only_attribute_without_writing() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        // Shape verified against KC 26.5.3: `readOnly` is a real boolean, and
        // it already reflects the `editUsernameAllowed` realm flag.
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({
                "username": "alice",
                "userProfileMetadata": {
                    "attributes": [
                        {"name": "username", "readOnly": true, "required": true},
                        {"name": "email", "readOnly": true, "required": false},
                        {"name": "firstName", "readOnly": false, "required": false},
                        {"name": "lastName", "readOnly": false, "required": false},
                    ]
                },
            }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        // `email` is locked, `first_name` is not — the patch as a whole must be
        // refused and attributed to `email`.
        let mut patch = IdpUserPatch::new();
        patch.email = Some(Some("new@example.com".to_owned()));
        patch.first_name = Some(Some("Alice".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("locked attribute must be refused");
        assert!(
            matches!(err, PluginError::UserOpFieldNotWritable { .. }),
            "expected FieldNotWritable(email) from profile metadata, got {err:?}"
        );
        if let PluginError::UserOpFieldNotWritable { fields, .. } = &err {
            assert_eq!(*fields, vec![IdpUserAttribute::Email]);
        }
        let received = server.received_requests().await.unwrap();
        assert!(
            !received.iter().any(|r| r.method.as_str() == "PUT"),
            "pre-flight must refuse before any write, so a partially-applicable \
             patch cannot land half-applied"
        );
    })
    .await;
}

/// A writable attribute still goes through when metadata is present — proves
/// the pre-flight gate is keyed on the intersection with the patch, not on
/// "metadata present ⇒ refuse".
#[tokio::test]
async fn update_user_preflight_allows_writable_attribute() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({
                "username": "alice",
                "firstName": "Alice",
                "userProfileMetadata": {
                    "attributes": [
                        {"name": "username", "readOnly": true},
                        {"name": "firstName", "readOnly": false},
                    ]
                },
            }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        let mut patch = IdpUserPatch::new();
        patch.first_name = Some(Some("Alice".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let user = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect("writable attribute must be allowed through");
        assert_eq!(user.first_name.as_deref(), Some("Alice"));
    })
    .await;
}

/// The actual payoff of the `fields: Vec<_>` widening: a patch touching TWO
/// locked attributes is refused with BOTH named in one failure, not just the
/// first one found. A client discovering locked fields one round trip at a
/// time is exactly what the SDK's `FieldNotWritable` doc comment says this
/// contract exists to avoid.
#[tokio::test]
async fn update_user_preflight_reports_every_locked_touched_attribute() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        let tenant_uuid = Uuid::new_v4();
        let user_uuid = Uuid::new_v4();
        mount_user_get(
            &server,
            user_uuid,
            tenant_uuid,
            serde_json::json!({
                "username": "alice",
                "userProfileMetadata": {
                    "attributes": [
                        {"name": "username", "readOnly": true},
                        {"name": "email", "readOnly": true},
                        {"name": "firstName", "readOnly": false},
                    ]
                },
            }),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("/admin/realms/platform/users/{user_uuid}")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let facade = build_facade(&server);
        let ctx = build_system_ctx(Uuid::nil());
        // Touches both locked attributes plus one writable one, so a
        // single-attribute-at-a-time implementation would report only
        // whichever it happened to check first.
        let mut patch = IdpUserPatch::new();
        patch.username = Some("bob".to_owned());
        patch.email = Some(Some("new@example.com".to_owned()));
        patch.first_name = Some(Some("Alice".to_owned()));
        let req = update_user_req(
            tenant_uuid,
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                Uuid::new_v4(),
                None,
            )),
            user_uuid,
            patch,
        );

        let err = facade
            .update_user_inner(&ctx, &req)
            .await
            .expect_err("both locked attributes must be refused");
        assert!(
            matches!(err, PluginError::UserOpFieldNotWritable { .. }),
            "expected FieldNotWritable(username, email), got {err:?}"
        );
        if let PluginError::UserOpFieldNotWritable { fields, .. } = &err {
            assert_eq!(
                *fields,
                vec![IdpUserAttribute::Username, IdpUserAttribute::Email],
                "both locked attributes the patch touched must be reported together"
            );
        }
        let received = server.received_requests().await.unwrap();
        assert!(
            !received.iter().any(|r| r.method.as_str() == "PUT"),
            "pre-flight must refuse before any write when either locked \
             attribute is touched"
        );
    })
    .await;
}

/// Regression: KC's real refusal body is a FLAT object carrying an
/// authoritative `field` — not the `{"errors":[…]}` array. Verified against KC
/// 26.5.3:
/// `{"field":"username","errorMessage":"error-user-attribute-read-only","params":["username"]}`
///
/// The earlier classifier only looked for `errors[]`, so it ignored that
/// `field` and fell back to inferring from a single touched attribute — which
/// returned `None` for a multi-field patch and silently downgraded an
/// attributable refusal to a generic 400. `field` MUST win over inference.
#[test]
fn kc_read_only_classifier_reads_the_flat_field_key() {
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"field":"username","errorMessage":"error-user-attribute-read-only","params":["username"]}"#,
            // Several attributes touched: inference cannot disambiguate, so
            // this can only pass by honouring the body's `field`.
            &[IdpUserAttribute::Username, IdpUserAttribute::Email],
        ),
        vec![IdpUserAttribute::Username]
    );
}

/// The message is a stable KEY, not localized prose — KC 26.5.3 returns the
/// same body under `Accept-Language: de`. Exact-key matching is therefore a
/// contract, and must not depend on the substring fallback.
#[test]
fn kc_read_only_classifier_matches_the_exact_message_key() {
    // Exact key, no read-only substring reachable by prose matching on a
    // different casing/spelling: still classified.
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"field":"email","errorMessage":"error-user-attribute-read-only"}"#,
            &[IdpUserAttribute::Email],
        ),
        vec![IdpUserAttribute::Email]
    );
    // A validation error that is NOT about writability must not be swept in,
    // even though it names a field.
    assert_eq!(
        classify_kc_read_only_reject(
            r#"{"field":"email","errorMessage":"error-invalid-email"}"#,
            &[IdpUserAttribute::Email],
        ),
        Vec::new()
    );
}

// -----------------------------------------------------------------
// get_user — the point read
// -----------------------------------------------------------------

const CUSTOM_USER_TYPE: &str = "contractor";

/// The tenant group that the metadata of [`get_user_req`] names.
const TENANT_GROUP: Uuid = Uuid::from_u128(0x6E);

fn get_user_req(tenant_id: Uuid, user_id: Uuid) -> IdpGetUserRequest {
    IdpGetUserRequest::new(
        IdpTenantContext::new(
            tenant_id,
            "stub-tenant",
            GtsTypeId::new("gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"),
            Some(make_metadata(
                "platform",
                RealmBinding::Shared,
                TENANT_GROUP,
                None,
            )),
        ),
        user_id,
    )
}

/// Ask a facade that admits [`CUSTOM_USER_TYPE`] beside the built-in type
/// for `user_id`, with Keycloak answering the user read with `response` and
/// the read of the user's groups with `groups_response`. Also returns the
/// Admin API requests that were made.
async fn get_user_with_responses(
    tenant_id: Uuid,
    user_id: Uuid,
    response: ResponseTemplate,
    groups_response: ResponseTemplate,
) -> (Result<IdpUser, PluginError>, Vec<String>) {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        mount_token_endpoint(&server, "platform").await;
        Mock::given(method("GET"))
            .and(path(format!("/admin/realms/platform/users/{user_id}")))
            .respond_with(response)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/admin/realms/platform/users/{user_id}/groups"
            )))
            .respond_with(groups_response)
            .mount(&server)
            .await;
        let facade = build_facade_with_cs_and_cfg(
            &server,
            Arc::new(StubCredStore),
            UserFacadeConfig {
                additional_user_types: vec![CUSTOM_USER_TYPE.to_owned()],
                ..user_facade_cfg()
            },
        );

        let result = facade
            .get_user_inner(
                &build_system_ctx(Uuid::nil()),
                &get_user_req(tenant_id, user_id),
            )
            .await;

        (result, admin_calls(&server).await)
    })
    .await
}

/// [`get_user_with_responses`] for a user who is in the tenant group, so a
/// record that must be refused is never refused only for want of the group.
async fn get_member_with_response(
    tenant_id: Uuid,
    user_id: Uuid,
    response: ResponseTemplate,
) -> (Result<IdpUser, PluginError>, Vec<String>) {
    get_user_with_responses(tenant_id, user_id, response, user_groups(&[TENANT_GROUP])).await
}

/// The Admin API requests that `server` received, in order.
async fn admin_calls(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("request recording is on")
        .iter()
        .filter(|r| r.url.path().starts_with("/admin/"))
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect()
}

/// The request that reads the record of `user_id`.
fn user_read(user_id: Uuid) -> String {
    format!("GET /admin/realms/platform/users/{user_id}")
}

/// The request that reads the groups of `user_id`.
fn groups_read(user_id: Uuid) -> String {
    format!("GET /admin/realms/platform/users/{user_id}/groups")
}

/// A Keycloak user record with the given `attributes`.
fn kc_user(user_id: Uuid, attributes: &serde_json::Value) -> ResponseTemplate {
    kc_user_named(user_id, "alice", attributes)
}

/// [`kc_user`] with another username.
fn kc_user_named(
    user_id: Uuid,
    username: &str,
    attributes: &serde_json::Value,
) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": user_id.to_string(),
        "username": username,
        "email": "alice@example.com",
        "firstName": "Alice",
        "lastName": "Partner",
        "attributes": attributes,
    }))
}

#[tokio::test]
async fn get_user_projects_a_verified_user_with_one_point_request() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());

    for user_type in ["user", CUSTOM_USER_TYPE] {
        let (result, admin_calls) = get_member_with_response(
            tenant_id,
            user_id,
            kc_user(
                user_id,
                &serde_json::json!({
                    "tenant_id": [tenant_id.to_string()],
                    "user_type": [user_type],
                }),
            ),
        )
        .await;

        let user = result.expect("a verified user is returned");
        assert_eq!(user.id, user_id);
        assert_eq!(user.username, "alice");
        assert_eq!(user.email.as_deref(), Some("alice@example.com"));
        assert_eq!(user.first_name.as_deref(), Some("Alice"));
        assert_eq!(user.last_name.as_deref(), Some("Partner"));
        // The whole point of the operation: the tenant is never enumerated.
        assert_eq!(admin_calls, [user_read(user_id)]);
    }
}

/// An absent user, a user of another tenant and a service account must be
/// indistinguishable, down to the text: otherwise the read tells a tenant
/// administrator which ids exist elsewhere in a shared realm.
#[tokio::test]
async fn get_user_does_not_tell_foreign_records_from_absent_ones() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    let responses = [
        ("absent", no_such_user()),
        (
            "absent, with a field that this version does not know",
            ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": "User not found",
                "error_description": "For more on this error consult the server log.",
            })),
        ),
        (
            "bound to another tenant",
            kc_user(
                user_id,
                &serde_json::json!({
                    "tenant_id": [Uuid::new_v4().to_string()],
                    "user_type": ["user"],
                }),
            ),
        ),
        (
            // The foreign binding decides alone: its broken type must not
            // surface as a different answer, nor cause a read of its groups.
            "bound to another tenant, no type",
            kc_user(
                user_id,
                &serde_json::json!({ "tenant_id": [Uuid::new_v4().to_string()] }),
            ),
        ),
        (
            "bound to another tenant, empty type",
            kc_user(
                user_id,
                &serde_json::json!({
                    "tenant_id": [Uuid::new_v4().to_string()],
                    "user_type": [],
                }),
            ),
        ),
        (
            "bound to another tenant, unknown type",
            kc_user(
                user_id,
                &serde_json::json!({
                    "tenant_id": [Uuid::new_v4().to_string()],
                    "user_type": ["robot"],
                }),
            ),
        ),
        (
            "bound to another tenant, no type, named like the user of a client",
            kc_user_named(
                user_id,
                "service-account-billing",
                &serde_json::json!({ "tenant_id": [Uuid::new_v4().to_string()] }),
            ),
        ),
        (
            "service account of this tenant",
            kc_user(
                user_id,
                &serde_json::json!({
                    "tenant_id": [tenant_id.to_string()],
                    "user_type": ["gts.cf.core.security.subject_service.v1~"],
                }),
            ),
        ),
        (
            "service account of this tenant, older type value",
            kc_user(
                user_id,
                &serde_json::json!({
                    "tenant_id": [tenant_id.to_string()],
                    "user_type": ["gts.cf.core.security.subject_service_principal.v1~"],
                }),
            ),
        ),
    ];

    let mut details = HashSet::new();
    for (case, response) in responses {
        let (result, admin_calls) = get_member_with_response(tenant_id, user_id, response).await;
        let err = result.expect_err(case);
        let PluginError::UserOpNotFound { detail } = err else {
            panic!("{case}: expected UserOpNotFound, got {err:?}");
        };
        details.insert(detail);
        assert_eq!(admin_calls, [user_read(user_id)], "{case}");
    }
    assert_eq!(details.len(), 1, "every case reads the same: {details:?}");
}

/// Account Management takes "no such user" as proof: it removes the links of the user
/// and tells every other gear. So a realm that is missing for a moment, or a proxy that
/// answers for a Keycloak that is starting, must not look like it.
#[tokio::test]
async fn get_user_takes_no_other_404_for_an_absent_user() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    for (case, response) in no_word_about_the_user() {
        let (result, _) = get_member_with_response(tenant_id, user_id, response).await;
        let err = result.expect_err(case);
        assert!(
            matches!(err, PluginError::UserOpUnavailable { .. }),
            "{case}: {err:?}"
        );
    }
}

/// The reason tells an operator where to look: the attribute, the field or the setting.
/// It has no value of the record, because that can say something about a person.
#[tokio::test]
async fn an_invalid_record_names_what_to_correct_and_no_value() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    let bound = tenant_id.to_string();
    let typed = |user_type: serde_json::Value| {
        let attributes = serde_json::json!({ "tenant_id": [bound], "user_type": user_type });
        kc_user(user_id, &attributes)
    };
    let record = |field: &str, value: serde_json::Value| {
        let mut record = serde_json::json!({
            "id": user_id.to_string(),
            "username": "alice",
            "attributes": { "tenant_id": [bound], "user_type": ["user"] },
        });
        record[field] = value;
        ResponseTemplate::new(200).set_body_json(record)
    };
    let secret = || serde_json::json!({ "secret": "of a person" });
    for (case, response, names) in [
        (
            "a type that is not admitted",
            typed(serde_json::json!(["secret"])),
            "`user_facade.additional_user_types`",
        ),
        ("a blank type", typed(serde_json::json!([" "])), "blank"),
        (
            "two types",
            typed(serde_json::json!(["user", "secret"])),
            "exactly one",
        ),
        (
            "a type outside a list",
            typed(serde_json::json!("secret")),
            "exactly one",
        ),
        (
            "a tenant that is no id",
            kc_user(
                user_id,
                &serde_json::json!({ "tenant_id": ["secret"], "user_type": ["user"] }),
            ),
            "tenant_id",
        ),
        ("an e-mail", record("email", secret()), "`email`"),
        ("a first name", record("firstName", secret()), "`firstName`"),
        ("an id", record("id", serde_json::json!("secret")), "`id`"),
    ] {
        let (result, _) = get_member_with_response(tenant_id, user_id, response).await;
        let err = result.expect_err(case);
        let PluginError::UserOpInvalidRecord { detail } = err else {
            panic!("{case}: {err:?}");
        };
        assert!(detail.contains(names), "{case}: {detail}");
        assert!(!detail.contains("secret"), "{case}: {detail}");
        assert!(!detail.contains(&user_id.to_string()), "{case}: {detail}");
        // Only a type can be admitted by a setting.
        let setting = detail.contains("additional_user_types");
        assert_eq!(setting, case == "a type that is not admitted", "{detail}");
    }
}

/// A record that cannot be vouched for is not an absent user: an answer of
/// "not found" would let a deletion finish without deleting anything.
#[tokio::test]
async fn get_user_reports_a_record_it_cannot_vouch_for() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    let bound = tenant_id.to_string();
    let attributes = [
        ("no tenant", serde_json::json!({ "user_type": ["user"] })),
        ("neither tenant nor type", serde_json::json!({})),
        (
            "empty tenant",
            serde_json::json!({ "tenant_id": [], "user_type": ["user"] }),
        ),
        (
            "malformed tenant",
            serde_json::json!({ "tenant_id": ["acme"], "user_type": ["user"] }),
        ),
        (
            // Including this tenant does not make an ambiguous binding valid.
            "two tenants",
            serde_json::json!({
                "tenant_id": [bound, Uuid::new_v4().to_string()],
                "user_type": ["user"],
            }),
        ),
        (
            "two types",
            serde_json::json!({
                "tenant_id": [bound],
                "user_type": ["user", crate::config::SUBJECT_SERVICE_TYPE],
            }),
        ),
        (
            "unknown type",
            serde_json::json!({ "tenant_id": [bound], "user_type": ["robot"] }),
        ),
        (
            "empty string as type",
            serde_json::json!({ "tenant_id": [bound], "user_type": [""] }),
        ),
        (
            "blank type",
            serde_json::json!({ "tenant_id": [bound], "user_type": [" "] }),
        ),
        (
            "type that is not a string",
            serde_json::json!({ "tenant_id": [bound], "user_type": [null] }),
        ),
        (
            "type outside a list",
            serde_json::json!({ "tenant_id": [bound], "user_type": "user" }),
        ),
        (
            // A `null` is a value of another JSON type, not an absent one.
            "null type",
            serde_json::json!({ "tenant_id": [bound], "user_type": null }),
        ),
        ("no attributes", serde_json::Value::Null),
    ];
    let mut responses: Vec<(&str, ResponseTemplate)> = attributes
        .into_iter()
        .map(|(case, attributes)| (case, kc_user(user_id, &attributes)))
        .collect();
    let typed = serde_json::json!({ "tenant_id": [bound], "user_type": ["user"] });
    let untyped = serde_json::json!({ "tenant_id": [bound] });
    for (another_id, no_id, attributes) in [
        ("another id", "no id", typed),
        ("another id, no type", "no id, no type", untyped),
    ] {
        responses.push((another_id, kc_user(Uuid::new_v4(), &attributes)));
        responses.push((
            no_id,
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "username": "alice", "attributes": attributes }),
            ),
        ));
    }

    for (case, response) in responses {
        let (result, admin_calls) = get_member_with_response(tenant_id, user_id, response).await;
        let err = result.expect_err(case);
        assert!(
            matches!(err, PluginError::UserOpInvalidRecord { .. }),
            "{case}: expected UserOpInvalidRecord, got {err:?}"
        );
        assert_eq!(admin_calls, [user_read(user_id)], "{case}");
    }
}

/// The two ways in which a record of `tenant_id` can have no type.
fn untyped_attributes(tenant_id: Uuid) -> [(&'static str, serde_json::Value); 2] {
    let bound = tenant_id.to_string();
    [
        ("no type", serde_json::json!({ "tenant_id": [bound] })),
        (
            "empty type",
            serde_json::json!({ "tenant_id": [bound], "user_type": [] }),
        ),
    ]
}

/// Imported and federated users may have no type. A service account that
/// Account Management made always has one and never joins the tenant group,
/// so the group tells a person from a service here.
#[tokio::test]
async fn get_user_returns_a_user_without_a_type_who_is_in_the_tenant_group() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    let mut groups = many_groups();
    groups.push(TENANT_GROUP);

    for (case, attributes) in untyped_attributes(tenant_id) {
        let (result, admin_calls) = get_user_with_responses(
            tenant_id,
            user_id,
            kc_user(user_id, &attributes),
            user_groups(&groups),
        )
        .await;

        let user = result.expect(case);
        assert_eq!(user.id, user_id, "{case}");
        assert_eq!(user.username, "alice", "{case}");
        assert_eq!(
            admin_calls,
            [user_read(user_id), groups_read(user_id)],
            "{case}: the groups of the user are read, never the members of a group"
        );
    }
}

#[tokio::test]
async fn get_user_cannot_vouch_for_a_user_without_a_type_outside_the_tenant_group() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());

    for (case, attributes) in untyped_attributes(tenant_id) {
        for groups in [Vec::new(), many_groups()] {
            let (result, admin_calls) = get_user_with_responses(
                tenant_id,
                user_id,
                kc_user(user_id, &attributes),
                user_groups(&groups),
            )
            .await;

            let err = result.expect_err(case);
            let PluginError::UserOpInvalidRecord { detail } = err else {
                panic!("{case}: expected UserOpInvalidRecord, got {err:?}");
            };
            assert!(
                detail.contains("user_type") && detail.contains("tenant group"),
                "{case}: the reason names both ways to fix the user, got {detail}"
            );
            assert_eq!(
                admin_calls,
                [user_read(user_id), groups_read(user_id)],
                "{case}"
            );
        }
    }
}

/// A group read that failed says nothing about the membership, so it neither
/// makes the user a person of this tenant nor marks the record as broken.
#[tokio::test]
async fn get_user_with_a_failed_group_read_is_unavailable() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    for (case, groups_response) in [
        ("5xx", ResponseTemplate::new(503)),
        ("403", ResponseTemplate::new(403)),
        ("404", ResponseTemplate::new(404)),
        (
            "not JSON",
            ResponseTemplate::new(200).set_body_string("<html>"),
        ),
        (
            "a group without an id",
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "name": "acme" }])),
        ),
    ] {
        let (result, mut admin_calls) = get_user_with_responses(
            tenant_id,
            user_id,
            kc_user(
                user_id,
                &serde_json::json!({ "tenant_id": [tenant_id.to_string()] }),
            ),
            groups_response,
        )
        .await;
        // The transport repeats a read that ended in a 5xx.
        admin_calls.dedup();

        let err = result.expect_err(case);
        assert!(
            matches!(err, PluginError::UserOpUnavailable { .. }),
            "{case}: expected UserOpUnavailable, got {err:?}"
        );
        assert_eq!(
            admin_calls,
            [user_read(user_id), groups_read(user_id)],
            "{case}"
        );
    }
}

/// Keycloak gives the user of every client a name with this prefix. Without a
/// type such a record is a service account whatever group it is in, and so is
/// one whose name is not there to be checked.
#[tokio::test]
async fn get_user_never_takes_the_user_of_a_client_for_a_person() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());

    for (case, attributes) in untyped_attributes(tenant_id) {
        for response in [
            kc_user_named(user_id, "service-account-billing", &attributes),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": user_id.to_string(),
                "attributes": attributes,
            })),
        ] {
            let (result, admin_calls) =
                get_member_with_response(tenant_id, user_id, response).await;

            let err = result.expect_err(case);
            assert!(
                matches!(err, PluginError::UserOpInvalidRecord { .. }),
                "{case}: expected UserOpInvalidRecord, got {err:?}"
            );
            assert_eq!(admin_calls, [user_read(user_id)], "{case}");
        }
    }
}

#[tokio::test]
async fn get_user_outage_is_unavailable() {
    let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
    for (case, response) in [
        ("5xx", ResponseTemplate::new(503)),
        ("403", ResponseTemplate::new(403)),
        (
            "not JSON",
            ResponseTemplate::new(200).set_body_string("<html>"),
        ),
    ] {
        let (result, _) = get_member_with_response(tenant_id, user_id, response).await;
        let err = result.expect_err(case);
        assert!(
            matches!(err, PluginError::UserOpUnavailable { .. }),
            "{case}: expected UserOpUnavailable, got {err:?}"
        );
    }
}

/// A rotated realm-admin secret shows up as one 401. The read must survive
/// it like every other user operation does.
#[tokio::test]
async fn get_user_retries_once_after_a_401() {
    let server = MockServer::start().await;
    temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
        let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
        mount_token_endpoint(&server, "platform").await;
        Mock::given(method("GET"))
            .and(path(format!("/admin/realms/platform/users/{user_id}")))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_user_binding_returns(&server, "platform", user_id, tenant_id).await;

        let user = build_facade(&server)
            .get_user_inner(
                &build_system_ctx(Uuid::nil()),
                &get_user_req(tenant_id, user_id),
            )
            .await
            .expect("the retry succeeds");
        assert_eq!(user.id, user_id);
    })
    .await;
}

/// The secret can also be rotated between the two reads of a user without a
/// type. One 401 on the group read is survived; a second one is no answer.
#[tokio::test]
async fn get_user_retries_the_group_read_once_after_a_401() {
    for (case, rejections) in [("one 401", 1), ("401 again", 2)] {
        let server = MockServer::start().await;
        temp_env::async_with_vars([("TEST_REALM_ADMIN_SECRET", Some("ra"))], async move {
            let (tenant_id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
            mount_token_endpoint(&server, "platform").await;
            Mock::given(method("GET"))
                .and(path(format!("/admin/realms/platform/users/{user_id}")))
                .respond_with(kc_user(
                    user_id,
                    &serde_json::json!({ "tenant_id": [tenant_id.to_string()] }),
                ))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!(
                    "/admin/realms/platform/users/{user_id}/groups"
                )))
                .respond_with(ResponseTemplate::new(401))
                .up_to_n_times(rejections)
                .mount(&server)
                .await;
            mount_user_groups(&server, user_id, &[TENANT_GROUP]).await;

            let result = build_facade(&server)
                .get_user_inner(
                    &build_system_ctx(Uuid::nil()),
                    &get_user_req(tenant_id, user_id),
                )
                .await;

            if rejections == 1 {
                assert_eq!(result.expect(case).id, user_id, "{case}");
            } else {
                // The SDK boundary answers a leaked `KcRest` as `Unavailable`.
                let err = result.expect_err(case);
                assert!(
                    matches!(
                        err,
                        PluginError::KcRest {
                            status: KcStatusKind::Http(401),
                            ..
                        }
                    ),
                    "{case}: expected the 401, got {err:?}"
                );
            }
            assert_eq!(
                admin_calls(&server).await,
                [
                    user_read(user_id),
                    groups_read(user_id),
                    groups_read(user_id)
                ],
                "{case}: only the refused request is repeated"
            );
        })
        .await;
    }
}
