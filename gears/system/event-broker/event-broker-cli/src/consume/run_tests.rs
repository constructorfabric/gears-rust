//! The journal key a `consume` run records its group under, the buffering the
//! run phase sets, the per-topic JOIN interests the run builds, and the rule a
//! CLI end keeps over a failure that raced it.

use std::collections::HashMap;

use event_broker_sdk::{ConsumerBuffering, EventBrokerError, GtsIdPattern, GtsTypeId};
use tempfile::TempDir;
use toolkit_gts::gts_id;

use super::RunOutcome;
use super::consumer_buffering;
use super::journal_key;
use super::per_topic_interests;
use super::reconcile;
use crate::consume::CauseContext;
use crate::context::{ContextResolver, Environment, Flags, ResolvedContext, StdoutKind};
use crate::exit::ExitCode;
use crate::signals::Signal;

const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";
const BROKER: &str = "http://127.0.0.1:8080";
const DEMO_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");
const OTHER_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1");

/// The context `chosen` of a config file, resolved from the environment.
fn resolved_with_context() -> ResolvedContext {
    let file = TempDir::new().expect("the temp dir is created");
    let config = file.path().join("config.yaml");
    std::fs::write(
        &config,
        "current-context: chosen\n\
         contexts:\n\
         \x20 chosen:\n\
         \x20   broker: http://chosen.example:8080\n\
         \x20   auth:\n\
         \x20     kind: static-bearer\n\
         \x20     token-env: CHOSEN_TOKEN\n\
         \x20   identity:\n\
         \x20     subject: 33333333-3333-3333-3333-333333333333\n\
         \x20     tenant: 44444444-4444-4444-4444-444444444444\n",
    )
    .expect("the config file is written");
    let vars: HashMap<String, String> = [
        ("EVENTCTL_CONFIG", config.display().to_string().as_str()),
        ("EVENTCTL_BROKER", BROKER),
        ("CHOSEN_TOKEN", "token"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    ContextResolver::new(Environment::from_vars(vars, StdoutKind::Pipe))
        .resolve(&Flags::default())
        .expect("the settings resolve")
}

#[test]
fn the_journal_key_is_the_context_name_or_the_broker_and_subject() {
    let context = resolved_with_context();
    assert_eq!(journal_key(&context), "chosen");

    let vars: HashMap<String, String> = [
        ("EVENTCTL_BROKER", BROKER),
        ("EVENTCTL_TOKEN", "token"),
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    let no_context = ContextResolver::new(Environment::from_vars(vars, StdoutKind::Pipe))
        .resolve(&Flags::default())
        .expect("the settings resolve");
    assert_eq!(
        journal_key(&no_context),
        "--broker http://127.0.0.1:8080/ aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
    );
}

#[test]
fn the_consumer_buffers_64_events_per_partition() {
    assert_eq!(
        consumer_buffering(),
        ConsumerBuffering {
            partition_capacity: 64,
            high_watermark: 51,
            low_watermark: 32,
        }
    );
}

/// The raced failure's canonical detail is the category's own text: the body's
/// detail does not survive the read-back, so the warn is the same whatever the
/// broker sent.
#[test]
fn a_cli_end_that_cancels_wins_over_a_failure_that_raced_it() {
    let refused = RunOutcome::Finished(Err(EventBrokerError::Unauthorized {
        detail: "the broker refused the token".to_owned(),
    }));
    let cause = CauseContext {
        token_expired: false,
        client_credentials: false,
    };

    let (code, warn) = reconcile(&super::ConsumeEnd::Count, &refused, cause);
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        warn.map(|error| error.to_string()).as_deref(),
        Some("permission_denied (403): You do not have permission to perform this operation")
    );

    let (code, warn) = reconcile(
        &super::ConsumeEnd::Signal(Signal::Interrupt),
        &refused,
        cause,
    );
    assert_eq!(code, ExitCode::signal(Signal::Interrupt));
    assert_eq!(
        warn.map(|error| error.to_string()).as_deref(),
        Some("permission_denied (403): You do not have permission to perform this operation")
    );

    let (code, warn) = reconcile(
        &super::ConsumeEnd::Count,
        &RunOutcome::Finished(Ok(())),
        cause,
    );
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(warn.is_none());

    let (code, warn) = reconcile(&super::ConsumeEnd::Count, &RunOutcome::Panicked, cause);
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(warn.is_none());
}

/// The raced failure's object is the same one a run the SDK ended writes
/// under `-o json`: the plain line and the object's detail are the same
/// sentence, so the warn carries both shapes.
#[test]
fn a_raced_failure_renders_the_json_error_object_when_the_run_is_json() {
    let refused = RunOutcome::Finished(Err(EventBrokerError::Unauthorized {
        detail: "the broker refused the token".to_owned(),
    }));
    let cause = CauseContext {
        token_expired: false,
        client_credentials: false,
    };

    let (_, warn) = reconcile(&super::ConsumeEnd::Count, &refused, cause);
    let error = warn.expect("the raced failure is warned");
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
            r#""detail":"You do not have permission to perform this operation","#,
            r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#
        )
    );
    assert_eq!(
        error.to_string(),
        "permission_denied (403): You do not have permission to perform this operation"
    );
}

