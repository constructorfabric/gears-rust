//! What forgetting records does to one subject's facts.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::json;
use uuid::Uuid;

use super::deletion::DeletionEvent;
use super::error::DomainError;
use super::plan::{Change, NodeKey, Origin};
use super::planner::processing::PlanWriter;
use super::profile::Category;
use super::profile_read::{OlderPlace, SourceRecord, Sources, StoredFact};
use super::record_forget::{
    Decision, Forgotten, ForgottenRecord, MAX_FORGOTTEN_RECORDS, PROVENANCE_LIMIT, VERSION_LIMIT,
    decide,
};
use super::record_intake::{IdentityParts, RecordKey};
use super::subject_settings::SubjectKey;
use crate::test_support::{
    AllowResolver, DenyResolver, FailingWriter, ForgettingConnector, LandsThenFails,
    RecordingResolver, context_of, stored_fact,
};

fn record(provenance: &str) -> SourceRecord {
    SourceRecord {
        connector: "connector-a".to_owned(),
        provenance: provenance.to_owned(),
        version: "v1".to_owned(),
    }
}

/// A project fact from `sources`, with a person's mark when `person_mark`, owned by `owner`.
fn fact(sources: &[&str], person_mark: bool, owner: Option<&StoredFact>) -> StoredFact {
    let mut fact = stored_fact(Category::PROJECT, "project", json!({ "name": "Atlas" }), 1);
    fact.sources = Sources {
        records: sources.iter().map(|p| record(p)).collect(),
        older: Vec::new(),
        value_from: None,
        person_mark,
    };
    fact.owner = owner.map(|owner| owner.node_key.clone());
    fact
}

fn keys(facts: &[&StoredFact]) -> Vec<NodeKey> {
    facts.iter().map(|fact| fact.node_key.clone()).collect()
}

#[test]
fn a_fact_goes_only_when_every_record_it_came_from_is_forgotten_and_no_person_wrote_it() {
    let only = fact(&["msg-1"], false, None);
    let also_other = fact(&["msg-1", "msg-2"], false, None);
    let by_a_person = fact(&["msg-1"], true, None);
    let other_only = fact(&["msg-2"], false, None);
    let reviewed = fact(&["msg-1"], false, None);
    let facts = [
        only.clone(),
        also_other.clone(),
        by_a_person.clone(),
        other_only,
        reviewed.clone(),
    ];

    let decision = decide(
        &facts,
        &[record("msg-1")],
        &BTreeSet::from([reviewed.node_key.clone()]),
    );

    assert_eq!(
        keys(&decision.removed.iter().collect::<Vec<_>>()),
        keys(&[&only])
    );
    assert_eq!(decision.removed_count, 1);
    assert_eq!(
        decision.pruned,
        keys(&[&also_other, &by_a_person, &reviewed])
    );
    assert_eq!(decision.kept, 2);
    assert_eq!(decision.under_review, 1);
}

#[test]
fn a_fact_whose_value_a_forgotten_record_wrote_goes_though_another_record_or_a_person_bore_it_out()
{
    let written = |person_mark: bool| {
        let mut fact = fact(&["msg-2", "msg-1"], person_mark, None);
        fact.sources.value_from = Some(record("msg-1"));
        fact
    };
    let replaced = written(false);
    let marked = written(true);
    let reviewed = written(false);
    let earlier = {
        let mut fact = fact(&["msg-1", "msg-2"], false, None);
        fact.sources.value_from = Some(record("msg-2"));
        fact
    };
    let facts = [
        replaced.clone(),
        marked.clone(),
        reviewed.clone(),
        earlier.clone(),
    ];

    let decision = decide(
        &facts,
        &[record("msg-1")],
        &BTreeSet::from([reviewed.node_key.clone()]),
    );

    assert_eq!(
        keys(&decision.removed.iter().collect::<Vec<_>>()),
        keys(&[&replaced, &marked])
    );
    assert_eq!(decision.pruned, keys(&[&reviewed, &earlier]));
}

