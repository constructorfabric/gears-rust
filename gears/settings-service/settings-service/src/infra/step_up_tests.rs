//! The verifier over a resolver whose answers the test dictates.
//!
//! What is pinned: the platform's `AuthN` resolver decides whether the token is
//! genuine and whose it is; the freshness and assurance rules are this gear's
//! own and are read from the token the resolver vouched for; and an absent
//! `step_up` section binds a verifier rather than none.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverApi, AuthenticationOutcome, AuthenticationResult, CachePolicy, RejectionReason,
    WireSecurityContext,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use super::AuthnStepUpVerifier;
use crate::config::{SettingsServiceConfig, StepUpConfig};
use crate::domain::stepup::{StepUpRefusal, StepUpRequirement, StepUpSubject, StepUpVerifier};

/// Admits the tokens it was given, each as the platform subject the test
/// names, and rejects everything else as invalid. Every call must ask for a
/// fresh validation: step-up never accepts a reused result.
fn fixed_resolver(admitted: Vec<(&str, Uuid)>) -> Arc<MockAuthNResolver> {
    let admitted: HashMap<String, Uuid> = admitted
        .into_iter()
        .map(|(t, id)| (t.to_owned(), id))
        .collect();
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(move |request| {
        assert!(request.fresh, "step-up asks for a fresh validation");
        Ok(match admitted.get(request.bearer_token.expose_secret()) {
            Some(subject) => MockAuthNResolver::authenticated(identity(*subject)),
            None => MockAuthNResolver::rejected(RejectionReason::Invalid),
        })
    });
    Arc::new(mock)
}

