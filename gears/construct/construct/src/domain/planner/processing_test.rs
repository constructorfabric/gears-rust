use std::sync::Arc;
use std::time::Duration;

use construct_sdk::gts::ENRICHMENT_FACT_CANDIDATE_TYPE;
use serde_json::json;
use tokio::time::Instant;

use super::processing::{Changes, ManageDeadlines, Managed, NothingStored, Written};
use super::test_data::{
    AGENT, Answer, Chain, LaterReads, Profiles, SUBJECT, TENANT, Writer, adding_rust, done,
    node_key, screen_text, tool_calls,
};
use crate::domain::error::DomainError;
use crate::domain::model_client::ModelError;
use crate::domain::plan::{Change, Origin};
use crate::domain::profile::Mark;
use crate::domain::record_intake::{DropEvent, DropReason, DropStage, ReceivedRecord};
use crate::domain::sensitive_data::SensitiveDataKind;
use crate::test_support::{FailingCheck, example_records, received_chat_record};

fn record() -> ReceivedRecord {
    received_chat_record(TENANT, SUBJECT)
}

fn candidate() -> ReceivedRecord {
    let mut candidate = record();
    candidate.envelope.type_id = ENRICHMENT_FACT_CANDIDATE_TYPE.to_owned();
    candidate.record = example_records().swap_remove(1);
    candidate.record["subject_id"] = json!(SUBJECT);
    candidate
}

fn dropped(stage: DropStage, reason: DropReason) -> Vec<DropEvent> {
    vec![DropEvent::for_record(&record(), stage, reason)]
}

#[tokio::test]
async fn an_admitted_plan_is_written_once() {
    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);

    chain.process(&record()).await;

    let plans = chain.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert_eq!(
        (plan.tenant_id, plan.subject_id, plan.steps.len()),
        (TENANT, SUBJECT, 1)
    );
    assert!(chain.events.taken().is_empty());
}

/// A record taken before an erasure and processed after it is dropped at
/// Admission, though personalization is on again, and a record taken in the
/// current generation is written.
#[tokio::test]
async fn a_record_taken_before_an_erasure_is_dropped_after_it_though_personalization_is_on() {
    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    chain.generations.erase();

    chain.process(&record()).await;

    assert!(chain.writer.plans().is_empty(), "nothing is written");
    assert_eq!(
        chain.events.taken(),
        dropped(DropStage::Admission, DropReason::ErasedSinceTaken)
    );

    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    chain.generations.erase();
    let taken_after = ReceivedRecord {
        generation: 1,
        ..record()
    };

    chain.process(&taken_after).await;

    assert_eq!(
        chain.writer.plans().len(),
        1,
        "a record of the new generation is written"
    );
}

#[tokio::test]
async fn a_write_conflict_plans_again_on_a_new_read_of_the_profile() {
    let chain = Chain::new(
        adding_rust(2),
        &[Ok(Written::Conflict), Ok(Written::Stored)],
    );

    chain.process(&record()).await;

    assert_eq!((chain.reads(), chain.writer.plans().len()), (2, 2));
    assert_eq!(chain.model.requests().len(), 4, "two rounds per plan");
    assert!(chain.events.taken().is_empty());
}

#[tokio::test]
async fn a_conflict_on_every_rerun_drops_the_record_at_the_writer() {
    let chain = Chain::new(adding_rust(3), &[Ok(Written::Conflict)]);

    chain.process(&record()).await;

    assert_eq!(
        chain.writer.plans().len(),
        3,
        "the first write and two reruns"
    );
    assert_eq!(
        chain.events.taken(),
        dropped(DropStage::Writer, DropReason::RerunLimit)
    );
}

