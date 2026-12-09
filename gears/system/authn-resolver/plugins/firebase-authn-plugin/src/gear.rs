//! Firebase `AuthN` lifecycle and its scoped SDK implementation.
use crate::config::{FirebaseAuthnPluginConfig, FirebaseAuthnPluginInstanceProbe};
use crate::firebase::{AllowedIdentity, FirebaseVerifier, Refusal};
use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, AuthenticationResult, CachePolicy, ClientCredentialsOutcome,
    ClientCredentialsRequest, Rejection, RejectionReason, WireSecurityContext,
};
use std::sync::{Arc, OnceLock};
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use toolkit::{Gear, GearCtx};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_gts::PluginV1;
use toolkit_security::PlatformSecurityContext;
use tracing::{debug, warn};
use types_registry_sdk::GtsId;
use uuid::Uuid;

/// The GTS suffix this plugin registers under the `AuthN` resolver's plugin spec.
pub const PLUGIN_SUFFIX: &str = "cf.builtin.firebase_authn.plugin.v1";

/// The Firebase `AuthN` plugin gear. Registers one scoped
/// [`AuthNResolverPluginBackend`] after the runtime admits its configured instance.
#[toolkit::gear(
    name = "firebase-authn-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct FirebaseAuthnPlugin {
    service: OnceLock<Arc<FirebaseService>>,
}

impl FirebaseAuthnPlugin {
    /// The publication's config-only document: the plugin instance, from vendor and
    /// priority alone. The project and identities are expanded and validated by `init`
    /// and never appear in the GTS document.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let probe: FirebaseAuthnPluginInstanceProbe = inputs.config_or_default()?;
        let (id, document) = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
            PLUGIN_SUFFIX,
            probe.vendor,
            probe.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for FirebaseAuthnPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let manifest = ctx.gts_publication_manifest()?;
        let config: FirebaseAuthnPluginConfig = ctx.config_expanded_or_default()?;
        config.validate()?;
        let verifier = FirebaseVerifier::new(
            config.project_id.clone(),
            config
                .identities
                .iter()
                .map(|identity| AllowedIdentity {
                    uid: identity.uid.clone(),
                    email: identity.email.clone(),
                })
                .collect(),
        )?;
        let service = Arc::new(FirebaseService { config, verifier });
        self.service
            .set(service.clone())
            .map_err(|_| anyhow::anyhow!("Firebase plugin already initialized"))?;
        let api: Arc<dyn AuthNResolverPluginBackend> = service;
        bind_plugin_instances::<AuthNResolverPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &api,
        )
    }
}

struct FirebaseService {
    config: FirebaseAuthnPluginConfig,
    verifier: FirebaseVerifier,
}

impl FirebaseService {
    /// The subject id for a Firebase uid: the same uid always maps to the same
    /// id, and the project is part of the name, so two projects never collide.
    fn subject_id(&self, uid: &str) -> Uuid {
        Uuid::new_v5(
            &self.config.subject_namespace,
            format!("firebase://{}/{}", self.config.project_id, uid).as_bytes(),
        )
    }
}

/// Error scope of this plugin's own failures.
#[resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.firebase.v1~"))]
struct FirebaseAuthN;

/// One answer per kind of refusal, and the reason only in the log: the caller
/// learns rejected (invalid or expired) or unavailable, never how close the
/// token came.
fn refusal_to_outcome(refusal: &Refusal) -> Result<AuthenticationOutcome, CanonicalError> {
    match refusal {
        Refusal::CryptoUnavailable(cause) => {
            warn!(%cause, "Firebase crypto backend unavailable; answering 503");
            Err(CanonicalError::service_unavailable()
                .with_detail("crypto backend unavailable")
                .create())
        }
        Refusal::KeysUnavailable(cause) => {
            warn!(%cause, "Firebase signing keys unavailable; answering 503");
            Err(CanonicalError::service_unavailable()
                .with_detail("Firebase signing keys unavailable")
                .create())
        }
        Refusal::Expired => {
            log_token_refusal(refusal);
            Ok(rejected(RejectionReason::Expired))
        }
        Refusal::NotAValidToken(_) | Refusal::IdentityNotAllowed { .. } => {
            log_token_refusal(refusal);
            Ok(rejected(RejectionReason::Invalid))
        }
    }
}

