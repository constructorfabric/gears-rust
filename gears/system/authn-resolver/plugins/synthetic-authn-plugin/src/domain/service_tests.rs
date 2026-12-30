use authn_resolver_sdk::{AuthenticationOutcome, RejectionReason};
use uuid::Uuid;

use super::Service;
use crate::config::SyntheticAuthNPluginConfig;

const TENANT: &str = "7a5e0000-0000-4000-8000-000000000001";
const SUBJECT: &str = "7a5e0000-0000-4000-a000-000000010003";

fn service(subject_type: Option<&str>) -> Service {
    Service::from_config(&SyntheticAuthNPluginConfig {
        vendor: "acme".to_owned(),
        priority: 1,
        token_prefix: "perf".to_owned(),
        token_scopes: vec!["read".to_owned()],
        subject_type: subject_type.map(str::to_owned),
    })
    .expect("valid")
}

fn refused(outcome: &AuthenticationOutcome) -> bool {
    matches!(outcome, AuthenticationOutcome::Rejected(rejection)
        if rejection.reason == RejectionReason::Invalid)
}

#[test]
fn the_token_names_the_tenant_and_the_subject() {
    let outcome = service(Some("user")).authenticate(&format!("perf.{TENANT}.{SUBJECT}"));
    let AuthenticationOutcome::Authenticated(result) = outcome else {
        panic!("a well-formed token is accepted");
    };
    let identity = &result.security_context;
    assert_eq!(identity.subject_id, Uuid::parse_str(SUBJECT).unwrap());
    assert_eq!(identity.subject_tenant_id, Uuid::parse_str(TENANT).unwrap());
    assert_eq!(identity.token_scopes, ["read"]);
    assert_eq!(identity.subject_type.as_deref(), Some("user"));
}

#[test]
fn without_a_configured_type_the_subject_has_none() {
    let outcome = service(None).authenticate(&format!("perf.{TENANT}.{SUBJECT}"));
    let AuthenticationOutcome::Authenticated(result) = outcome else {
        panic!("a well-formed token is accepted");
    };
    assert_eq!(result.security_context.subject_type, None);
}

#[test]
fn every_other_token_is_refused() {
    let service = service(None);
    let simple = Uuid::parse_str(TENANT).unwrap().as_simple().to_string();
    for token in [
        String::new(),
        "perf".to_owned(),
        format!("perf.{TENANT}"),
        format!("perf.{TENANT}."),
        format!("perf.{TENANT}.{SUBJECT}.more"),
        format!("perf.{TENANT}.not-a-uuid"),
        // Another prefix, a longer prefix, and no dot after the prefix.
        format!("prod.{TENANT}.{SUBJECT}"),
        format!("perfect.{TENANT}.{SUBJECT}"),
        format!("perf{TENANT}.{SUBJECT}"),
        // One identity has one token: other spellings of a UUID are refused.
        format!("perf.{simple}.{SUBJECT}"),
        format!("perf.{}.{SUBJECT}", TENANT.to_uppercase()),
        format!("perf.{{{TENANT}}}.{SUBJECT}"),
        format!(" perf.{TENANT}.{SUBJECT}"),
    ] {
        assert!(refused(&service.authenticate(&token)), "{token:?}");
    }
}

#[test]
fn a_prefix_that_is_not_a_word_makes_no_service() {
    let result = Service::from_config(&SyntheticAuthNPluginConfig {
        vendor: "acme".to_owned(),
        priority: 1,
        token_prefix: "a.b".to_owned(),
        token_scopes: Vec::new(),
        subject_type: None,
    });
    assert!(result.is_err());
}
