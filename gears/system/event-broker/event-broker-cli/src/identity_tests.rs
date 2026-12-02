use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{Identity, IdentitySource, TokenClaimsError, token_claims};
use crate::commands::auth::WhoamiReport;
use crate::output::OutputFormat;

const SUBJECT: Uuid = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa);
const TENANT: Uuid = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);

/// A JWT whose payload reads, with the claim names `sub2` and `tenant2`,
/// [`SUBJECT`] and [`TENANT`], issued by `ISSUER` until [`EXPIRES_AT`].
const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoxNzk2MjIzNjAwLCJzdWIyIjoiYWFhYWFhYWEtYWFhYS1hYWFhLWFhYWEtYWFhYWFhYWFhYWFhIiwidGVuYW50MiI6IjExMTExMTExLTExMTEtMTExMS0xMTExLTExMTExMTExMTExMSJ9.c2ln";
const ISSUER: &str = "https://idp.example/realms/r";
const EXPIRES_AT_EPOCH: i64 = 1_796_223_600;

const CLAIMS_JSON: &str = concat!(
    r#"{"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"11111111-1111-1111-1111-111111111111","#,
    r#""source":{"kind":"token-claims","issuer":"https://idp.example/realms/r","expires_at":"2026-12-02T15:00:00Z"},"#,
    r#""verification":"read locally, not verified"}"#,
    "\n"
);
const CONTEXT_JSON: &str = concat!(
    r#"{"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"11111111-1111-1111-1111-111111111111","#,
    r#""source":{"kind":"context"},"verification":"read locally, not verified"}"#,
    "\n"
);

/// The fixed JWT's payload's `exp`, as a timestamp.
fn expires_at() -> DateTime<Utc> {
    let Some(expires_at) = DateTime::from_timestamp(EXPIRES_AT_EPOCH, 0) else {
        panic!("the fixed expiry is a valid timestamp");
    };
    expires_at
}

#[test]
fn the_jwt_payload_gives_the_claims_with_the_contexts_names() {
    let claims = token_claims(JWT, "sub2", "tenant2");
    let Ok(claims) = claims else {
        panic!("the fixed JWT's payload does not read");
    };

    assert_eq!(claims.subject(), SUBJECT);
    assert_eq!(claims.tenant(), TENANT);
    assert_eq!(claims.issuer(), ISSUER);
    assert_eq!(claims.expires_at(), expires_at());

    let cases = [
        (
            "two segments",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIn0",
            TokenClaimsError::NotJwt,
        ),
        (
            "a payload that is not JSON",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.bm90IGpzb24.c2ln",
            TokenClaimsError::NotJwt,
        ),
        (
            "no subject claim",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoxNzk2MjIzNjAwLCJ0ZW5hbnQyIjoiMTExMTExMTEtMTExMS0xMTExLTExMTEtMTExMTExMTExMTExIn0.c2ln",
            TokenClaimsError::MissingClaim {
                claim: "sub2".to_owned(),
            },
        ),
        (
            "no tenant claim",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoxNzk2MjIzNjAwLCJzdWIyIjoiYWFhYWFhYWEtYWFhYS1hYWFhLWFhYWEtYWFhYWFhYWFhYWFhIn0.c2ln",
            TokenClaimsError::MissingClaim {
                claim: "tenant2".to_owned(),
            },
        ),
        (
            "no issuer",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJleHAiOjE3OTYyMjM2MDAsInN1YjIiOiJhYWFhYWFhYS1hYWFhLWFhYWEtYWFhYS1hYWFhYWFhYWFhYWEiLCJ0ZW5hbnQyIjoiMTExMTExMTEtMTExMS0xMTExLTExMTEtMTExMTExMTExMTExIn0.c2ln",
            TokenClaimsError::MissingClaim {
                claim: "iss".to_owned(),
            },
        ),
        (
            "no expiry",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwic3ViMiI6ImFhYWFhYWFhLWFhYWEtYWFhYS1hYWFhLWFhYWFhYWFhYWFhYSIsInRlbmFudDIiOiIxMTExMTExMS0xMTExLTExMTEtMTExMS0xMTExMTExMTExMTEifQ.c2ln",
            TokenClaimsError::MissingClaim {
                claim: "exp".to_owned(),
            },
        ),
        (
            "an expiry that is not a number",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoiMTc5NjIyMzYwMCIsInN1YjIiOiJhYWFhYWFhYS1hYWFhLWFhYWEtYWFhYS1hYWFhYWFhYWFhYWEiLCJ0ZW5hbnQyIjoiMTExMTExMTEtMTExMS0xMTExLTExMTEtMTExMTExMTExMTExIn0.c2ln",
            TokenClaimsError::MissingClaim {
                claim: "exp".to_owned(),
            },
        ),
        (
            "a subject that is not a UUID",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoxNzk2MjIzNjAwLCJzdWIyIjoibm90LWEtdXVpZCIsInRlbmFudDIiOiIxMTExMTExMS0xMTExLTExMTEtMTExMS0xMTExMTExMTExMTEifQ.c2ln",
            TokenClaimsError::MissingClaim {
                claim: "sub2".to_owned(),
            },
        ),
    ];
    for (case, token, expected) in cases {
        let Err(error) = token_claims(token, "sub2", "tenant2") else {
            panic!("case {case}: the token read as claims");
        };
        assert_eq!(error, expected, "case {case}");
        assert_eq!(error.to_string(), expected.to_string(), "case {case}");
        assert!(
            !error.to_string().contains(token),
            "case {case}: the error quotes the token"
        );
    }
}

#[test]
fn whoami_reports_the_claims_and_their_source() {
    let claims = token_claims(JWT, "sub2", "tenant2");
    let Ok(claims) = claims else {
        panic!("the fixed JWT's payload does not read");
    };
    let claims_identity = Identity::from_token_claims(claims);
    let claims_report = WhoamiReport::from(&claims_identity);
    let claims_json = claims_report.render(OutputFormat::Json);
    let Ok(claims_json) = claims_json else {
        panic!("the whoami report cannot be rendered");
    };

    assert_eq!(claims_json, CLAIMS_JSON);
    assert_eq!(
        claims_identity.source(),
        &IdentitySource::TokenClaims {
            issuer: ISSUER.to_owned(),
            expires_at: expires_at(),
        }
    );

    let context_identity = Identity::from_context(SUBJECT, TENANT);
    let context_report = WhoamiReport::from(&context_identity);
    let context_json = context_report.render(OutputFormat::Json);
    let Ok(context_json) = context_json else {
        panic!("the whoami report cannot be rendered");
    };

    assert_eq!(context_json, CONTEXT_JSON);
}