/// The type id `n` names, as the run's `--type` selections spell them.
fn mapped_type_id(n: u32) -> String {
    format!("gts.cf.core.events.event.v1~example.reports.report.requested{n}.v1~")
}

/// The two-topic selection the interests are built from: 17 types resolved to
/// the demo topic, 16 to the other, in that order.
fn two_topic_selection() -> (
    Vec<super::GtsInstanceId>,
    Vec<(GtsTypeId, super::GtsInstanceId)>,
) {
    let mut topics = Vec::new();
    let mut typed = Vec::new();
    for n in 1..=17 {
        let topic = super::GtsInstanceId::try_new(DEMO_TOPIC).expect("the demo topic parses");
        let type_id = GtsTypeId::try_new(&mapped_type_id(n)).expect("the type id parses");
        topics.push(topic.clone());
        typed.push((type_id, topic));
    }
    for n in 18..=33 {
        let topic = super::GtsInstanceId::try_new(OTHER_TOPIC).expect("the other topic parses");
        let type_id = GtsTypeId::try_new(&mapped_type_id(n)).expect("the type id parses");
        topics.push(topic.clone());
        typed.push((type_id, topic));
    }
    (topics, typed)
}

/// The patterns of `ids`, as the run sends them.
fn pattern_strings(ids: std::ops::RangeInclusive<u32>) -> Vec<String> {
    ids.map(|n| {
        GtsIdPattern::try_new(&mapped_type_id(n))
            .expect("the pattern parses")
            .pattern()
            .to_owned()
    })
    .collect()
}

#[test]
fn an_interest_carries_only_the_patterns_of_the_types_that_resolved_to_its_topic() {
    let (topics, typed) = two_topic_selection();

    let interests = per_topic_interests(&topics, &typed).expect("the interests build");

    assert_eq!(interests.len(), 2);
    assert_eq!(interests[0].topic.as_ref(), DEMO_TOPIC);
    assert_eq!(
        interests[0]
            .event_types
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect::<Vec<_>>(),
        pattern_strings(1..=17)
    );
    assert!(interests[0].filter.is_none());
    assert_eq!(interests[1].topic.as_ref(), OTHER_TOPIC);
    assert_eq!(
        interests[1]
            .event_types
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect::<Vec<_>>(),
        pattern_strings(18..=33)
    );
    assert!(interests[1].filter.is_none());
}

#[test]
fn a_topic_no_type_resolved_to_keeps_the_whole_flat_pattern_list() {
    let (mut topics, typed) = two_topic_selection();
    let third = super::GtsInstanceId::try_new("gts.cf.core.events.topic.v1~cf.core.third.topic.v1")
        .expect("the third topic parses");
    topics.insert(0, third);

    let interests = per_topic_interests(&topics, &typed).expect("the interests build");

    assert_eq!(interests.len(), 3);
    assert_eq!(
        interests[0].topic.as_ref(),
        "gts.cf.core.events.topic.v1~cf.core.third.topic.v1"
    );
    // The whole flat list, 33 patterns: the >32 refusal stays on this corner.
    assert_eq!(
        interests[0]
            .event_types
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect::<Vec<_>>(),
        pattern_strings(1..=17)
            .into_iter()
            .chain(pattern_strings(18..=33))
            .collect::<Vec<_>>()
    );
    assert_eq!(interests[1].topic.as_ref(), DEMO_TOPIC);
    assert_eq!(
        interests[1]
            .event_types
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect::<Vec<_>>(),
        pattern_strings(1..=17)
    );
    assert_eq!(interests[2].topic.as_ref(), OTHER_TOPIC);
    assert_eq!(
        interests[2]
            .event_types
            .iter()
            .map(|p| p.pattern().to_owned())
            .collect::<Vec<_>>(),
        pattern_strings(18..=33)
    );
}