#[test]
fn a_fact_goes_with_what_it_owns_only_when_all_of_it_goes() {
    let gone_owner = fact(&["msg-1"], false, None);
    let gone_child = fact(&["msg-1"], false, Some(&gone_owner));
    let held_owner = fact(&["msg-1"], false, None);
    let held_child = fact(&["msg-2"], false, Some(&held_owner));
    let frozen_owner = fact(&["msg-1"], false, None);
    let frozen_child = fact(&["msg-1"], false, Some(&frozen_owner));
    let facts = [
        gone_owner.clone(),
        gone_child,
        held_owner.clone(),
        held_child,
        frozen_owner.clone(),
        frozen_child.clone(),
    ];

    let decision = decide(
        &facts,
        &[record("msg-1")],
        &BTreeSet::from([frozen_child.node_key.clone()]),
    );

    assert_eq!(
        keys(&decision.removed.iter().collect::<Vec<_>>()),
        keys(&[&gone_owner]),
        "the owned fact goes with its owner"
    );
    assert_eq!(decision.removed_count, 2);
    assert_eq!(
        decision.pruned,
        keys(&[&held_owner, &frozen_owner, &frozen_child])
    );
    assert_eq!(decision.kept, 2);
    assert_eq!(decision.under_review, 1);
}

#[test]
fn an_owner_kept_for_a_fact_it_owns_goes_when_a_later_forget_takes_that_fact() {
    let owner = fact(&["msg-1"], false, None);
    let child = fact(&["msg-2"], false, Some(&owner));
    let first = decide(
        &[owner.clone(), child.clone()],
        &[record("msg-1")],
        &BTreeSet::new(),
    );
    let mut emptied = owner.clone();
    emptied.sources.records.clear();

    let second = decide(
        &[emptied.clone(), child.clone()],
        &[record("msg-2")],
        &BTreeSet::new(),
    );
    let person_emptied = {
        let mut by_a_person = emptied.clone();
        by_a_person.sources.person_mark = true;
        decide(
            &[by_a_person, child.clone()],
            &[record("msg-2")],
            &BTreeSet::new(),
        )
    };
    let unrelated = decide(
        &[emptied.clone(), child],
        &[SourceRecord {
            connector: "connector-b".to_owned(),
            ..record("msg-9")
        }],
        &BTreeSet::new(),
    );
    let alone = decide(&[emptied.clone()], &[record("msg-2")], &BTreeSet::new());

    assert_eq!(first.pruned, keys(&[&owner]));
    assert_eq!(first.removed_count, 0);
    assert_eq!(
        keys(&second.removed.iter().collect::<Vec<_>>()),
        keys(&[&emptied])
    );
    assert_eq!(second.removed_count, 2);
    assert_eq!(person_emptied.removed_count, 1, "a person's fact stays");
    assert_eq!(
        unrelated,
        Decision::default(),
        "an unrelated forget takes nothing"
    );
    assert_eq!(
        alone,
        Decision::default(),
        "a fact it owns must go in this forget"
    );
}

#[test]
fn a_place_from_before_places_named_records_counts_as_where_its_record_taught_the_fact() {
    let older = |message: &str| OlderPlace {
        connector: "connector-a".to_owned(),
        message: message.to_owned(),
    };
    let only_older = {
        let mut fact = fact(&[], false, None);
        fact.sources.older = vec![older("msg-1")];
        fact
    };
    let older_and_other = {
        let mut fact = fact(&["msg-2"], false, None);
        fact.sources.older = vec![older("msg-1")];
        fact
    };
    let two_older = {
        let mut fact = fact(&[], false, None);
        fact.sources.older = vec![older("msg-1"), older("msg-3")];
        fact
    };
    let other_connector = {
        let mut fact = fact(&[], false, None);
        fact.sources.older = vec![OlderPlace {
            connector: "connector-b".to_owned(),
            ..older("msg-1")
        }];
        fact
    };
    let facts = [
        only_older.clone(),
        older_and_other.clone(),
        two_older.clone(),
        other_connector,
    ];

    let decision = decide(&facts, &[record("msg-1")], &BTreeSet::new());

    assert_eq!(
        keys(&decision.removed.iter().collect::<Vec<_>>()),
        keys(&[&only_older])
    );
    assert_eq!(decision.pruned, keys(&[&older_and_other, &two_older]));
}

