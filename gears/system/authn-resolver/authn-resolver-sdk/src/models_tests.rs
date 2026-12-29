use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use super::*;
use crate::error::{Rejection, RejectionReason};

const SECRET: &str = "s3cr3t-SENTINEL-41d9";

fn subject() -> Uuid {
    Uuid::parse_str("0b6f0000-0000-4000-8000-000000000001").unwrap()
}

fn tenant() -> Uuid {
    Uuid::parse_str("7c1e0000-0000-4000-8000-000000000002").unwrap()
}

/// 2030-01-02T03:04:05Z.
fn at() -> time::UtcDateTime {
    time::UtcDateTime::from_unix_timestamp(1_893_553_445).unwrap()
}

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(subject(), tenant(), vec!["read".to_owned()])
}

fn to_json<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

// ---------------------------------------------------------------- secrets

#[test]
fn wire_secret_is_a_plain_string_with_redacted_debug() {
    let secret = WireSecret::from(SECRET);
    assert!(
        to_json(&secret) == json!(SECRET),
        "the credential is the expected one"
    );
    assert!(
        format!("{secret:?}") == "WireSecret([REDACTED])",
        "the credential is the expected one"
    );
    let back: WireSecret = serde_json::from_value(json!(SECRET)).unwrap();
    assert!(
        back.expose_secret() == SECRET,
        "the credential is the expected one"
    );
    assert!(back.same_as(&secret));
    assert!(!back.same_as(&WireSecret::from("other")));
    assert!(WireSecret::from("").is_empty());
}

#[test]
fn every_secret_holder_redacts_its_secrets_in_debug() {
    let debugs = [
        format!("{:?}", AuthenticationRequest::new(SECRET)),
        format!(
            "{:?}",
            ClientCredentialsRequest::new("client", SECRET).replacing(&SecretString::from(SECRET))
        ),
        format!("{:?}", TokenSha256::of(SECRET)),
        format!(
            "{:?}",
            AuthenticationResult::new(identity(), CachePolicy::NoStore).with_access_token(SECRET)
        ),
        format!(
            "{:?}",
            ClientCredentialsResult::new(identity(), CachePolicy::NoStore, SECRET)
        ),
        format!(
            "{:?}",
            AuthenticationOutcome::Authenticated(
                AuthenticationResult::new(identity(), CachePolicy::NoStore)
                    .with_access_token(SECRET)
            )
        ),
    ];
    for debug in debugs {
        assert!(!debug.contains("SENTINEL"), "the Debug output is redacted");
    }
}

// ---------------------------------------------------------------- requests

#[test]
fn authentication_request_golden_json() {
    let req = AuthenticationRequest::new("tok");
    assert!(
        to_json(&req) == json!({"bearer_token": "tok", "fresh": false}),
        "the credential is the expected one"
    );
    assert!(
        to_json(&req.with_fresh(true)) == json!({"bearer_token": "tok", "fresh": true}),
        "the credential is the expected one"
    );

    let parsed: AuthenticationRequest =
        serde_json::from_value(json!({"bearer_token": "tok"})).unwrap();
    assert!(!parsed.fresh, "a missing `fresh` is false");
    assert!(
        parsed.bearer_token.expose_secret() == "tok",
        "the credential is the expected one"
    );
}

#[test]
fn client_credentials_request_golden_json() {
    let plain = ClientCredentialsRequest::new("client", "secret");
    assert!(
        to_json(&plain)
            == json!({"client_id": "client", "client_secret": "secret", "fresh": false}),
        "the credential is the expected one"
    );

    let full = ClientCredentialsRequest::new("client", "secret")
        .with_scopes(Some(ScopeSet::new(["write", "read"]).unwrap()))
        .with_fresh(true)
        .replacing(&SecretString::from("abc"));
    assert!(
        to_json(&full)
            == json!({
                "client_id": "client",
                "client_secret": "secret",
                "scopes": ["read", "write"],
                "fresh": true,
                "replace_if_token_sha256": ABC_SHA256,
            }),
        "the credential is the expected one"
    );

    let parsed: ClientCredentialsRequest =
        serde_json::from_value(json!({"client_id": "c", "client_secret": "s"})).unwrap();
    assert!(!parsed.fresh);
    assert!(parsed.scopes.is_none());
    assert!(parsed.replace_if_token_sha256.is_none());

    let parsed: ClientCredentialsRequest = serde_json::from_value(json!({
        "client_id": "c", "client_secret": "s", "replace_if_token_sha256": ABC_SHA256
    }))
    .unwrap();
    assert!(
        parsed.replace_if_token_sha256 == Some(TokenSha256::of("abc")),
        "the digest read back is the one sent"
    );
}

