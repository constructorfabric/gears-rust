use crate::api::rest::error::{WRITE_UNKNOWN_DETAIL, for_facts, for_rest, for_reviews};
use crate::domain::error::DomainError;
use crate::domain::pagination::QueryError;
use crate::domain::profile::{FactCount, FullProfile};
use crate::domain::record_intake::{Place, Refusal, RefusalReason};
use crate::domain::subject_settings::SubjectKey;
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_db::DbError;
use toolkit_gts::gts_id;

const RECORD_RESOURCE_TYPE: &str = gts_id!("cf.connectors.core.record.v1~");
const PROFILE_RESOURCE_TYPE: &str = gts_id!("cf.construct.subject.profile.v1~");
const CHAT: &str = "gts.cf.connectors.core.record.v1~cf.construct.chat.message.v1~";

fn wire(err: DomainError) -> Problem {
    Problem::from(CanonicalError::from(err))
}

/// Everything a caller can read in a `Problem`, as one string.
fn visible_text(problem: &Problem) -> String {
    format!(
        "{} {} {} {}",
        problem.problem_type, problem.title, problem.detail, problem.context
    )
}

fn first_violation(problem: &Problem) -> &serde_json::Value {
    problem
        .context
        .get("field_violations")
        .and_then(|v| v.get(0))
        .expect("expected a field violation")
}

fn rest(err: DomainError) -> Problem {
    Problem::from(for_rest(err))
}

fn schema_violation() -> DomainError {
    DomainError::Refused(Refusal::new(
        RefusalReason::SchemaViolation,
        Some(CHAT),
        Place::pointer("/payload/role"),
        "enum",
    ))
}

#[test]
fn refused_on_the_route_is_422_naming_the_type_the_place_and_the_rule() {
    let problem = rest(schema_violation());

    assert_eq!(problem.status, Some(422));
    let violation = first_violation(&problem);
    assert_eq!(violation["field"], "/payload/role");
    assert_eq!(violation["description"], "enum");
    assert_eq!(violation["reason"], construct_sdk::reason::SCHEMA_VIOLATION);
    assert_eq!(
        problem
            .context
            .get("resource_type")
            .and_then(|v| v.as_str()),
        Some(RECORD_RESOURCE_TYPE),
    );
    assert_eq!(
        problem
            .context
            .get("resource_name")
            .and_then(|v| v.as_str()),
        Some(CHAT),
    );
}

#[test]
fn refused_for_an_in_process_caller_carries_no_http_status() {
    let error = CanonicalError::from(schema_violation());

    assert!(
        matches!(error, CanonicalError::InvalidArgument { .. }),
        "{error:?}"
    );
    // Without the REST override, the category's own status applies.
    assert_eq!(Problem::from(error).status, Some(400));
}

#[test]
fn a_refusal_of_the_whole_record_names_the_record_as_the_place() {
    let problem = rest(DomainError::Refused(Refusal::new(
        RefusalReason::ConnectorOff,
        None,
        Place::Whole,
        "the connector is off for the tenant",
    )));

    assert_eq!(problem.status, Some(422));
    let violation = first_violation(&problem);
    assert_eq!(violation["field"], "(record)");
    assert_eq!(violation["reason"], construct_sdk::reason::CONNECTOR_OFF);
    assert_eq!(
        problem
            .context
            .get("resource_name")
            .and_then(|v| v.as_str()),
        Some("record"),
    );
}

#[test]
fn other_errors_map_the_same_on_the_route_and_in_process() {
    for (on_route, in_process) in [
        (
            rest(DomainError::forbidden("x")),
            wire(DomainError::forbidden("x")),
        ),
        (
            rest(DomainError::Unavailable("x".to_owned())),
            wire(DomainError::Unavailable("x".to_owned())),
        ),
    ] {
        assert_eq!(on_route.status, in_process.status);
    }
}

#[test]
fn forbidden_maps_to_403_without_the_internal_message() {
    let problem = wire(DomainError::forbidden("denied by policy"));

    assert_eq!(problem.status, Some(403));
    assert_eq!(
        problem.context.get("reason").and_then(|v| v.as_str()),
        Some("ACCESS_DENIED"),
    );
    // The internal message stays out of the whole response, not only `detail`.
    assert!(!visible_text(&problem).contains("denied by policy"));
}