#[tokio::test]
async fn a_connector_forgets_its_record_in_one_write_and_its_identity_goes() {
    let connector = ForgettingConnector::new();

    let forgotten = connector
        .forget(Arc::new(AllowResolver), &[connector.msg_1()])
        .await
        .unwrap();

    assert_eq!(
        forgotten,
        Forgotten {
            removed: 1,
            kept: 1,
            under_review: 0
        }
    );
    let plans = connector.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert_eq!(
        plan.origin,
        Origin::Forget {
            connector: connector.connector.to_string()
        }
    );
    assert!(matches!(
        plan.steps.as_slice(),
        [step] if step.change == Change::RemoveEntity { entity: connector.only.node_key.clone() }
    ));
    assert_eq!(
        plan.forgetting.records,
        [SourceRecord {
            connector: connector.connector.to_string(),
            ..record("msg-1")
        }]
    );
    assert_eq!(
        plan.forgetting.nodes,
        std::slice::from_ref(&connector.also_other.node_key)
    );
    let connector_id = connector.connector.to_string();
    assert_eq!(
        *connector.ids.0.lock().unwrap(),
        [(
            connector.key(),
            vec![RecordKey::of(IdentityParts {
                connector: &connector_id,
                provenance: "msg-1",
                version: "v1",
            })]
        )]
    );
    assert_eq!(
        connector.events.taken(),
        [DeletionEvent::RecordsForgotten {
            tenant_id: connector.tenant,
            subject_id: connector.subject,
            connector: connector.connector,
            removed: 1,
            kept: 1,
            under_review: 0,
        }]
    );
}

#[tokio::test]
async fn a_forget_asks_the_policy_service_to_forget_records_of_the_named_tenant() {
    let connector = ForgettingConnector::new();
    let resolver = Arc::new(RecordingResolver::default());
    let caller_of_another_tenant = context_of(connector.connector, Uuid::new_v4());

    connector
        .service(resolver.clone())
        .forget(
            &caller_of_another_tenant,
            connector.tenant,
            &[connector.msg_1()],
        )
        .await
        .unwrap();

    assert_eq!(
        *resolver.asked.lock().unwrap(),
        [(
            "gts.cf.connectors.core.record.v1~".to_owned(),
            "forget".to_owned(),
            Some(connector.tenant),
            Some(connector.tenant.to_string()),
        )],
        "one permission check, for the named tenant"
    );
}

#[tokio::test]
async fn a_forget_whose_identities_cannot_go_still_logs_what_it_wrote() {
    let connector = ForgettingConnector::new();
    connector
        .ids
        .1
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let forgotten = connector
        .forget(Arc::new(AllowResolver), &[connector.msg_1()])
        .await;

    assert!(
        matches!(forgotten, Err(DomainError::Unavailable(_))),
        "{forgotten:?}"
    );
    assert_eq!(connector.writer.plans().len(), 1, "the facts are written");
    assert!(
        connector.ids.0.lock().unwrap().is_empty(),
        "the identity stays"
    );
    assert_eq!(
        connector.events.taken(),
        [DeletionEvent::RecordsForgotten {
            tenant_id: connector.tenant,
            subject_id: connector.subject,
            connector: connector.connector,
            removed: 1,
            kept: 1,
            under_review: 0,
        }],
        "the written forget is logged"
    );
}