// ---------------------------------------------------------------- token digest

/// SHA-256 of `abc` (FIPS 180-2 example), base64url without padding.
const ABC_SHA256: &str = "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0";

#[test]
fn the_digest_of_a_known_token_is_its_sha256_in_unpadded_base64url() {
    assert!(
        to_json(&TokenSha256::of("abc")) == json!(ABC_SHA256),
        "the digest is not SHA-256 of the exact bytes"
    );
}

#[test]
fn the_digest_covers_the_exact_bearer_bytes() {
    let token = TokenSha256::of("abc");
    for other in ["Bearer abc", " abc", "abc ", "ABC", "ab"] {
        assert!(
            TokenSha256::of(other) != token,
            "a different token has a different digest"
        );
    }
    assert_eq!(
        TokenSha256::of("abc"),
        token,
        "the same bytes give the same digest"
    );
}

#[test]
fn a_malformed_digest_is_refused_without_echoing_it() {
    // The last character of a 43-character value carries two unused bits.
    let non_canonical = format!("{}b", &ABC_SHA256[..42]);
    assert!(serde_json::from_value::<TokenSha256>(json!(ABC_SHA256)).is_ok());
    let malformed = [
        json!(&ABC_SHA256[..42]),
        json!(format!("{ABC_SHA256}A")),
        json!(format!("{}=", &ABC_SHA256[..42])),
        json!(format!("{ABC_SHA256}=")),
        json!(ABC_SHA256.replace('-', "+")),
        json!(ABC_SHA256.replace('_', "/")),
        json!(format!("{}*", &ABC_SHA256[..42])),
        json!(non_canonical),
        json!(""),
        json!(42),
        json!(null),
    ];
    for value in malformed {
        let Err(err) = serde_json::from_value::<TokenSha256>(value) else {
            panic!("a malformed digest was accepted");
        };
        assert!(
            !err.to_string().contains(&ABC_SHA256[..20]),
            "the error echoes the value"
        );
    }
    let err = serde_json::from_value::<ClientCredentialsRequest>(json!({
        "client_id": "c", "client_secret": "s", "replace_if_token_sha256": non_canonical
    }));
    assert!(
        err.is_err(),
        "a request with a malformed digest was accepted"
    );
}

#[test]
fn a_digest_is_redacted_in_debug() {
    assert!(
        format!("{:?}", TokenSha256::of("abc")) == "TokenSha256([REDACTED])",
        "the digest is printed"
    );
    let debug = format!(
        "{:?}",
        ClientCredentialsRequest::new("c", "s").replacing(&SecretString::from("abc"))
    );
    assert!(!debug.contains(&ABC_SHA256[..20]), "the digest is printed");
    assert!(debug.contains("replace_if_token_sha256"));
}

#[test]
fn an_empty_scope_array_is_refused() {
    let err = serde_json::from_value::<ClientCredentialsRequest>(json!({
        "client_id": "c", "client_secret": "s", "scopes": []
    }))
    .unwrap_err();
    assert!(err.to_string().contains("empty"), "{err}");
}

// ---------------------------------------------------------------- cache policy

#[test]
fn cache_policy_golden_json() {
    assert_eq!(to_json(&CachePolicy::NoStore), json!({"mode": "no-store"}));
    assert_eq!(
        to_json(&CachePolicy::MaxAge(Duration::from_millis(1500))),
        json!({"mode": "max-age", "max_age_ms": 1500})
    );
}

#[test]
fn max_age_rounds_down_to_milliseconds_and_saturates() {
    assert_eq!(
        to_json(&CachePolicy::MaxAge(Duration::from_micros(2999))),
        json!({"mode": "max-age", "max_age_ms": 2})
    );
    assert_eq!(
        to_json(&CachePolicy::MaxAge(Duration::MAX)),
        json!({"mode": "max-age", "max_age_ms": u64::MAX})
    );
}

#[test]
fn an_unknown_cache_mode_reads_as_no_store() {
    let policy: CachePolicy =
        serde_json::from_value(json!({"mode": "stale-while-revalidate", "x": 1})).unwrap();
    assert_eq!(policy, CachePolicy::NoStore);
    let policy: CachePolicy =
        serde_json::from_value(json!({"mode": "max-age", "max_age_ms": 250})).unwrap();
    assert_eq!(policy, CachePolicy::MaxAge(Duration::from_millis(250)));
}

// ---------------------------------------------------------------- identity