#[test]
fn a_caller_a_dependency_does_not_accept_maps_to_401_without_its_text() {
    let err = || DomainError::Unauthenticated("registry said: token tok-123 expired".to_owned());

    for problem in [rest(err()), wire(err())] {
        assert_eq!(problem.status, Some(401));
        assert_eq!(
            problem.context.get("reason").and_then(|v| v.as_str()),
            Some("AUTHN_FAILED"),
        );
        let text = visible_text(&problem);
        assert!(!text.contains("registry said"), "{text}");
        assert!(!text.contains("tok-123"), "{text}");
    }
}

#[test]
fn internal_maps_to_500_without_leaking_detail() {
    let problem = wire(DomainError::internal("connection string is secret"));

    assert_eq!(problem.status, Some(500));
    assert!(!problem.detail.contains("secret"));
}

#[test]
fn a_full_profile_maps_to_a_failed_precondition_without_leaking_detail() {
    let subject = SubjectKey {
        tenant_id: uuid::Uuid::new_v4(),
        subject_id: uuid::Uuid::new_v4(),
    };
    let problem = wire(DomainError::ProfileFull(FullProfile {
        subject,
        facts: FactCount::WouldHold(1000),
        limit: 999,
    }));

    assert_eq!(problem.status, Some(400));
    assert!(problem.problem_type.contains("failed_precondition"));
    assert_eq!(
        problem
            .context
            .get("resource_type")
            .and_then(|v| v.as_str()),
        Some(PROFILE_RESOURCE_TYPE),
    );
    let violation = &problem.context["violations"][0];
    assert_eq!(violation["type"], "PROFILE_FULL");
    assert_eq!(violation["subject"], "profile");
    assert!(
        violation["description"]
            .as_str()
            .is_some_and(|description| description.contains("remove facts")),
        "{violation}"
    );
    let text = visible_text(&problem);
    assert!(!text.contains(&subject.subject_id.to_string()));
    assert!(!text.contains(&subject.tenant_id.to_string()));
}

#[test]
fn database_maps_to_500_without_leaking_detail() {
    let problem = wire(DomainError::Database(DbError::InvalidConfig(
        "password=secret".to_owned(),
    )));

    assert_eq!(problem.status, Some(500));
    assert!(!problem.detail.contains("secret"));
}

#[test]
fn not_configured_maps_to_501_which_is_not_retried() {
    let problem = wire(DomainError::NotConfigured(
        "no processing identity is configured".to_owned(),
    ));

    assert_eq!(problem.status, Some(501));
    assert!(!visible_text(&problem).contains("processing identity"));
}

#[test]
fn unavailable_maps_to_503_without_leaking_detail() {
    let problem = wire(DomainError::Unavailable(
        "pdp at 10.0.0.7 timed out".to_owned(),
    ));

    assert_eq!(problem.status, Some(503));
    assert!(!visible_text(&problem).contains("10.0.0.7"));
}

#[test]
fn a_write_with_an_unknown_result_maps_to_503_that_says_it_may_have_been_stored() {
    let unknown = || {
        DomainError::WriteUnknown(
            "graph storage at 10.0.0.7: result unknown after 1 sends: no answer within 3s"
                .to_owned(),
        )
    };
    let on_the_facts_route = Problem::from(for_facts(unknown(), uuid::Uuid::new_v4()));
    let unavailable = wire(DomainError::Unavailable("graph storage is down".to_owned()));

    for problem in [wire(unknown()), on_the_facts_route] {
        assert_eq!(problem.status, Some(503));
        assert_eq!(problem.detail, WRITE_UNKNOWN_DETAIL);
        assert!(!visible_text(&problem).contains("10.0.0.7"));
    }
    assert_eq!(unavailable.status, Some(503));
    assert_ne!(unavailable.detail, WRITE_UNKNOWN_DETAIL);
}

#[test]
fn settings_errors_about_the_request_name_the_settings_resource() {
    use crate::api::rest::error::for_settings;

    // A refusal of another subject is the one error about the request the
    // settings routes give; a bad body is refused by the extractor.
    let cases = [(DomainError::forbidden("subject a may not read b"), 403)];
    for (error, status) in cases {
        let label = format!("{error:?}");
        let problem = Problem::from(for_settings(error));
        assert_eq!(problem.status, Some(status), "{label}");
        assert_eq!(
            problem
                .context
                .get("resource_type")
                .and_then(|v| v.as_str()),
            Some(crate::domain::subject_settings::SUBJECT_SETTINGS_TYPE),
            "{label}"
        );
        assert!(!visible_text(&problem).contains("may not read"), "{label}");
    }
}

