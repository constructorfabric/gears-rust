use serde_json::json;
use time::OffsetDateTime;

use super::{AuthorityRecord, Verdict, questions};
use crate::domain::catalog::{Authority, AuthorityMode, CreatorCheck};

fn report_check() -> CreatorCheck {
    CreatorCheck {
        source: "/report_id".to_owned(),
        resource_type: "gts.acme.app.reports.report.v1~".to_owned(),
        action: "export".to_owned(),
    }
}

fn verified(checks: Vec<CreatorCheck>) -> Authority {
    Authority {
        mode: AuthorityMode::CreatorVerified,
        checks,
        max_verification_age_secs: None,
    }
}

fn verdict() -> Verdict {
    Verdict {
        resource_type: "gts.acme.app.reports.report.v1~".to_owned(),
        resource_id: "r-1".to_owned(),
        action: "export".to_owned(),
    }
}

#[test]
fn a_check_asks_about_the_resource_the_input_names() {
    let asked = questions(
        &verified(vec![report_check()]),
        &json!({"report_id": " r-1 "}),
    );
    assert_eq!(asked.expect("a question"), vec![verdict()]);
}

#[test]
fn an_input_that_names_no_resource_is_refused() {
    let authority = verified(vec![report_check()]);
    for input in [
        json!({}),
        json!({"report_id": 7}),
        json!({"report_id": "  "}),
    ] {
        assert!(questions(&authority, &input).is_err(), "{input}");
    }
}

#[test]
fn a_worker_mode_type_asks_nothing() {
    let authority = Authority {
        mode: AuthorityMode::Worker,
        checks: vec![report_check()],
        max_verification_age_secs: None,
    };
    assert_eq!(
        questions(&authority, &json!({})).expect("no questions"),
        Vec::new()
    );
}

#[test]
fn the_proof_grows_old_only_when_something_was_proved() {
    let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("a time");
    let later = now + time::Duration::seconds(60);
    let proved = AuthorityRecord::new(AuthorityMode::CreatorVerified, vec![verdict()], now, 60);
    assert!(!proved.expired(now));
    assert!(proved.expired(later));
    let nothing = AuthorityRecord::new(AuthorityMode::CreatorVerified, Vec::new(), now, 60);
    assert!(nothing.verified_until.is_none());
    assert!(!nothing.expired(later));
}

#[test]
fn the_stored_form_reads_back() {
    let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("a time");
    let record = AuthorityRecord::new(AuthorityMode::CreatorVerified, vec![verdict()], now, 60);
    assert_eq!(AuthorityRecord::from_json(&record.to_json()), record);
    let worker = AuthorityRecord::new(AuthorityMode::Worker, Vec::new(), now, 60);
    assert_eq!(AuthorityRecord::from_json(&worker.to_json()), worker);
    // The form of earlier versions: no expiry.
    let old = AuthorityRecord::from_json(&json!({"mode": "creator_verified", "verdicts": []}));
    assert!(!old.expired(now));
}