fn rejected(reason: RejectionReason) -> AuthenticationOutcome {
    AuthenticationOutcome::Rejected(Rejection::new(reason))
}

/// The log carries the uid at most, never the token or the address.
fn log_token_refusal(refusal: &Refusal) {
    match refusal {
        Refusal::NotAValidToken(reason) => log_invalid_token(reason),
        Refusal::Expired => debug!("Firebase token expired"),
        Refusal::IdentityNotAllowed { uid, .. } => log_identity_not_allowed(uid),
        Refusal::KeysUnavailable(_) | Refusal::CryptoUnavailable(_) => {}
    }
}

fn log_invalid_token(reason: &str) {
    debug!(%reason, "Firebase token refused");
}

fn log_identity_not_allowed(uid: &str) {
    debug!(%uid, "Firebase identity not on the allowlist");
}

#[async_trait]
impl AuthNResolverPluginBackend for FirebaseService {
    /// Every call verifies the token (a local check against cached keys), so
    /// the result is not reusable (`NoStore`); `expires_at` is the verified `exp`.
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        let verified = match self
            .verifier
            .verify_identity(req.bearer_token.expose_secret())
            .await
        {
            Ok(verified) => verified,
            Err(refusal) => return refusal_to_outcome(&refusal),
        };
        let Some(identity) = self
            .config
            .identities
            .iter()
            .find(|identity| identity.uid == verified.uid)
        else {
            return Ok(rejected(RejectionReason::Invalid));
        };
        let wire = WireSecurityContext::new(
            self.subject_id(&verified.uid),
            identity.tenant_id,
            identity.token_scopes.clone(),
        )
        .with_subject_type("user")
        .with_expires_at(verified.expires_at);
        Ok(AuthenticationOutcome::Authenticated(
            AuthenticationResult::new(wire, CachePolicy::NoStore),
        ))
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        _req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        Err(FirebaseAuthN::unimplemented(
            "the Firebase plugin does not exchange client credentials",
        )
        .create())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "signed token integration fixtures")]
mod tests {
    use super::*;
    use crate::config::IdentityMapping;
    use authn_resolver_sdk::ClientCredentialsRequest;
    use secrecy::SecretString;

    fn marker() -> PlatformSecurityContext {
        PlatformSecurityContext::outbound_marker()
    }

    async fn authenticate(
        service: &FirebaseService,
        token: &str,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        AuthNResolverPluginBackend::authenticate(
            service,
            marker(),
            AuthenticationRequest::new(token),
        )
        .await
    }

    fn reason(outcome: &Result<AuthenticationOutcome, CanonicalError>) -> Option<RejectionReason> {
        match outcome {
            Ok(AuthenticationOutcome::Rejected(rejection)) => Some(rejection.reason),
            _ => None,
        }
    }