#[tokio::test]
async fn each_failure_drops_the_record_at_its_stage() {
    let no_context = Chain {
        contexts: false,
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let no_profile = Chain {
        profiles: Arc::new(Profiles {
            failing: true,
            ..Profiles::default()
        }),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let no_rules = Chain {
        rules: Err(|| DomainError::Unavailable("settings service is down".to_owned())),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let no_write = Chain::new(adding_rust(1), &[Err(())]);

    for (chain, stage) in [
        (no_context, DropStage::Planner),
        (no_profile, DropStage::Planner),
        (no_rules, DropStage::Admission),
        (no_write, DropStage::Writer),
    ] {
        chain.process(&record()).await;

        assert_eq!(
            chain.events.taken(),
            dropped(stage, DropReason::ProcessingFailed)
        );
    }
}

#[tokio::test]
async fn a_record_the_planner_does_not_decide_on_is_dropped_before_the_profile_is_read() {
    let mut no_subject = record();
    no_subject.envelope.subject_id = None;
    let mut mastery = record();
    mastery.envelope.type_id = construct_sdk::gts::MASTERY_STUDENT_MASTERY_TYPE.to_owned();
    let mut catalog = record();
    catalog.envelope.type_id = construct_sdk::gts::MASTERY_COURSE_CATALOG_TYPE.to_owned();
    catalog.envelope.subject_id = None;
    let mut assistant = record();
    assistant.record["payload"]["role"] = json!("assistant");

    for received in [no_subject, mastery, catalog, assistant] {
        let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);

        chain.process(&received).await;

        assert_eq!(chain.reads(), 0, "{}", received.envelope.type_id);
        assert!(chain.model.requests().is_empty());
        assert_eq!(
            chain.events.taken(),
            vec![DropEvent::for_record(
                &received,
                DropStage::Planner,
                DropReason::NotPlanned
            )]
        );
    }
}

#[tokio::test]
async fn a_plan_without_steps_writes_nothing() {
    let chain = Chain::new(vec![Ok(done(900))], &[Ok(Written::Stored)]);

    chain.process(&record()).await;

    assert!(chain.writer.plans().is_empty());
    assert!(chain.events.taken().is_empty());
}

#[tokio::test]
async fn a_plan_a_stage_drops_is_not_written_and_dropped_once() {
    let failing_check = Chain {
        checks: vec![Arc::new(FailingCheck(SensitiveDataKind::Health))],
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let mut personalization_off = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    personalization_off.settings.personalization_enabled = false;
    let model_down = Chain::new(vec![Err(ModelError::Timeout)], &[Ok(Written::Stored)]);

    for (chain, stage, reason) in [
        (failing_check, DropStage::Checks, DropReason::CheckFailed),
        (
            personalization_off,
            DropStage::Admission,
            DropReason::PersonalizationOff,
        ),
        (model_down, DropStage::Planner, DropReason::ModelFailed),
    ] {
        chain.process(&record()).await;

        assert!(chain.writer.plans().is_empty());
        let events = chain.events.taken();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!((events[0].stage, events[0].reason), (stage, reason));
    }
}

/// A person's forget of a node another screen text taught holds against every later screen text or fact candidate,
/// while a chat message still adds the node again: the person said it.
#[tokio::test]
async fn a_guess_never_adds_again_a_node_the_person_forgot_from_another_screen_text() {
    let forgot_orion = Mark {
        kind: "project".to_owned(),
        key: Mark::identity("name", &json!({ "name": "Orion" })).expect("a name"),
        tool: "chat_engine".to_owned(),
        message: "screen/0a1b2c3d/sha256:5e2d".to_owned(),
    };
    for (record, adds) in [
        (screen_text(), false),
        (candidate(), false),
        (record(), true),
    ] {
        let adds_orion = Ok(tool_calls(
            &[(
                "add",
                json!({ "kind": "project", "value": { "name": "Orion" }, "confidence": 0.7 }),
            )],
            900,
        ));
        let chain = Chain {
            profiles: Arc::new(Profiles {
                marks: vec![forgot_orion.clone()],
                ..Profiles::default()
            }),
            ..Chain::new(vec![adds_orion, Ok(done(950))], &[Ok(Written::Stored)])
        };

        chain.process(&record).await;

        assert_eq!(
            chain.writer.plans().len(),
            usize::from(adds),
            "{}",
            record.envelope.type_id
        );
        assert!(chain.events.taken().is_empty());
    }
}

#[tokio::test]
async fn a_fact_candidate_or_a_screen_text_never_removes_or_replaces_a_value() {
    for record in [candidate(), screen_text()] {
        only_adds(&record).await;
    }
}

async fn only_adds(record: &ReceivedRecord) {
    let remove = ("remove", json!({ "number": 3, "confidence": 0.8 }));
    let replace = (
        "replace",
        json!({ "number": 1, "value": { "name": "Jane Doe", "profession": "professor" }, "confidence": 0.8 }),
    );
    let add = (
        "add",
        json!({ "kind": "project", "value": { "name": "Orion" }, "confidence": 0.8 }),
    );
    let only_taking_away = Chain::new(
        vec![
            Ok(tool_calls(&[remove.clone(), replace.clone()], 900)),
            Ok(done(950)),
        ],
        &[Ok(Written::Stored)],
    );
    let also_adding = Chain::new(
        vec![Ok(tool_calls(&[remove, replace, add], 900)), Ok(done(950))],
        &[Ok(Written::Stored)],
    );

    only_taking_away.process(record).await;
    also_adding.process(record).await;

    assert!(
        only_taking_away.writer.plans().is_empty(),
        "{}",
        record.envelope.type_id
    );
    let plans = also_adding.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert!(
        matches!(
            plan.steps.as_slice(),
            [step] if matches!(step.change, Change::AddEntity { .. } | Change::AddProperty { .. })
        ),
        "only the add of {} is written: {plan:?}",
        record.envelope.type_id
    );
}

/// A removal or a replacement is refused when the model calls it, not only dropped from the plan: else what it took
/// from the draft would let the model add again a node, a single node or a link the profile still holds.
#[tokio::test]
async fn a_record_that_only_adds_cannot_add_again_what_a_refused_step_took_away() {
    for record in [candidate(), screen_text()] {
        let calls = [
            ("remove", json!({ "number": 1, "confidence": 0.7 })),
            (
                "add",
                json!({ "kind": "me", "value": { "name": "Dana" }, "confidence": 0.7 }),
            ),
            (
                "replace",
                json!({ "number": 3, "value": { "name": "Orion" }, "confidence": 0.7 }),
            ),
            (
                "add",
                json!({ "kind": "project", "value": { "name": "Atlas" }, "confidence": 0.7 }),
            ),
            ("remove", json!({ "number": 5, "confidence": 0.7 })),
            (
                "link",
                json!({ "kind": "works_on", "from": 2, "to": 3, "fields": { "role": "lead" }, "confidence": 0.7 }),
            ),
        ];
        let chain = Chain::new(
            vec![Ok(tool_calls(&calls, 900)), Ok(done(950))],
            &[Ok(Written::Stored)],
        );

        chain.process(&record).await;

        let plans = chain.writer.plans();
        assert!(
            plans.iter().all(|plan| plan.steps.is_empty()),
            "{}: the profile keeps its one `me`, its Atlas and its link: {plans:?}",
            record.envelope.type_id
        );
    }
}

/// The fact `number` of the test profile, of `category`, under an open review request.
fn node_under_review(
    chain: &Chain,
    category: crate::domain::profile::Category,
    number: usize,
    value: serde_json::Value,
) {
    let mut fact = crate::test_support::stored_fact(category, category.name(), value, 1);
    fact.node_key = node_key(number);
    chain.reviews.open_on(
        crate::domain::subject_settings::SubjectKey {
            tenant_id: TENANT,
            subject_id: SUBJECT,
        },
        &fact,
    );
}

/// The project, fact 3, under an open review request.
fn project_under_review(chain: &Chain) {
    node_under_review(
        chain,
        crate::domain::profile::Category::PROJECT,
        3,
        json!({ "name": "Atlas" }),
    );
}

#[tokio::test]
async fn a_record_that_only_names_facts_again_is_written_without_those_under_review() {
    let atlas = (
        "add",
        json!({ "kind": "project", "value": { "name": "Atlas" }, "confidence": 0.9 }),
    );
    let priya = (
        "add",
        json!({ "kind": "person", "value": { "name": "Priya Shah", "space": "work" }, "confidence": 0.9 }),
    );
    let chain = Chain::new(
        vec![Ok(tool_calls(&[atlas, priya], 900)), Ok(done(950))],
        &[Ok(Written::Stored)],
    );
    project_under_review(&chain);

    chain.process(&record()).await;

    let plans = chain.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert!(plan.steps.is_empty(), "{plan:?}");
    assert_eq!(plan.restated, [node_key(2)]);
    assert!(chain.events.taken().is_empty(), "the record is not dropped");
}

#[tokio::test]
async fn a_record_that_only_names_facts_again_is_written_again_after_a_conflict_without_the_model()
{
    let names_again = Ok(tool_calls(
        &[(
            "add",
            json!({ "kind": "person", "value": { "name": "Priya Shah", "space": "work" }, "confidence": 0.9 }),
        )],
        900,
    ));
    let chain = Chain::new(
        vec![names_again, Ok(done(950))],
        &[Ok(Written::Conflict), Ok(Written::Stored)],
    );

    chain.process(&record()).await;

    let plans = chain.writer.plans();
    let [first, again] = plans.as_slice() else {
        panic!("a write and one again: {plans:?}");
    };
    assert!(
        first.steps.is_empty() && again.steps.is_empty(),
        "{plans:?}"
    );
    assert_eq!(first.restated, [node_key(2)]);
    assert_eq!(again.restated, [node_key(2)]);
    assert_eq!(
        (first.profile_version, again.profile_version),
        (Some(7), Some(8)),
        "written again on the new read"
    );
    assert_eq!(
        chain.model.requests().len(),
        2,
        "one planner run of two rounds"
    );
    assert!(chain.events.taken().is_empty(), "the record is not dropped");
}

#[tokio::test]
async fn a_record_that_only_names_facts_gone_since_a_conflict_writes_nothing_again() {
    let names_again = Ok(tool_calls(
        &[(
            "add",
            json!({ "kind": "person", "value": { "name": "Priya Shah", "space": "work" }, "confidence": 0.9 }),
        )],
        900,
    ));
    let chain = Chain {
        profiles: Arc::new(Profiles {
            later: LaterReads::NoFacts,
            ..Profiles::default()
        }),
        ..Chain::new(
            vec![names_again, Ok(done(950))],
            &[Ok(Written::Conflict), Ok(Written::Stored)],
        )
    };

    chain.process(&record()).await;

    assert_eq!((chain.reads(), chain.writer.plans().len()), (2, 1));
    assert!(chain.events.taken().is_empty(), "the record is not dropped");
}

/// Names Priya, fact 2, again, and the first write loses a conflict.
fn restating_after_a_conflict(profiles: Profiles) -> Chain {
    let names_again = Ok(tool_calls(
        &[(
            "add",
            json!({ "kind": "person", "value": { "name": "Priya Shah", "space": "work" }, "confidence": 0.9 }),
        )],
        900,
    ));
    Chain {
        profiles: Arc::new(profiles),
        ..Chain::new(
            vec![names_again, Ok(done(950))],
            &[Ok(Written::Conflict), Ok(Written::Stored)],
        )
    }
}

#[tokio::test]
async fn a_record_that_only_names_a_fact_whose_value_changed_since_a_conflict_writes_nothing_again()
{
    let chain = restating_after_a_conflict(Profiles {
        later: LaterReads::OtherValues,
        ..Profiles::default()
    });

    chain.process(&record()).await;

    assert_eq!((chain.reads(), chain.writer.plans().len()), (2, 1));
    assert!(chain.events.taken().is_empty(), "the record is not dropped");
}

#[tokio::test]
async fn a_record_that_only_names_a_fact_put_under_review_since_a_conflict_writes_nothing_again() {
    let chain = restating_after_a_conflict(Profiles::default());
    let reviews = Arc::clone(&chain.reviews);
    *chain.profiles.between.lock().unwrap() = Some(Box::new(move || {
        let mut fact = crate::test_support::stored_fact(
            crate::domain::profile::Category::PERSON,
            "person",
            json!({ "name": "Priya Shah", "space": "work" }),
            1,
        );
        fact.node_key = node_key(2);
        reviews.open_on(
            crate::domain::subject_settings::SubjectKey {
                tenant_id: TENANT,
                subject_id: SUBJECT,
            },
            &fact,
        );
    }));

    chain.process(&record()).await;

    assert_eq!((chain.reads(), chain.writer.plans().len()), (2, 1));
}

#[tokio::test]
async fn a_record_that_only_names_facts_again_is_dropped_after_a_conflict_when_an_erasure_ended_since()
 {
    let chain = restating_after_a_conflict(Profiles::default());
    let generations = Arc::clone(&chain.generations);
    *chain.profiles.between.lock().unwrap() = Some(Box::new(move || generations.erase()));

    chain.process(&record()).await;

    assert_eq!((chain.reads(), chain.writer.plans().len()), (2, 1));
    assert_eq!(
        chain.events.taken(),
        dropped(DropStage::Admission, DropReason::ErasedSinceTaken)
    );
}

#[tokio::test]
async fn a_step_on_a_fact_under_review_is_dropped_and_the_rest_written() {
    let remove_skill = ("remove", json!({ "number": 3, "confidence": 0.9 }));
    let replace_role = (
        "replace",
        json!({ "number": 1, "value": { "name": "Jane Doe", "profession": "professor" }, "confidence": 0.9 }),
    );
    let chain = Chain::new(
        vec![
            Ok(tool_calls(&[remove_skill, replace_role], 900)),
            Ok(done(950)),
        ],
        &[Ok(Written::Stored)],
    );
    project_under_review(&chain);

    chain.process(&record()).await;

    let plans = chain.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert!(
        matches!(
            plan.steps.as_slice(),
            [step] if matches!(&step.change, Change::ReplaceEntity { old, .. } if *old == node_key(1))
        ),
        "only the role's replace is written: {plan:?}"
    );
    assert!(chain.events.taken().is_empty(), "the record is not dropped");
}

#[tokio::test]
async fn a_call_whose_only_step_is_on_a_fact_under_review_stores_nothing() {
    let chain = Chain::new(removing_the_project(), &[Ok(Written::Stored)]);
    project_under_review(&chain);

    let managed = chain.manage(in_a_while()).await.expect("an answer");

    assert_eq!(managed, Managed::NothingStored(NothingStored::UnderReview));
    assert_eq!(NothingStored::UnderReview.name(), "under_review");
    assert!(chain.writer.plans().is_empty());
}

#[tokio::test]
async fn an_unreadable_review_store_drops_the_record_at_the_planner() {
    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    chain
        .reviews
        .down
        .store(true, std::sync::atomic::Ordering::SeqCst);

    chain.process(&record()).await;

    assert!(chain.writer.plans().is_empty());
    assert_eq!(
        chain.events.taken(),
        dropped(DropStage::Planner, DropReason::ProcessingFailed)
    );
}

fn in_a_while() -> ManageDeadlines {
    let now = Instant::now();
    ManageDeadlines {
        before_write: now + Duration::from_secs(20),
        answer: now + Duration::from_secs(27),
    }
}

/// Deadlines whose steps before the write end in 50 ms.
fn soon_before_the_write() -> ManageDeadlines {
    ManageDeadlines {
        before_write: Instant::now() + Duration::from_millis(50),
        ..in_a_while()
    }
}

#[tokio::test]
async fn a_manage_call_reads_the_facts_under_review_as_construct_not_as_the_agent() {
    let chain = Chain::new(removing_the_project(), &[Ok(Written::Stored)]);
    project_under_review(&chain);

    let managed = chain
        .manage_as(toolkit_security::AccessScope::deny_all(), in_a_while())
        .await
        .expect("an answer");

    assert_eq!(managed, Managed::NothingStored(NothingStored::UnderReview));
    assert_eq!(
        *chain.reviews.under_review_scopes.lock().unwrap(),
        [crate::test_support::processing_context(TENANT).1],
        "an agent scope that reaches no request does not unfreeze its fact"
    );
}

#[tokio::test]
async fn a_manage_call_drops_only_the_steps_on_a_fact_under_review() {
    let remove_skill = ("remove", json!({ "number": 3, "confidence": 0.9 }));
    let replace_role = (
        "replace",
        json!({ "number": 1, "value": { "name": "Jane Doe", "profession": "professor" }, "confidence": 0.9 }),
    );
    let chain = Chain::new(
        vec![
            Ok(tool_calls(&[remove_skill, replace_role], 900)),
            Ok(done(950)),
        ],
        &[Ok(Written::Stored)],
    );
    project_under_review(&chain);

    let managed = chain.manage(in_a_while()).await.expect("an answer");

    assert_eq!(
        managed,
        Managed::Stored(Changes {
            added: 0,
            replaced: 1,
            removed: 0
        })
    );
}

#[tokio::test]
async fn a_manage_call_with_the_review_store_down_writes_nothing() {
    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    chain
        .reviews
        .down
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let managed = chain.manage(in_a_while()).await;

    assert!(
        matches!(managed, Err(DomainError::Unavailable(_))),
        "{managed:?}"
    );
    assert!(chain.writer.plans().is_empty());
}

#[tokio::test]
async fn what_a_subject_told_an_agent_is_written_and_counted() {
    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);

    let managed = chain.manage(in_a_while()).await.expect("an answer");

    assert_eq!(
        managed,
        Managed::Stored(Changes {
            added: 1,
            replaced: 0,
            removed: 0
        })
    );
    let plans = chain.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert_eq!(plan.origin, Origin::Agent { agent: AGENT });
}

#[tokio::test]
async fn a_conflict_plans_the_message_again_on_a_new_read() {
    let chain = Chain::new(
        adding_rust(2),
        &[Ok(Written::Conflict), Ok(Written::Stored)],
    );

    let managed = chain.manage(in_a_while()).await.expect("an answer");

    assert!(matches!(managed, Managed::Stored(_)), "{managed:?}");
    assert_eq!((chain.reads(), chain.writer.plans().len()), (2, 2));
}

#[tokio::test]
async fn a_call_that_stores_nothing_answers_why_and_sends_no_record_drop_event() {
    let failing_check = Chain {
        checks: vec![Arc::new(FailingCheck(SensitiveDataKind::Health))],
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let mut personalization_off = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    personalization_off.settings.personalization_enabled = false;
    let cases = [
        (
            Chain::new(vec![Ok(done(900))], &[Ok(Written::Stored)]),
            NothingStored::NoChange,
        ),
        (
            Chain::new(vec![Err(ModelError::Timeout)], &[Ok(Written::Stored)]),
            NothingStored::Dropped(DropReason::ModelFailed),
        ),
        (
            failing_check,
            NothingStored::Dropped(DropReason::CheckFailed),
        ),
        (
            personalization_off,
            NothingStored::Dropped(DropReason::PersonalizationOff),
        ),
        (
            Chain::new(adding_rust(3), &[Ok(Written::Conflict)]),
            NothingStored::Dropped(DropReason::RerunLimit),
        ),
    ];

    for (chain, nothing) in cases {
        let managed = chain.manage(in_a_while()).await.expect("an answer");

        assert_eq!(managed, Managed::NothingStored(nothing));
        assert!(chain.events.taken().is_empty(), "{nothing:?}");
    }
}

#[tokio::test]
async fn the_deadline_cuts_off_the_steps_before_the_write() {
    let chain = Chain {
        profiles: Arc::new(Profiles {
            hanging: true,
            ..Profiles::default()
        }),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };

    let managed = chain
        .manage(soon_before_the_write())
        .await
        .expect("an answer");

    assert_eq!(managed, Managed::NothingStored(NothingStored::Timeout));
    assert!(chain.writer.plans().is_empty());
}

#[tokio::test]
async fn a_write_that_started_is_awaited_past_the_deadline_before_the_write() {
    let chain = Chain {
        writer: Arc::new(Writer {
            takes: Duration::from_millis(200),
            ..Arc::into_inner(Writer::answering(&[Ok(Written::Stored)])).expect("one owner")
        }),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };

    let managed = chain
        .manage(soon_before_the_write())
        .await
        .expect("an answer");

    assert!(matches!(managed, Managed::Stored(_)), "{managed:?}");
}

#[tokio::test(start_paused = true)]
async fn a_record_admitted_on_a_settings_read_past_the_budget_is_not_written() {
    use crate::domain::profile_writes::WRITE_BUDGET;

    // An erasure waits out every write admitted before its mark, counting the
    // budget from Admission's read; a read answered later admits nothing.
    let chain = Chain {
        settings_delay: WRITE_BUDGET + Duration::from_secs(1),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let started = Instant::now();

    chain.process(&record()).await;

    assert_eq!(started.elapsed(), WRITE_BUDGET);
    assert!(chain.writer.plans().is_empty(), "nothing is written");
}

#[tokio::test(start_paused = true)]
async fn an_agents_plan_admitted_on_a_settings_read_past_the_budget_is_not_written() {
    use crate::domain::profile_writes::WRITE_BUDGET;

    let chain = Chain {
        settings_delay: WRITE_BUDGET + Duration::from_secs(1),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };

    let now = Instant::now();
    let answered = chain
        .manage(ManageDeadlines {
            before_write: now + WRITE_BUDGET * 3,
            answer: now + WRITE_BUDGET * 4,
        })
        .await;

    assert!(
        matches!(answered, Err(DomainError::Unavailable(_))),
        "{answered:?}"
    );
    assert!(chain.writer.plans().is_empty(), "nothing is written");
}

#[tokio::test(start_paused = true)]
async fn a_records_write_that_never_ends_is_dropped_at_the_writer_limit() {
    let chain = Chain {
        writer: Arc::new(Writer {
            takes: crate::domain::profile_writes::WRITER_LIMIT * 2,
            ..Arc::into_inner(Writer::answering(&[Ok(Written::Stored)])).expect("one owner")
        }),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };
    let started = Instant::now();

    chain.process(&record()).await;

    // An erasure waits out every write admitted before its mark; a write
    // that ran on would outlast that wait.
    assert_eq!(
        started.elapsed(),
        crate::domain::profile_writes::WRITER_LIMIT
    );
    assert_eq!(
        chain.events.taken(),
        dropped(DropStage::Writer, DropReason::ProcessingFailed)
    );
}

#[tokio::test]
async fn the_write_runs_by_the_answer_deadline() {
    let chain = Chain::new(adding_rust(1), &[Ok(Written::Stored)]);
    let deadlines = in_a_while();

    chain.manage(deadlines).await.expect("an answer");

    assert_eq!(chain.writer.deadlines(), vec![deadlines.answer]);
}

#[tokio::test]
async fn an_unreachable_profile_is_an_error() {
    let chain = Chain {
        profiles: Arc::new(Profiles {
            failing: true,
            ..Profiles::default()
        }),
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };

    assert!(chain.manage(in_a_while()).await.is_err());
}

fn removing_the_project() -> Vec<Answer> {
    vec![
        Ok(tool_calls(
            &[("remove", json!({ "number": 3, "confidence": 0.9 }))],
            900,
        )),
        Ok(done(950)),
    ]
}

fn commitment_under_review(chain: &Chain) {
    node_under_review(
        chain,
        crate::domain::profile::Category::COMMITMENT,
        4,
        json!({ "kind": "action", "text": "book the review" }),
    );
}

#[tokio::test]
async fn a_removal_that_would_take_a_node_under_review_with_it_is_dropped() {
    // Line 4, the commitment the project owns, is under review; the model removes the project, line 3.
    let chain = Chain::new(removing_the_project(), &[Ok(Written::Stored)]);
    commitment_under_review(&chain);

    chain.process(&record()).await;

    assert!(
        chain.writer.plans().is_empty(),
        "the removal would delete the commitment under review"
    );
}

#[tokio::test]
async fn a_manage_call_drops_a_removal_that_would_take_a_node_under_review() {
    let chain = Chain::new(removing_the_project(), &[Ok(Written::Stored)]);
    commitment_under_review(&chain);

    let managed = chain.manage(in_a_while()).await.expect("an answer");

    assert_eq!(managed, Managed::NothingStored(NothingStored::UnderReview));
    assert!(chain.writer.plans().is_empty());
}

#[tokio::test]
async fn a_removal_goes_through_while_a_node_it_does_not_take_is_under_review() {
    // Line 1, the person's own node, is under review; the project and its commitment are not.
    let chain = Chain::new(removing_the_project(), &[Ok(Written::Stored)]);
    node_under_review(
        &chain,
        crate::domain::profile::Category::ME,
        1,
        json!({ "name": "Jane Doe" }),
    );

    chain.process(&record()).await;

    let plans = chain.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert!(matches!(
        plan.steps.as_slice(),
        [step] if matches!(&step.change, Change::RemoveEntity { entity } if *entity == node_key(3))
    ));
}

fn candidate_kinds(chain: &Chain) -> Vec<(String, String, usize)> {
    chain
        .profiles
        .candidates
        .lock()
        .unwrap()
        .iter()
        .map(|held| (held.kind.clone(), held.key.clone(), held.signals.len()))
        .collect()
}

/// What fits a kind and matches nothing stored is held after one message: nothing is written but the candidate.
#[tokio::test]
async fn a_new_entity_is_held_as_a_candidate_and_not_shown() {
    let chain = Chain {
        promotion: 2,
        ..Chain::new(adding_rust(1), &[Ok(Written::Stored)])
    };

    let managed = chain
        .manage_saying("Orion is my new project.", in_a_while())
        .await
        .expect("an answer");

    assert_eq!(managed, Managed::NothingStored(NothingStored::Held));
    let plans = chain.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert!(plan.steps.is_empty(), "no node is added: {plan:?}");
    chain.keep_candidates();
    assert_eq!(
        candidate_kinds(&chain),
        [("project".to_owned(), "orion".to_owned(), 1)]
    );
}

/// A later message that says it again takes the candidate over the threshold, and the node is added by that very
/// write.
#[tokio::test]
async fn a_later_message_promotes_the_candidate_at_once() {
    let chain = Chain {
        promotion: 2,
        ..Chain::new(adding_rust(2), &[Ok(Written::Stored)])
    };
    chain
        .manage_saying("Orion is my new project.", in_a_while())
        .await
        .expect("an answer");
    chain.keep_candidates();

    let managed = chain
        .manage_saying("I ship Orion on Friday.", in_a_while())
        .await
        .expect("an answer");

    assert_eq!(
        managed,
        Managed::Stored(Changes {
            added: 1,
            replaced: 0,
            removed: 0
        })
    );
    let plans = chain.writer.plans();
    let plan = plans.last().expect("the second write");
    assert!(matches!(plan.steps[0].change, Change::AddEntity { .. }));
    assert_eq!(plan.candidates, Some(Vec::new()), "the candidate is gone");
}

/// The same message, or another that says the same thing, does not make a second candidate.
#[tokio::test]
async fn a_repeated_candidate_is_not_held_twice() {
    let chain = Chain {
        promotion: 3,
        ..Chain::new(adding_rust(3), &[Ok(Written::Stored)])
    };
    for message in ["Orion is my new project.", "Orion is my new project."] {
        chain
            .manage_saying(message, in_a_while())
            .await
            .expect("an answer");
        chain.keep_candidates();
    }
    assert_eq!(
        candidate_kinds(&chain),
        [("project".to_owned(), "orion".to_owned(), 1)],
        "the same message is one signal"
    );

    chain
        .manage_saying("Orion launches soon.", in_a_while())
        .await
        .expect("an answer");
    chain.keep_candidates();

    assert_eq!(
        candidate_kinds(&chain),
        [("project".to_owned(), "orion".to_owned(), 2)],
        "another message is a second signal of the one candidate"
    );
}