#[test]
fn settings_failures_of_the_gear_map_as_everywhere_else() {
    use crate::api::rest::error::for_settings;

    let unavailable = Problem::from(for_settings(DomainError::Unavailable("down".to_owned())));
    let internal = Problem::from(for_settings(DomainError::internal("boom")));

    assert_eq!(unavailable.status, Some(503));
    assert_eq!(internal.status, Some(500));
}

/// A scope refusal with distinct ids, and the ids, none of which may reach the
/// answer.
fn out_of_scope() -> (DomainError, [uuid::Uuid; 4]) {
    use crate::domain::settings_scope::{ScopeRefusal, SettingsOutOfScope};

    let ids = [
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
    ];
    let error = DomainError::OutOfScope(SettingsOutOfScope {
        caller: ids[0],
        caller_tenant: ids[1],
        tenant_id: ids[2],
        subject_id: ids[3],
        refusal: ScopeRefusal::NotCovered,
    });
    (error, ids)
}

fn assert_access_denied_without(problem: &Problem, resource_type: &str, ids: &[uuid::Uuid]) {
    assert_eq!(problem.status, Some(403));
    assert_eq!(
        problem.context.get("reason").and_then(|v| v.as_str()),
        Some("ACCESS_DENIED"),
    );
    assert_eq!(
        problem
            .context
            .get("resource_type")
            .and_then(|v| v.as_str()),
        Some(resource_type),
    );
    let text = visible_text(problem);
    for id in ids {
        assert!(!text.contains(&id.to_string()), "{id} in {text}");
    }
}

#[test]
fn an_out_of_scope_settings_route_error_is_403_on_the_settings_resource_without_its_ids() {
    use crate::api::rest::error::for_settings;

    let (error, ids) = out_of_scope();
    let problem = Problem::from(for_settings(error));

    assert_access_denied_without(
        &problem,
        crate::domain::subject_settings::SUBJECT_SETTINGS_TYPE,
        &ids,
    );
}

#[test]
fn an_out_of_scope_error_on_the_record_path_is_403_without_its_ids() {
    let (on_route, ids) = out_of_scope();
    let (in_process, other_ids) = out_of_scope();

    assert_access_denied_without(&rest(on_route), RECORD_RESOURCE_TYPE, &ids);
    assert_access_denied_without(&wire(in_process), RECORD_RESOURCE_TYPE, &other_ids);
}

#[test]
fn an_out_of_scope_error_on_the_facts_route_answers_as_no_such_subject() {
    use crate::api::rest::error::for_facts;

    let (error, ids) = out_of_scope();
    let subject_id = ids[3];
    let problem = Problem::from(for_facts(error, subject_id));

    assert_eq!(problem.status, Some(404));
    let text = visible_text(&problem);
    for id in &ids[..3] {
        assert!(!text.contains(&id.to_string()), "{id} in {text}");
    }
}

#[test]
fn a_subject_that_is_not_visible_is_404_and_tells_nothing_more() {
    for problem in [
        wire(DomainError::NotVisible(
            "subject 42 has a profile".to_owned(),
        )),
        rest(DomainError::NotVisible(
            "subject 42 has a profile".to_owned(),
        )),
    ] {
        assert_eq!(problem.status, Some(404));
        assert_eq!(problem.detail, "no such subject");
        let text = visible_text(&problem);
        assert!(
            !text.contains("has a profile"),
            "the reason stays in the log: {text}"
        );
    }
}

#[test]
fn a_bad_query_of_the_reviewers_list_names_review_requests_and_the_part() {
    let problem = Problem::from(for_reviews(DomainError::InvalidQuery(QueryError::Filter(
        "unknown field `state`".to_owned(),
    ))));

    assert_eq!(problem.status, Some(400));
    assert_eq!(
        problem
            .context
            .get("resource_type")
            .and_then(|v| v.as_str()),
        Some(gts_id!("cf.construct.review.request.v1~")),
    );
    let violation = first_violation(&problem);
    assert_eq!(violation["field"], "$filter");
    assert_eq!(violation["reason"], "invalid_filter");
}