    #[test]
    fn local_crypto_failure_returns_service_unavailable() {
        let refusal = Refusal::CryptoUnavailable("backend failed".to_owned());
        assert!(matches!(
            refusal_to_outcome(&refusal),
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
    }

    #[tokio::test]
    async fn signed_identity_gets_only_its_configured_tenant_and_scopes() {
        let config = FirebaseAuthnPluginConfig {
            project_id: "firebase-authn-test".to_owned(),
            identities: (1..=3)
                .map(|id| IdentityMapping {
                    uid: format!("account-{id}"),
                    email: format!("account-{id}@example.test"),
                    tenant_id: Uuid::from_u128(id),
                    token_scopes: vec![format!("scope:{id}")],
                })
                .collect(),
            ..Default::default()
        };
        config.validate().unwrap();
        let verifier = crate::firebase::with_test_keys(
            config.project_id.clone(),
            config
                .identities
                .iter()
                .map(|i| AllowedIdentity {
                    uid: i.uid.clone(),
                    email: i.email.clone(),
                })
                .collect(),
            crate::firebase::tests::signing_keys(),
        );
        let service = FirebaseService { config, verifier };
        for id in 1..=3 {
            let token = crate::firebase::tests::signed_claims(
                serde_json::json!({"sub": format!("account-{id}"), "email": format!("account-{id}@example.test"), "tenant_id": Uuid::nil(), "scopes": ["*"]}),
            );
            let Ok(AuthenticationOutcome::Authenticated(result)) =
                authenticate(&service, &token).await
            else {
                panic!("the configured identity is authenticated");
            };
            assert_eq!(result.cache, CachePolicy::NoStore);
            assert!(result.security_context.expires_at.is_some());
            let ctx = result
                .security_context(&SecretString::from(token.clone()))
                .unwrap();
            assert_eq!(ctx.subject_tenant_id(), Uuid::from_u128(id));
            assert_eq!(ctx.token_scopes(), &[format!("scope:{id}")]);
            assert_eq!(ctx.subject_type(), Some("user"));
            assert_eq!(
                ctx.subject_id(),
                Uuid::new_v5(
                    &Uuid::NAMESPACE_URL,
                    format!("firebase://firebase-authn-test/account-{id}").as_bytes()
                )
            );
        }
    }

    fn service(verifier: FirebaseVerifier) -> FirebaseService {
        FirebaseService {
            config: FirebaseAuthnPluginConfig {
                project_id: crate::firebase::tests::PROJECT.to_owned(),
                ..Default::default()
            },
            verifier,
        }
    }

    #[test]
    fn the_subject_id_is_stable_per_uid_and_distinct_across_uids() {
        let service = service(FirebaseVerifier::without_http(
            crate::firebase::tests::PROJECT.to_owned(),
            Vec::new(),
        ));
        assert_eq!(service.subject_id("uid-a"), service.subject_id("uid-a"));
        assert_ne!(service.subject_id("uid-a"), service.subject_id("uid-b"));
    }

    /// The refusal log never carries text taken from the token.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_refusal_log_carries_nothing_from_the_token() {
        use base64::Engine as _;
        const SENTINEL: &str = "SENTINEL-9d3e";
        let b64 = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        let token = format!(
            "{}.{}.sig",
            b64(serde_json::json!({"alg": SENTINEL, "kid": SENTINEL})),
            b64(serde_json::json!({}))
        );
        let service = service(crate::firebase::with_test_keys(
            crate::firebase::tests::PROJECT.to_owned(),
            crate::firebase::tests::admins(),
            crate::firebase::tests::signing_keys(),
        ));

        assert_eq!(
            reason(&authenticate(&service, &token).await),
            Some(RejectionReason::Invalid)
        );
        assert!(logs_contain("Firebase token refused"));
        assert!(!logs_contain(SENTINEL));
    }

    /// A key outage is the platform's problem and is an error (503); anything
    /// about the token is a rejection.
    #[tokio::test]
    async fn a_key_outage_is_unavailable_and_a_refused_token_is_rejected() {
        let token = crate::firebase::tests::signed_claims(serde_json::json!({}));
        let outage = service(FirebaseVerifier::without_http(
            crate::firebase::tests::PROJECT.to_owned(),
            Vec::new(),
        ));
        assert!(matches!(
            authenticate(&outage, &token).await,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));

        let stranger = service(crate::firebase::with_test_keys(
            crate::firebase::tests::PROJECT.to_owned(),
            Vec::new(),
            crate::firebase::tests::signing_keys(),
        ));
        assert_eq!(
            reason(&authenticate(&stranger, &token).await),
            Some(RejectionReason::Invalid)
        );
        assert_eq!(
            reason(&authenticate(&stranger, "not-a-token").await),
            Some(RejectionReason::Invalid)
        );
    }

    /// An expired token is told apart from a forged one.
    #[tokio::test]
    async fn an_expired_token_is_rejected_as_expired() {
        let admitted = service(crate::firebase::with_test_keys(
            crate::firebase::tests::PROJECT.to_owned(),
            crate::firebase::tests::admins(),
            crate::firebase::tests::signing_keys(),
        ));
        let now = chrono::Utc::now().timestamp();
        let expired = crate::firebase::tests::signed_claims(
            serde_json::json!({"iat": now - 100, "exp": now - 1}),
        );
        assert_eq!(
            reason(&authenticate(&admitted, &expired).await),
            Some(RejectionReason::Expired)
        );
    }

    #[tokio::test]
    async fn the_exchange_is_unimplemented() {
        let svc = service(FirebaseVerifier::without_http(
            crate::firebase::tests::PROJECT.to_owned(),
            Vec::new(),
        ));
        let err = AuthNResolverPluginBackend::exchange_client_credentials(
            &svc,
            marker(),
            ClientCredentialsRequest::new("c", "s"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CanonicalError::Unimplemented { .. }),
            "{err:?}"
        );
    }
}

#[cfg(test)]
#[path = "gear_tests.rs"]
mod gear_tests;