fn identity(subject: Uuid) -> WireSecurityContext {
    WireSecurityContext::new(subject, Uuid::from_u128(7), vec![])
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// A compact JWT whose payload is `claims`; header and signature are noise,
/// since the fake resolver — like the real one — is the only party that reads
/// them.
fn jwt(claims: &Value) -> String {
    format!("hdr.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

fn hub_with(admitted: Vec<(&str, Uuid)>) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthNResolverApi>(fixed_resolver(admitted));
    hub
}

fn requirement() -> StepUpRequirement {
    StepUpRequirement {
        max_age: Duration::from_mins(5),
        acr_values: Vec::new(),
        amr_values: Vec::new(),
    }
}

fn verifier(hub: Arc<ClientHub>, requirement: StepUpRequirement) -> AuthnStepUpVerifier {
    AuthnStepUpVerifier::new(hub, requirement, None, None)
}

fn subject(id: Uuid) -> StepUpSubject {
    StepUpSubject {
        subject_id: id,
        session_sub: Some("idp-sub-1".to_owned()),
    }
}

#[tokio::test]
async fn a_fresh_token_the_resolver_admits_for_this_session_verifies() {
    let id = Uuid::new_v4();
    let fresh = jwt(&json!({ "sub": id.to_string(), "auth_time": now() - 10 }));
    let v = verifier(hub_with(vec![(&fresh, id)]), requirement());
    assert_eq!(v.verify(Some(&fresh), &subject(id)).await, Ok(()));
    // The scheme sent along is stripped, not refused.
    assert_eq!(
        v.verify(Some(&format!("Bearer {fresh}")), &subject(id))
            .await,
        Ok(())
    );
}

#[tokio::test]
async fn a_token_the_resolver_refuses_is_a_signature_refusal() {
    let id = Uuid::new_v4();
    let v = verifier(hub_with(vec![]), requirement());
    let forged = jwt(&json!({ "sub": id.to_string(), "auth_time": now() }));
    assert!(matches!(
        v.verify(Some(&forged), &subject(id)).await,
        Err(StepUpRefusal::Signature(_))
    ));
}

#[tokio::test]
async fn an_absent_or_blank_token_is_missing_before_the_resolver_is_asked() {
    let id = Uuid::new_v4();
    // An empty hub would answer `NotConfigured`; a missing token is refused
    // first, so nothing is asked of anybody.
    let v = verifier(Arc::new(ClientHub::new()), requirement());
    assert_eq!(
        v.verify(None, &subject(id)).await,
        Err(StepUpRefusal::Missing)
    );
    assert_eq!(
        v.verify(Some("   "), &subject(id)).await,
        Err(StepUpRefusal::Missing)
    );
}

#[tokio::test]
async fn a_hub_without_the_resolver_is_not_configured_and_is_asked_again_later() {
    let id = Uuid::new_v4();
    let fresh = jwt(&json!({ "sub": id.to_string(), "auth_time": now() }));
    let hub = Arc::new(ClientHub::new());
    let v = verifier(Arc::clone(&hub), requirement());
    assert_eq!(
        v.verify(Some(&fresh), &subject(id)).await,
        Err(StepUpRefusal::NotConfigured)
    );
    // Nothing is cached on failure: once the resolver is wired, the next
    // verification finds it.
    hub.register::<dyn AuthNResolverApi>(fixed_resolver(vec![(&fresh, id)]));
    assert_eq!(v.verify(Some(&fresh), &subject(id)).await, Ok(()));
}

#[tokio::test]
async fn another_subjects_token_is_a_mismatch_unless_the_session_sub_rescues_it() {
    let id = Uuid::new_v4();
    let other = Uuid::new_v4();
    // Admitted as another platform subject, and the token's `sub` is not the
    // session's either: refused.
    let stranger = jwt(&json!({ "sub": other.to_string(), "auth_time": now() }));
    // Admitted as another platform subject, but the token's `sub` is what the
    // session's own token carried — a provider whose ids differ from the
    // platform's — so the binding holds.
    let by_idp_sub = jwt(&json!({ "sub": "idp-sub-1", "auth_time": now() }));
    let v = verifier(
        hub_with(vec![(&stranger, other), (&by_idp_sub, other)]),
        requirement(),
    );
    assert_eq!(
        v.verify(Some(&stranger), &subject(id)).await,
        Err(StepUpRefusal::SubjectMismatch)
    );
    assert_eq!(v.verify(Some(&by_idp_sub), &subject(id)).await, Ok(()));
    let no_rescue = StepUpSubject {
        subject_id: id,
        session_sub: None,
    };
    assert_eq!(
        v.verify(Some(&by_idp_sub), &no_rescue).await,
        Err(StepUpRefusal::SubjectMismatch)
    );
}

#[tokio::test]
async fn a_token_without_auth_time_is_missing_it_even_when_the_resolver_admits_it() {
    let id = Uuid::new_v4();
    let no_time = jwt(&json!({ "sub": id.to_string() }));
    // A token that is not a JWT at all — a static development token — has no
    // payload to read, so no `auth_time` either.
    let opaque = "e2e-token-tenant-a".to_owned();
    let v = verifier(hub_with(vec![(&no_time, id), (&opaque, id)]), requirement());
    assert_eq!(
        v.verify(Some(&no_time), &subject(id)).await,
        Err(StepUpRefusal::AuthTimeMissing)
    );
    assert_eq!(
        v.verify(Some(&opaque), &subject(id)).await,
        Err(StepUpRefusal::AuthTimeMissing)
    );
}

#[tokio::test]
async fn an_auth_time_older_than_the_window_is_stale() {
    let id = Uuid::new_v4();
    let stale = jwt(&json!({ "sub": id.to_string(), "auth_time": now() - 3_600 }));
    let just_inside = jwt(&json!({ "sub": id.to_string(), "auth_time": now() - 25 }));
    let v = verifier(
        hub_with(vec![(&stale, id), (&just_inside, id)]),
        StepUpRequirement {
            max_age: Duration::from_secs(30),
            ..requirement()
        },
    );
    assert_eq!(
        v.verify(Some(&stale), &subject(id)).await,
        Err(StepUpRefusal::Stale)
    );
    assert_eq!(v.verify(Some(&just_inside), &subject(id)).await, Ok(()));
}

#[tokio::test]
async fn the_required_assurance_is_matched_against_acr_or_amr() {
    let id = Uuid::new_v4();
    let strict = StepUpRequirement {
        max_age: Duration::from_mins(5),
        acr_values: vec!["urn:mfa".to_owned()],
        amr_values: vec!["pwd".to_owned()],
    };
    let weak = jwt(
        &json!({ "sub": id.to_string(), "auth_time": now(), "acr": "urn:pwd", "amr": ["pwd"] }),
    );
    let strong = jwt(
        &json!({ "sub": id.to_string(), "auth_time": now(), "acr": "urn:mfa", "amr": ["pwd", "otp"] }),
    );
    let no_amr = jwt(&json!({ "sub": id.to_string(), "auth_time": now(), "acr": "urn:mfa" }));
    let v = verifier(
        hub_with(vec![(&weak, id), (&strong, id), (&no_amr, id)]),
        strict,
    );
    assert_eq!(
        v.verify(Some(&weak), &subject(id)).await,
        Err(StepUpRefusal::Assurance)
    );
    assert_eq!(v.verify(Some(&strong), &subject(id)).await, Ok(()));
    assert_eq!(
        v.verify(Some(&no_amr), &subject(id)).await,
        Err(StepUpRefusal::Assurance)
    );
}

#[tokio::test]
async fn a_pinned_issuer_or_audience_the_token_lacks_is_a_claims_refusal() {
    let id = Uuid::new_v4();
    let unpinned = jwt(
        &json!({ "sub": id.to_string(), "auth_time": now(), "iss": "https://other", "aud": "them" }),
    );
    let pinned = jwt(&json!({
        "sub": id.to_string(), "auth_time": now(),
        "iss": "https://idp.example/realms/vhp", "aud": ["account", "settings-console"]
    }));
    let hub = hub_with(vec![(&unpinned, id), (&pinned, id)]);
    let v = AuthnStepUpVerifier::new(
        hub,
        requirement(),
        Some("https://idp.example/realms/vhp".to_owned()),
        Some("settings-console".to_owned()),
    );
    assert!(matches!(
        v.verify(Some(&unpinned), &subject(id)).await,
        Err(StepUpRefusal::Claims(_))
    ));
    assert_eq!(v.verify(Some(&pinned), &subject(id)).await, Ok(()));
}

#[tokio::test]
async fn no_step_up_section_binds_a_five_minute_verifier_that_admits_a_fresh_token() {
    // The case the old binding refused: with no section at all the verifier is
    // still bound, with the default window, and a fresh token commits.
    let config: SettingsServiceConfig =
        serde_json::from_value(json!({})).expect("an empty config parses");
    let id = Uuid::new_v4();
    let fresh = jwt(&json!({ "sub": id.to_string(), "auth_time": now() - 10 }));
    let v = AuthnStepUpVerifier::from_config(hub_with(vec![(&fresh, id)]), &config.step_up)
        .expect("bound");
    assert_eq!(v.requirement().max_age, Duration::from_mins(5));
    assert_eq!(v.verify(Some(&fresh), &subject(id)).await, Ok(()));
}

#[test]
fn a_window_above_five_minutes_is_refused_at_construction() {
    let config = StepUpConfig {
        max_age_seconds: 600,
        ..StepUpConfig::default()
    };
    assert!(AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), &config).is_err());
    let config = StepUpConfig {
        max_age_seconds: 30,
        ..StepUpConfig::default()
    };
    let v = AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), &config).expect("bound");
    assert_eq!(v.requirement().max_age, Duration::from_secs(30));
}

