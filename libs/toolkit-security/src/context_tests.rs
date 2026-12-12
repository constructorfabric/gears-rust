use secrecy::ExposeSecret;

use time::UtcDateTime;

use super::*;

#[test]
fn test_security_context_builder_full() {
    let subject_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap();
    let subject_tenant_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440002").unwrap();

    let ctx = SecurityContext::builder()
        .subject_id(subject_id)
        .subject_type("user")
        .subject_tenant_id(subject_tenant_id)
        .token_scopes(vec!["read:events".to_owned(), "write:events".to_owned()])
        .bearer_token("test-token-123".to_owned())
        .build()
        .unwrap();

    assert_eq!(ctx.subject_id(), subject_id);
    assert_eq!(ctx.subject_tenant_id(), subject_tenant_id);
    assert_eq!(ctx.token_scopes(), &["read:events", "write:events"]);
    assert!(
        ctx.bearer_token().map(ExposeSecret::expose_secret) == Some("test-token-123"),
        "the credential is the expected one"
    );
}

#[test]
fn test_security_context_builder_missing_subject_id() {
    let err = SecurityContext::builder()
        .subject_tenant_id(Uuid::parse_str("550e8400-e29b-41d4-a716-446655440002").unwrap())
        .build();

    assert!(matches!(
        err,
        Err(SecurityContextBuildError::MissingSubjectId)
    ));
}

#[test]
fn test_security_context_builder_missing_tenant_id() {
    let err = SecurityContext::builder()
        .subject_id(Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap())
        .build();

    assert!(matches!(
        err,
        Err(SecurityContextBuildError::MissingSubjectTenantId)
    ));
}

#[test]
fn test_security_context_builder_missing_both() {
    let err = SecurityContext::builder().build();

    assert!(matches!(
        err,
        Err(SecurityContextBuildError::MissingSubjectId)
    ));
}

#[test]
fn test_security_context_anonymous() {
    let ctx = SecurityContext::anonymous();

    assert_eq!(ctx.subject_id(), Uuid::default());
    assert_eq!(ctx.subject_tenant_id(), Uuid::default());
    assert!(ctx.token_scopes().is_empty());
    assert!(ctx.bearer_token().is_none());
}

#[test]
fn test_security_context_builder_keeps_the_last_value_set() {
    // `test_security_context_builder_full` already covers a plain chain
    // with more assertions than this did. What nothing covered is a setter
    // called twice: a builder that accumulated instead of replacing would
    // pass every other test here.
    let first = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap();
    let second = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440003").unwrap();
    let subject_tenant_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440002").unwrap();

    let ctx = SecurityContext::builder()
        .subject_id(first)
        .subject_type("user")
        .subject_id(second)
        .subject_tenant_id(subject_tenant_id)
        .token_scopes(vec!["read".to_owned()])
        .token_scopes(vec!["write".to_owned()])
        .build()
        .unwrap();

    assert_eq!(ctx.subject_id(), second);
    assert_eq!(ctx.token_scopes(), ["write".to_owned()]);
}

#[test]
fn test_security_context_clone() {
    let subject_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap();
    let subject_tenant_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440002").unwrap();

    let ctx1 = SecurityContext::builder()
        .subject_id(subject_id)
        .subject_tenant_id(subject_tenant_id)
        .token_scopes(vec!["*".to_owned()])
        .bearer_token("secret".to_owned())
        .build()
        .unwrap();

    let ctx2 = ctx1.clone();

    assert_eq!(ctx2.subject_id(), ctx1.subject_id());
    assert_eq!(ctx2.subject_tenant_id(), ctx1.subject_tenant_id());
    assert_eq!(ctx2.token_scopes(), ctx1.token_scopes());
    assert!(
        ctx2.bearer_token().map(ExposeSecret::expose_secret)
            == ctx1.bearer_token().map(ExposeSecret::expose_secret),
        "the credential is the expected one"
    );
}