#[test]
fn wire_security_context_golden_json() {
    assert_eq!(
        to_json(&identity()),
        json!({
            "subject_id": subject(),
            "subject_tenant_id": tenant(),
            "token_scopes": ["read"],
        })
    );
    let full = identity()
        .with_subject_type("service")
        .with_expires_at(at());
    assert_eq!(
        to_json(&full),
        json!({
            "subject_id": subject(),
            "subject_type": "service",
            "subject_tenant_id": tenant(),
            "token_scopes": ["read"],
            "expires_at": "2030-01-02T03:04:05Z",
        })
    );
    let back: WireSecurityContext = serde_json::from_value(to_json(&full)).unwrap();
    assert_eq!(back, full);
}

#[test]
fn a_success_converts_to_a_security_context_carrying_the_bearer() {
    let wire = identity().with_subject_type("user").with_expires_at(at());
    let bearer = SecretString::from("presented".to_owned());
    let ctx = wire.to_security_context(Some(&bearer)).unwrap();
    assert_eq!(ctx.subject_id(), subject());
    assert_eq!(ctx.subject_tenant_id(), tenant());
    assert_eq!(ctx.subject_type(), Some("user"));
    assert_eq!(ctx.token_scopes(), ["read"]);
    assert_eq!(ctx.expires_at(), Some(at()));
    assert!(
        ctx.bearer_token().unwrap().expose_secret() == "presented",
        "the credential is the expected one"
    );
    assert_eq!(WireSecurityContext::from_security_context(&ctx), wire);
}

#[test]
fn a_nil_subject_or_tenant_is_refused_as_internal() {
    for wire in [
        WireSecurityContext::new(Uuid::nil(), tenant(), vec![]),
        WireSecurityContext::new(subject(), Uuid::nil(), vec![]),
    ] {
        assert!(!wire.is_usable());
        let err = wire.to_security_context(None).unwrap_err();
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        assert!(!format!("{err:?}").contains(&subject().to_string()));
    }
}

#[test]
fn authenticate_result_uses_the_access_token_when_present() {
    let presented = SecretString::from("presented".to_owned());
    let plain = AuthenticationResult::new(identity(), CachePolicy::NoStore);
    assert!(
        plain
            .security_context(&presented)
            .unwrap()
            .bearer_token()
            .unwrap()
            .expose_secret()
            == "presented",
        "the credential is the expected one"
    );
    assert!(matches!(
        plain
            .clone()
            .with_access_token("")
            .security_context(&presented),
        Err(CanonicalError::Internal { .. })
    ));
    let exchanged = plain.with_access_token("exchanged");
    assert!(
        exchanged
            .security_context(&presented)
            .unwrap()
            .bearer_token()
            .unwrap()
            .expose_secret()
            == "exchanged",
        "the credential is the expected one"
    );
}

#[test]
fn client_credentials_result_requires_a_nonempty_bearer() {
    let empty = ClientCredentialsResult::new(identity(), CachePolicy::NoStore, "");
    assert!(empty.security_context().is_err());
    let issued = ClientCredentialsResult::new(identity(), CachePolicy::NoStore, "issued");
    assert!(
        issued
            .security_context()
            .unwrap()
            .bearer_token()
            .unwrap()
            .expose_secret()
            == "issued",
        "the credential is the expected one"
    );
}

// ---------------------------------------------------------------- outcomes

#[test]
fn authentication_outcome_golden_json() {
    let ok = AuthenticationOutcome::Authenticated(AuthenticationResult::new(
        identity(),
        CachePolicy::MaxAge(Duration::from_secs(30)),
    ));
    assert_eq!(
        to_json(&ok),
        json!({
            "outcome": "authenticated",
            "security_context": to_json(&identity()),
            "cache": {"mode": "max-age", "max_age_ms": 30000},
        })
    );
    let with_token = AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(), CachePolicy::NoStore).with_access_token("at"),
    );
    assert!(
        to_json(&with_token)["access_token"] == json!("at"),
        "the credential is the expected one"
    );

    let rejected = AuthenticationOutcome::Rejected(Rejection::new(RejectionReason::Expired));
    assert_eq!(
        to_json(&rejected),
        json!({"outcome": "rejected", "reason": "expired"})
    );
}