#[test]
fn a_blank_issuer_audience_or_assurance_entry_is_refused_at_construction() {
    // A blank pin can never be carried by a token, so it would refuse every
    // step-up-gated write at runtime with no sign at boot; a blank assurance
    // entry can never be met and is silently useless. Both are a templating
    // mistake, and the boot is where it is caught.
    let refused = [
        StepUpConfig {
            issuer: Some(String::new()),
            ..StepUpConfig::default()
        },
        StepUpConfig {
            audience: Some("   ".to_owned()),
            ..StepUpConfig::default()
        },
        StepUpConfig {
            acr_values: vec!["urn:mace:incommon:iap:silver".to_owned(), String::new()],
            ..StepUpConfig::default()
        },
        StepUpConfig {
            amr_values: vec![" mfa".to_owned()],
            ..StepUpConfig::default()
        },
    ];
    for (i, config) in refused.iter().enumerate() {
        let err = AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), config)
            .err()
            .unwrap_or_else(|| panic!("config #{i} is refused"));
        assert!(
            err.to_string().contains("step_up."),
            "names the field: `{err}`"
        );
    }

    let config = StepUpConfig {
        issuer: Some("https://idp.example".to_owned()),
        audience: Some("settings".to_owned()),
        acr_values: vec!["urn:mace:incommon:iap:silver".to_owned()],
        amr_values: vec!["mfa".to_owned()],
        ..StepUpConfig::default()
    };
    AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), &config).expect("bound");
}

#[test]
fn a_padded_issuer_or_audience_is_refused_at_construction() {
    // `carries()` compares the claim exactly, so a pin with surrounding
    // whitespace — a templating leftover — can never match a real token:
    // the same refusal the assurance entries already get.
    for config in [
        StepUpConfig {
            issuer: Some(" https://idp.example".to_owned()),
            ..StepUpConfig::default()
        },
        StepUpConfig {
            audience: Some("settings\n".to_owned()),
            ..StepUpConfig::default()
        },
    ] {
        let err = AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), &config)
            .err()
            .expect("a padded pin is refused");
        assert!(
            err.to_string().contains("step_up."),
            "names the field: `{err}`"
        );
    }
}