#[test]
fn test_security_context_serialize_deserialize() {
    let subject_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440001").unwrap();
    let subject_tenant_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440002").unwrap();

    let original = SecurityContext::builder()
        .subject_id(subject_id)
        .subject_type("user")
        .subject_tenant_id(subject_tenant_id)
        .token_scopes(vec!["admin".to_owned()])
        .bearer_token("secret-token".to_owned())
        .build()
        .unwrap();

    let serialized = serde_json::to_string(&original).unwrap();
    let deserialized: SecurityContext = serde_json::from_str(&serialized).unwrap();

    assert_eq!(deserialized.subject_id(), original.subject_id());
    assert_eq!(
        deserialized.subject_tenant_id(),
        original.subject_tenant_id()
    );
    assert_eq!(deserialized.token_scopes(), original.token_scopes());
    // bearer_token is skipped during serialization
    assert!(deserialized.bearer_token().is_none());
}

#[test]
fn test_security_context_bearer_token_not_serialized() {
    // Built *with* a token: `anonymous()` has none, so asserting on it only
    // checked that an absent value stays absent -- which keeps passing if
    // `#[serde(skip)]` is replaced by anything that skips `None` but writes
    // a real token, the exact case this guards.
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
        .bearer_token("super-secret-token")
        .build()
        .unwrap();
    assert!(ctx.bearer_token().is_some(), "guard: the token is set");

    let serialized = serde_json::to_string(&ctx).unwrap();
    assert!(
        !serialized.contains("bearer_token"),
        "the field name must not appear"
    );
    assert!(
        !serialized.contains("super-secret-token"),
        "the token value must not appear"
    );
}

#[test]
fn is_anonymous_separates_an_unauthenticated_context_from_a_real_subject() {
    assert!(SecurityContext::anonymous().is_anonymous());

    let authenticated = SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
        .build()
        .unwrap();
    assert!(!authenticated.is_anonymous());

    // Either field being nil is enough: a subject with no tenant is not a
    // subject this system can authorize.
    let no_tenant = SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::nil())
        .build()
        .unwrap();
    assert!(no_tenant.is_anonymous());
}

#[test]
fn has_scope_treats_empty_as_no_capability_and_wildcard_as_all() {
    let build = |scopes: Vec<String>| {
        SecurityContext::builder()
            .subject_id(Uuid::from_u128(1))
            .subject_tenant_id(Uuid::from_u128(2))
            .token_scopes(scopes)
            .build()
            .unwrap()
    };

    let none = build(Vec::new());
    assert!(
        !none.has_scope("read:events"),
        "an empty scope list grants nothing; it once read as unrestricted"
    );

    let wildcard = build(vec!["*".to_owned()]);
    assert!(wildcard.has_scope("read:events"));
    assert!(wildcard.has_scope("anything-at-all"));

    let specific = build(vec!["read:events".to_owned()]);
    assert!(specific.has_scope("read:events"));
    assert!(!specific.has_scope("write:events"));
}

#[test]
fn test_security_context_empty_scopes() {
    // `anonymous()` is covered by `test_security_context_anonymous`; the
    // case no other test reaches is a builder-supplied empty scope list.
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
        .token_scopes(Vec::new())
        .build()
        .unwrap();

    assert!(ctx.token_scopes().is_empty());
}

fn utc(year: i32, month: time::Month, day: u8, hour: u8, minute: u8) -> UtcDateTime {
    UtcDateTime::new(
        time::Date::from_calendar_date(year, month, day).unwrap(),
        time::Time::from_hms(hour, minute, 0).unwrap(),
    )
}

fn subject() -> SecurityContextBuilder {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
}

#[test]
fn expires_at_round_trips_through_json_as_utc_rfc3339() {
    let expires_at = UtcDateTime::from_unix_timestamp(1_893_499_200).unwrap();
    let ctx = subject().expires_at(expires_at).build().unwrap();

    assert_eq!(ctx.expires_at(), Some(expires_at));

    let json = serde_json::to_value(&ctx).unwrap();
    assert_eq!(json["expires_at"], "2030-01-01T12:00:00Z");
    let back: SecurityContext = serde_json::from_value(json).unwrap();
    assert_eq!(back.expires_at(), Some(expires_at));
}

#[test]
fn expires_at_defaults_to_unknown() {
    assert!(SecurityContext::anonymous().expires_at().is_none());
    let ctx = subject().build().unwrap();
    assert!(ctx.expires_at().is_none());
    assert_eq!(
        serde_json::to_value(&ctx).unwrap()["expires_at"],
        serde_json::Value::Null
    );
}