#[test]
fn client_credentials_outcome_golden_json() {
    let issued = ClientCredentialsOutcome::Issued(ClientCredentialsResult::new(
        identity(),
        CachePolicy::NoStore,
        "at",
    ));
    assert!(
        to_json(&issued)
            == json!({
                "outcome": "issued",
                "security_context": to_json(&identity()),
                "cache": {"mode": "no-store"},
                "access_token": "at",
            }),
        "the credential is the expected one"
    );
    let mut invalid = to_json(&issued);
    invalid.as_object_mut().unwrap().remove("access_token");
    assert!(serde_json::from_value::<ClientCredentialsOutcome>(invalid.clone()).is_err());
    invalid["access_token"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<ClientCredentialsOutcome>(invalid).is_err());

    for (reason, wire) in [
        (RejectionReason::InvalidClient, "invalid_client"),
        (RejectionReason::InvalidScope, "invalid_scope"),
        (RejectionReason::UnauthorizedClient, "unauthorized_client"),
        (RejectionReason::Invalid, "invalid"),
    ] {
        let rejected = ClientCredentialsOutcome::Rejected(Rejection::new(reason));
        assert_eq!(
            to_json(&rejected),
            json!({"outcome": "rejected", "reason": wire})
        );
        assert_eq!(reason.as_str(), wire);
    }
}

#[test]
fn a_rejection_only_allows_reuse_with_an_explicit_policy() {
    let policy = CachePolicy::MaxAge(Duration::from_secs(3));
    let outcome = AuthenticationOutcome::Rejected(
        Rejection::new(RejectionReason::Invalid).with_cache(policy),
    );
    let wire = to_json(&outcome);
    assert_eq!(
        wire,
        json!({"outcome":"rejected", "reason":"invalid",
        "cache":{"mode":"max-age","max_age_ms":3000}})
    );
    for (wire, expected) in [
        (wire, policy),
        (
            json!({"outcome":"rejected","reason":"invalid"}),
            CachePolicy::NoStore,
        ),
        (
            json!({"outcome":"rejected","reason":"invalid","cache":{"mode":"future"}}),
            CachePolicy::NoStore,
        ),
    ] {
        let decoded: AuthenticationOutcome = serde_json::from_value(wire).unwrap();
        assert!(matches!(decoded, AuthenticationOutcome::Rejected(r) if r.cache == expected));
    }
    let schema = schema_of::<Rejection>();
    assert_eq!(
        schema["properties"]["cache"]["$ref"],
        "#/components/schemas/WireCachePolicy"
    );
    assert_eq!(schema["required"], json!(["reason"]));
}

#[test]
fn an_unknown_reason_is_still_a_rejection() {
    let outcome: AuthenticationOutcome =
        serde_json::from_value(json!({"outcome": "rejected", "reason": "revoked_by_policy"}))
            .unwrap();
    assert!(matches!(
        outcome,
        AuthenticationOutcome::Rejected(Rejection {
            reason: RejectionReason::Unknown,
            cache: CachePolicy::NoStore,
        })
    ));
}

#[test]
fn an_unknown_outcome_fails_to_decode() {
    assert!(serde_json::from_value::<AuthenticationOutcome>(json!({"outcome": "maybe"})).is_err());
    assert!(
        serde_json::from_value::<ClientCredentialsOutcome>(json!({"outcome": "deferred"})).is_err()
    );
}

#[test]
fn into_result_turns_a_rejection_into_unauthenticated() {
    let ok = AuthenticationOutcome::Authenticated(AuthenticationResult::new(
        identity(),
        CachePolicy::NoStore,
    ));
    assert!(ok.into_result().is_ok());
    let err = AuthenticationOutcome::Rejected(Rejection::new(RejectionReason::Invalid))
        .into_result()
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "{err:?}"
    );

    let err = ClientCredentialsOutcome::Rejected(Rejection::new(RejectionReason::InvalidClient))
        .into_result()
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "{err:?}"
    );
}

// ---------------------------------------------------------------- OpenAPI

fn schema_of<T: utoipa::PartialSchema>() -> Value {
    serde_json::to_value(T::schema()).unwrap()
}