#[tokio::test]
async fn a_forget_the_platform_refuses_or_of_no_or_too_many_or_too_long_records_changes_nothing() {
    let connector = ForgettingConnector::new();
    let too_many = vec![connector.msg_1(); MAX_FORGOTTEN_RECORDS + 1];
    let long_provenance = ForgottenRecord {
        provenance: "p".repeat(PROVENANCE_LIMIT + 1),
        ..connector.msg_1()
    };
    let long_version = ForgottenRecord {
        version: "v".repeat(VERSION_LIMIT + 1),
        ..connector.msg_1()
    };

    let refused = connector
        .forget(Arc::new(DenyResolver), &[connector.msg_1()])
        .await;
    let none = connector.forget(Arc::new(AllowResolver), &[]).await;
    let over = connector.forget(Arc::new(AllowResolver), &too_many).await;
    let long = [
        connector
            .forget(Arc::new(AllowResolver), &[long_provenance])
            .await,
        connector
            .forget(Arc::new(AllowResolver), &[long_version])
            .await,
    ];

    assert!(
        matches!(refused, Err(DomainError::Forbidden(_))),
        "{refused:?}"
    );
    assert!(
        matches!(none, Err(DomainError::InvalidValue { .. })),
        "{none:?}"
    );
    assert!(
        matches!(over, Err(DomainError::InvalidValue { .. })),
        "{over:?}"
    );
    for long in long {
        assert!(
            matches!(long, Err(DomainError::InvalidValue { .. })),
            "{long:?}"
        );
    }
    assert!(connector.writer.plans().is_empty());
    assert!(connector.ids.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_record_at_the_longest_provenance_and_version_is_forgotten() {
    let connector = ForgettingConnector::new();
    let longest = ForgottenRecord {
        provenance: "\u{e9}".repeat(PROVENANCE_LIMIT),
        version: "\u{e9}".repeat(VERSION_LIMIT),
        ..connector.msg_1()
    };

    let forgotten = connector
        .forget(Arc::new(AllowResolver), std::slice::from_ref(&longest))
        .await;

    assert!(forgotten.is_ok(), "{forgotten:?}");
    let connector_id = connector.connector.to_string();
    let plans = connector.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert_eq!(
        plan.forgetting.records,
        [SourceRecord {
            connector: connector_id.clone(),
            provenance: longest.provenance.clone(),
            version: longest.version.clone(),
        }]
    );
    assert_eq!(
        *connector.ids.0.lock().unwrap(),
        [(
            connector.key(),
            vec![RecordKey::of(IdentityParts {
                connector: &connector_id,
                provenance: &longest.provenance,
                version: &longest.version,
            })]
        )]
    );
}

#[tokio::test]
async fn a_fact_under_review_stays_without_the_record_and_is_counted() {
    let connector = ForgettingConnector::new();
    connector.reviews.open_on(
        SubjectKey {
            tenant_id: connector.tenant,
            subject_id: connector.subject,
        },
        &connector.also_other,
    );

    let forgotten = connector
        .forget(Arc::new(AllowResolver), &[connector.msg_1()])
        .await
        .unwrap();

    assert_eq!(
        forgotten,
        Forgotten {
            removed: 1,
            kept: 0,
            under_review: 1
        }
    );
    let plans = connector.writer.plans();
    let [plan] = plans.as_slice() else {
        panic!("one write: {plans:?}");
    };
    assert_eq!(
        plan.forgetting.nodes,
        std::slice::from_ref(&connector.also_other.node_key)
    );
}

#[tokio::test]
async fn a_failed_write_is_never_taken_as_written_and_a_repeat_finishes_the_forget() {
    let connector = ForgettingConnector::new();
    let lands_then_fails = Arc::new(LandsThenFails {
        inner: Arc::clone(&connector.writer),
    });
    let context = context_of(connector.connector, connector.tenant);

    let mut failed = Vec::new();
    for writer in [
        Arc::new(FailingWriter) as Arc<dyn PlanWriter>,
        lands_then_fails as Arc<dyn PlanWriter>,
    ] {
        let service = connector.service_over(Arc::new(AllowResolver), writer);
        failed.push(
            service
                .forget(&context, connector.tenant, &[connector.msg_1()])
                .await,
        );
    }
    let identities_after_failures = connector.ids.0.lock().unwrap().len();
    let repeated = connector
        .forget(Arc::new(AllowResolver), &[connector.msg_1()])
        .await;

    for failed in &failed {
        assert!(
            matches!(failed, Err(DomainError::Unavailable(message)) if message.contains("may have landed")),
            "{failed:?}"
        );
    }
    assert_eq!(identities_after_failures, 0, "the identity stays");
    assert!(repeated.is_ok(), "{repeated:?}");
    assert_eq!(connector.ids.0.lock().unwrap().len(), 1);
    assert_eq!(
        connector.events.taken().len(),
        1,
        "only the forget that finished is logged"
    );
}

#[tokio::test]
async fn a_forget_that_cannot_read_the_reviews_writes_nothing_and_keeps_the_identities() {
    let connector = ForgettingConnector::new();
    connector
        .reviews
        .down
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let forgotten = connector
        .forget(Arc::new(AllowResolver), &[connector.msg_1()])
        .await;

    assert!(
        matches!(forgotten, Err(DomainError::Unavailable(_))),
        "{forgotten:?}"
    );
    assert!(connector.writer.plans().is_empty());
    assert!(connector.ids.0.lock().unwrap().is_empty());
}

#[test]
fn the_longest_provenance_and_version_are_those_the_record_base_type_takes() {
    let base = construct_sdk::gts::record_base_schema();

    assert_eq!(
        base["properties"]["provenance"]["maxLength"],
        PROVENANCE_LIMIT
    );
    assert_eq!(base["properties"]["version"]["maxLength"], VERSION_LIMIT);
}