#[test]
fn json_written_before_expires_at_existed_still_deserializes() {
    let old = serde_json::json!({
        "subject_id": "550e8400-e29b-41d4-a716-446655440001",
        "subject_type": "service",
        "subject_tenant_id": "550e8400-e29b-41d4-a716-446655440002",
        "token_scopes": ["*"],
    });

    let ctx: SecurityContext = serde_json::from_value(old).unwrap();

    assert!(ctx.expires_at().is_none());
    assert_eq!(ctx.token_scopes(), ["*".to_owned()]);
}

#[test]
fn json_null_expires_at_means_unknown() {
    let payload = serde_json::json!({
        "subject_id": "550e8400-e29b-41d4-a716-446655440001",
        "subject_tenant_id": "550e8400-e29b-41d4-a716-446655440002",
        "expires_at": null,
    });

    let ctx: SecurityContext = serde_json::from_value(payload).unwrap();
    assert!(ctx.expires_at().is_none());
}

#[test]
fn json_expires_at_with_an_offset_is_normalized_to_utc() {
    let payload = serde_json::json!({
        "subject_id": "550e8400-e29b-41d4-a716-446655440001",
        "subject_tenant_id": "550e8400-e29b-41d4-a716-446655440002",
        "expires_at": "2030-01-01T14:00:00+02:00",
    });

    let ctx: SecurityContext = serde_json::from_value(payload).unwrap();
    assert_eq!(
        ctx.expires_at(),
        Some(UtcDateTime::from_unix_timestamp(1_893_499_200).unwrap())
    );
    assert_eq!(
        serde_json::to_value(&ctx).unwrap()["expires_at"],
        "2030-01-01T12:00:00Z"
    );
}

#[test]
fn json_with_a_malformed_expires_at_is_rejected() {
    for malformed in [
        serde_json::json!("2030-01-01 12:00"),
        serde_json::json!("not-a-date"),
        serde_json::json!(1_893_499_200),
    ] {
        let payload = serde_json::json!({
            "subject_id": "550e8400-e29b-41d4-a716-446655440001",
            "subject_tenant_id": "550e8400-e29b-41d4-a716-446655440002",
            "expires_at": malformed,
        });

        assert!(
            serde_json::from_value::<SecurityContext>(payload).is_err(),
            "{malformed} must not parse"
        );
    }
}

#[test]
fn json_with_an_expires_at_outside_rfc3339_years_in_utc_is_rejected() {
    // Both are valid RFC 3339 text, but once normalized to UTC the first is in
    // year 10000 and the second in year -1, neither of which RFC 3339 can carry.
    for edge in ["9999-12-31T23:59:59-01:00", "0000-01-01T00:00:00+01:00"] {
        let payload = serde_json::json!({
            "subject_id": "550e8400-e29b-41d4-a716-446655440001",
            "subject_tenant_id": "550e8400-e29b-41d4-a716-446655440002",
            "expires_at": edge,
        });

        let err = serde_json::from_value::<SecurityContext>(payload)
            .expect_err("an expiry outside the RFC 3339 years must be a decode error");
        assert!(err.to_string().contains("RFC 3339"), "{edge}: {err}");
        assert!(
            !err.to_string().contains(edge),
            "the input is not quoted: {err}"
        );
    }
}

#[test]
fn build_refuses_an_expires_at_year_rfc3339_cannot_carry() {
    let err = subject()
        .expires_at(utc(-1, time::Month::December, 31, 23, 0))
        .build()
        .expect_err("year -1 must not build");

    assert!(
        matches!(err, SecurityContextBuildError::ExpiresAtOutOfRange),
        "{err:?}"
    );
}

#[test]
fn build_accepts_the_first_and_last_rfc3339_years_and_they_serialize() {
    for (expires_at, text) in [
        (
            utc(0, time::Month::January, 1, 0, 0),
            "0000-01-01T00:00:00Z",
        ),
        (
            utc(9999, time::Month::December, 31, 23, 59),
            "9999-12-31T23:59:00Z",
        ),
    ] {
        let ctx = subject().expires_at(expires_at).build().unwrap();

        let json = serde_json::to_value(&ctx).expect("every context that builds serializes");
        assert_eq!(json["expires_at"], text);
        let back: SecurityContext = serde_json::from_value(json).unwrap();
        assert_eq!(back.expires_at(), Some(expires_at));
    }
}