/// The `outcome` / `mode` values the branches of a `oneOf` schema accept.
fn branch_tags(schema: &Value, tag: &str) -> Vec<String> {
    let mut tags: Vec<String> = schema["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("no oneOf in {schema}"))
        .iter()
        .flat_map(|branch| {
            let all = branch["allOf"].as_array().cloned().unwrap_or_default();
            std::iter::once(branch.clone()).chain(all)
        })
        .filter_map(|part| {
            part["properties"][tag]["enum"][0]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    tags.sort();
    tags
}

#[test]
fn openapi_covers_every_outcome_branch() {
    assert_eq!(
        branch_tags(&schema_of::<AuthenticationOutcome>(), "outcome"),
        ["authenticated", "rejected"]
    );
    assert_eq!(
        branch_tags(&schema_of::<ClientCredentialsOutcome>(), "outcome"),
        ["issued", "rejected"]
    );
}

#[test]
fn openapi_covers_every_cache_mode() {
    assert_eq!(
        branch_tags(&schema_of::<WireCachePolicy>(), "mode"),
        ["max-age", "no-store"]
    );
}

#[test]
fn openapi_secrets_are_strings_and_fresh_defaults_to_false() {
    let auth = schema_of::<AuthenticationRequest>();
    assert_eq!(auth["properties"]["bearer_token"]["type"], json!("string"));
    assert_eq!(auth["properties"]["fresh"]["default"], json!(false));
    let required = auth["required"].as_array().unwrap();
    assert!(required.contains(&json!("bearer_token")));
    assert!(!required.contains(&json!("fresh")));

    let cc = schema_of::<ClientCredentialsRequest>();
    assert_eq!(cc["properties"]["client_secret"]["type"], json!("string"));
    assert_eq!(cc["properties"]["fresh"]["default"], json!(false));
    let digest = &cc["properties"]["replace_if_token_sha256"];
    assert!(
        digest["type"] == json!("string") || digest["type"] == json!(["string", "null"]),
        "{digest}"
    );
    assert_eq!(digest["minLength"], json!(43));
    assert_eq!(digest["maxLength"], json!(43));
    assert_eq!(digest["pattern"], json!("^[A-Za-z0-9_-]{43}$"));
    assert!(
        !cc["required"]
            .as_array()
            .unwrap()
            .contains(&json!("replace_if_token_sha256"))
    );
}

#[test]
fn openapi_requires_an_access_token_only_for_issuance() {
    let issued = schema_of::<ClientCredentialsResult>();
    let token = &issued["properties"]["access_token"];
    assert_eq!(token["type"], json!("string"));
    assert_eq!(token["minLength"], json!(1));
    assert!(
        issued["required"]
            .as_array()
            .unwrap()
            .contains(&json!("access_token"))
    );
    let authenticated = schema_of::<AuthenticationResult>();
    assert_eq!(
        authenticated["properties"]["access_token"]["minLength"],
        json!(1)
    );
    assert!(
        !authenticated["required"]
            .as_array()
            .unwrap()
            .contains(&json!("access_token"))
    );
}

#[test]
fn openapi_expires_at_is_an_optional_date_time() {
    let wire = schema_of::<WireSecurityContext>();
    assert_eq!(
        wire["properties"]["expires_at"]["format"],
        json!("date-time")
    );
    assert!(
        !wire["required"]
            .as_array()
            .unwrap()
            .contains(&json!("expires_at"))
    );
}

// ---------------------------------------------------------------- bearer rule

#[test]
fn the_bearer_rule_admits_the_cap_and_refuses_one_byte_more() {
    let at_cap = AuthenticationRequest::new("a".repeat(MAX_PRESENTED_TOKEN_BYTES));
    let above = AuthenticationRequest::new("a".repeat(MAX_PRESENTED_TOKEN_BYTES + 1));

    assert!(!at_cap.breaks_bearer_rule());
    assert!(above.breaks_bearer_rule());
    assert!(
        !AuthenticationRequest::new("").breaks_bearer_rule(),
        "an empty token is an InvalidArgument, not a rejection"
    );
}

#[test]
fn the_bearer_rule_refuses_control_bytes() {
    for token in ["a\nb", "a\rb", "a\tb", "a\u{0}b", "a\u{1f}b"] {
        assert!(
            AuthenticationRequest::new(token).breaks_bearer_rule(),
            "{token:?}"
        );
    }
    assert!(
        !AuthenticationRequest::new("a b\"\\~\u{7f}\u{e9}").breaks_bearer_rule(),
        "only C0 controls are refused: DEL needs no JSON escape"
    );
}

/// The JSON budget is exact for the worst accepted request: every token byte
/// escapes and `fresh` is `false`.
#[test]
fn the_request_budget_is_the_worst_accepted_request() {
    for byte in ["\"", "\\"] {
        for fresh in [false, true] {
            let request = AuthenticationRequest::new(byte.repeat(MAX_PRESENTED_TOKEN_BYTES))
                .with_fresh(fresh);
            assert!(!request.breaks_bearer_rule());

            let body = serde_json::to_vec(&request).unwrap().len();

            if fresh {
                assert!(body < MAX_AUTHENTICATION_REQUEST_BYTES, "{byte}: {body}");
            } else {
                assert_eq!(body, MAX_AUTHENTICATION_REQUEST_BYTES, "{byte}");
            }
        }
    }
    assert_eq!(MAX_AUTHENTICATION_REQUEST_BYTES, 32_801);
    let envelope = serde_json::to_vec(&AuthenticationRequest::new("")).unwrap();
    assert_eq!(envelope.len(), AUTHENTICATION_REQUEST_ENVELOPE_BYTES);
}