#[test]
fn an_assurance_entry_is_one_visible_token_listed_once_and_bounded() {
    // An entry reaches the `acr_values` challenge parameter, a space-separated
    // list: a space would split it in two, a control character makes the
    // header unbuildable so it is dropped, a repeat says nothing new, and an
    // entry or a list without bound is a typo nobody would write on purpose.
    // All are refused at boot rather than degrading a challenge at request time.
    let token = |v: &str| vec![v.to_owned()];
    let refused = [
        ("control character", token("urn:mfa\n")),
        ("inner space", token("urn:mace silver")),
        ("tab", token("mfa\tpwd")),
        ("not ASCII", token("\u{43c}\u{444}\u{430}")),
        ("too long", token(&"a".repeat(256))),
        (
            "duplicate",
            vec!["mfa".to_owned(), "otp".to_owned(), "mfa".to_owned()],
        ),
        ("too many", (0..33).map(|i| format!("m{i}")).collect()),
    ];
    for (why, values) in refused {
        for acr in [true, false] {
            let config = if acr {
                StepUpConfig {
                    acr_values: values.clone(),
                    ..StepUpConfig::default()
                }
            } else {
                StepUpConfig {
                    amr_values: values.clone(),
                    ..StepUpConfig::default()
                }
            };
            let err = AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), &config)
                .err()
                .unwrap_or_else(|| panic!("{why} is refused"));
            assert!(err.to_string().contains("step_up."), "{why}: `{err}`");
        }
    }
    // At the bounds, accepted.
    let config = StepUpConfig {
        acr_values: vec!["a".repeat(255)],
        amr_values: (0..32).map(|i| format!("m{i}")).collect(),
        ..StepUpConfig::default()
    };
    AuthnStepUpVerifier::from_config(Arc::new(ClientHub::new()), &config).expect("bound");
}

/// A resolver that answers every call with `answer`.
fn hub_answering(answer: Result<AuthenticationOutcome, CanonicalError>) -> Arc<ClientHub> {
    let mock = MockAuthNResolver::new();
    mock.authenticate_returns(answer);
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthNResolverApi>(Arc::new(mock));
    hub
}

#[tokio::test]
async fn a_resolver_that_cannot_answer_is_unavailable_not_a_signature_refusal() {
    // The token was never looked at. Telling the person to re-authenticate
    // would name the wrong fault and could not succeed until AuthN is back.
    // A workload rejection of this gear (Unauthenticated) is no verdict on
    // the person's token either.
    let id = Uuid::new_v4();
    let fresh = jwt(&json!({ "sub": id.to_string(), "auth_time": now() }));
    let outages: [fn() -> CanonicalError; 3] = [
        || CanonicalError::service_unavailable().create(),
        || CanonicalError::internal("boom").create(),
        || {
            CanonicalError::unauthenticated()
                .with_reason("MISSING_INTERNAL_TOKEN")
                .create()
        },
    ];
    for outage in outages {
        let v = verifier(hub_answering(Err(outage())), requirement());
        let refusal = v.verify(Some(&fresh), &subject(id)).await;
        assert!(
            matches!(refusal, Err(StepUpRefusal::Unavailable(_))),
            "{refusal:?} for {:?}",
            outage()
        );
        assert_eq!(refusal.unwrap_err().code(), "unavailable");
    }

    // An unusable identity is no verdict either.
    let unusable = MockAuthNResolver::authenticated(WireSecurityContext::new(
        Uuid::nil(),
        Uuid::nil(),
        vec![],
    ));
    let v = verifier(hub_answering(Ok(unusable)), requirement());
    assert!(matches!(
        v.verify(Some(&fresh), &subject(id)).await,
        Err(StepUpRefusal::Unavailable(_))
    ));

    // The verdict the resolver does pass stays a refusal of the token.
    for reason in [RejectionReason::Invalid, RejectionReason::Expired] {
        let v = verifier(
            hub_answering(Ok(MockAuthNResolver::rejected(reason))),
            requirement(),
        );
        assert!(matches!(
            v.verify(Some(&fresh), &subject(id)).await,
            Err(StepUpRefusal::Signature(detail)) if detail.contains(reason.as_str())
        ));
    }
}

#[tokio::test]
async fn an_exchanged_credential_cannot_prove_step_up() {
    // The claims are read from the presented token; a result for an
    // exchanged credential does not vouch for them.
    let id = Uuid::new_v4();
    let fresh = jwt(&json!({ "sub": id.to_string(), "auth_time": now() }));
    let exchanged = AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(id), CachePolicy::NoStore)
            .with_access_token("exchanged-access-token"),
    );
    let v = verifier(hub_answering(Ok(exchanged)), requirement());

    let refusal = v.verify(Some(&fresh), &subject(id)).await;

    assert!(
        matches!(refusal, Err(StepUpRefusal::Signature(_))),
        "{refusal:?}"
    );
}
