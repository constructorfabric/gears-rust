//! What the `expense-broker` binary refuses before it publishes or delivers
//! anything: tokens the OIDC plugin does not accept, and callers whose tenant
//! or subject is the nil UUID. Run as a process against the committed
//! `examples/event-broker-expense-reports/config/broker.yaml` (`tests/common`).

#[expect(
    unused_imports,
    dead_code,
    reason = "each test binary uses a subset of the shared harness"
)]
mod common;

use std::time::{Duration, SystemTime};

use common::{Broker, Reply};
use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use serde_json::json;
use uuid::{Uuid, uuid};

/// The bound on each request with its body, so a broker that stops answering
/// fails the test instead of hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

/// The example topic's partitions, as `broker.yaml` sets them.
const PARTITIONS: u32 = 8;

/// What the broker puts before the uuid of an anonymous consumer group's id.
const GROUP_ID_PREFIX: &str = "gts.cf.core.events.consumer_group.v1~";

/// Sent on every request, so the `trace_id` of an error body is this trace's.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
const WORKER_A: Uuid = uuid!("22000000-0000-4000-8000-000000000001");

/// The challenge the gateway sends with every refused token (RFC 6750 §3).
const INVALID_TOKEN: &str = r#"Bearer error="invalid_token""#;

/// A publish of a report request Alice owns, sent with `token`.
fn request_report(
    client: &reqwest::Client,
    broker: &Broker,
    token: &str,
    event_id: Uuid,
) -> reqwest::RequestBuilder {
    client
        .post(broker.url("/event-broker/v1/events"))
        .bearer_auth(token)
        .header("traceparent", TRACE_PARENT)
        .json(&json!({
            "id": event_id,
            "type": REQUESTED,
            "subject_tenant": TENANT_A,
            "source": "expense-broker-test",
            "subject": "f3000000-0000-4000-8000-000000000001",
            "subject_type": REPORT_SUBJECT_TYPE,
            "subject_owner": ALICE,
            "occurred_at": "2026-11-20T10:00:00Z",
            "data": { "travel_cents": 12000, "meals_cents": 3500 },
        }))
}

/// A publish, as a worker makes it, that Alice's report in tenant A is ready,
/// sent with `token`.
fn report_ready(
    client: &reqwest::Client,
    broker: &Broker,
    token: &str,
    event_id: Uuid,
) -> reqwest::RequestBuilder {
    client
        .post(broker.url("/event-broker/v1/events"))
        .bearer_auth(token)
        .header("traceparent", TRACE_PARENT)
        .json(&json!({
            "id": event_id,
            "type": READY,
            "subject_tenant": TENANT_A,
            "source": "expense-broker-test",
            "subject": "f4000000-0000-4000-8000-000000000001",
            "subject_type": REPORT_SUBJECT_TYPE,
            "subject_owner": ALICE,
            "occurred_at": "2026-11-20T10:00:00Z",
            "data": { "report_id": "f4000000-0000-4000-8000-000000000001" },
        }))
}

/// A chained producer's registration, sent with `token`.
fn register_producer(
    client: &reqwest::Client,
    broker: &Broker,
    token: &str,
) -> reqwest::RequestBuilder {
    client
        .post(broker.url("/event-broker/v1/producers"))
        .bearer_auth(token)
        .header("traceparent", TRACE_PARENT)
        .json(&json!({ "mode": "chained", "client_agent": "expense-broker-test" }))
}

/// A JOIN of `group_id` reading tenant A's report requests, sent with `token`.
fn join(
    client: &reqwest::Client,
    broker: &Broker,
    token: &str,
    group_id: &str,
) -> reqwest::RequestBuilder {
    client
        .post(broker.url("/event-broker/v1/subscriptions"))
        .bearer_auth(token)
        .header("traceparent", TRACE_PARENT)
        .json(&json!({
            "consumer_group": group_id,
            "client_agent": "expense-broker-test",
            "interests": [{
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [REQUESTED],
            }],
        }))
}

/// Each token the OIDC plugin refuses gets the gateway's 401 at the broker
/// port, with the `invalid_token` challenge: expired 600 s ago (past the 60 s
/// leeway), issued by an `IdP` the broker does not trust, another audience, no
/// tenant, a subject that is not a UUID, and a key the JWKS does not hold.
/// Alice's own token publishes first, so a broker that refuses everything
/// fails there.
#[tokio::test]
async fn every_bent_token_is_refused_at_the_broker() {
    let idp = TestIdp::spawn("expense-reports").await;
    let foreign = TestIdp::spawn("expense-reports").await;
    let broker = Broker::start(&idp).await;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .expect("build the HTTP client");

    let canary = Reply::send(
        request_report(
            &client,
            &broker,
            &idp.token(TestClaims::of(Persona::Alice)),
            uuid!("e3000000-0000-4000-8000-000000000001"),
        ),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(
        (canary.status, canary.www_authenticate, canary.body.as_str()),
        (202, Vec::<String>::new(), "")
    );

    let alice = || TestClaims::of(Persona::Alice);
    let bent = [
        (
            "expired",
            idp.token(alice().expires_at(SystemTime::now() - Duration::from_secs(600))),
        ),
        ("foreign issuer", foreign.token(alice())),
        (
            "another audience",
            idp.token(alice().audience("other-service")),
        ),
        ("no tenant", idp.token(alice().without_tenant())),
        (
            "subject not a uuid",
            idp.token(alice().subject_text("not-a-uuid")),
        ),
        ("unknown key", idp.token(alice().unknown_key())),
    ];
    let event_ids = [
        uuid!("e3000000-0000-4000-8000-000000000002"),
        uuid!("e3000000-0000-4000-8000-000000000003"),
        uuid!("e3000000-0000-4000-8000-000000000004"),
        uuid!("e3000000-0000-4000-8000-000000000005"),
        uuid!("e3000000-0000-4000-8000-000000000006"),
        uuid!("e3000000-0000-4000-8000-000000000007"),
    ];
    for ((case, token), event_id) in bent.into_iter().zip(event_ids) {
        let refused = Reply::send(
            request_report(&client, &broker, &token, event_id),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(
            (case, refused.status, refused.www_authenticate.clone()),
            (case, 401, vec![INVALID_TOKEN.to_owned()]),
            "{}",
            refused.body
        );
        assert_eq!(
            refused.json(),
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
                "title": "Unauthenticated",
                "status": 401,
                "detail": "Authentication required",
                "instance": "/event-broker/v1/events",
                "trace_id": TRACE_ID,
                "context": { "reason": "AUTHN_FAILED" },
            }),
            "{case}"
        );
    }
}

/// The OIDC plugin accepts a nil `tenant_id` or `sub`, as any UUID; the
/// broker never acts for such a caller. Publish and producer registration are
/// refused by the example's policy (registration has no identity check of its
/// own in the broker), JOIN by the broker's identity check before any read.
/// Worker-a's own token makes the same calls first and each succeeds.
#[tokio::test]
async fn a_nil_tenant_or_subject_is_never_accepted_at_the_broker() {
    let idp = TestIdp::spawn("expense-reports").await;
    let broker = Broker::start(&idp).await;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .expect("build the HTTP client");
    let worker = idp.token(TestClaims::of(Persona::WorkerA));

    let published = Reply::send(
        report_ready(
            &client,
            &broker,
            &worker,
            uuid!("e4000000-0000-4000-8000-000000000001"),
        ),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(
        (
            published.status,
            published.www_authenticate,
            published.body.as_str()
        ),
        (202, Vec::<String>::new(), "")
    );

    let registered = Reply::send(register_producer(&client, &broker, &worker), REQUEST_BOUND).await;
    assert_eq!(registered.status, 201, "{}", registered.body);
    // The producer id is the broker's; it is read back, not predicted.
    let registration = registered.json();
    let producer_id = registration["id"]
        .as_str()
        .expect("the producer names its id");
    assert!(Uuid::parse_str(producer_id).is_ok(), "{producer_id}");
    assert_eq!(
        registration,
        json!({
            "id": producer_id,
            "mode": "chained",
            "client_agent": "expense-broker-test",
        })
    );

    let group = Reply::send(
        client
            .post(broker.url("/event-broker/v1/consumer-groups"))
            .bearer_auth(&worker)
            .json(&json!({ "client_agent": "expense-broker-test" })),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(group.status, 201, "{}", group.body);
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        group_body,
        json!({
            "id": group_id,
            "kind": "anonymous",
            "tenant": TENANT_A,
            "owner_principal": WORKER_A,
            "description": null,
            "created_at": group_body["created_at"],
        })
    );

    let joined = Reply::send(join(&client, &broker, &worker, group_id), REQUEST_BOUND).await;
    assert_eq!(joined.status, 201, "{}", joined.body);
    // The subscription's `id` and `created_at` are the broker's, read back.
    let join_body = joined.json();
    let assigned: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "topic": TOPIC, "partition": partition }))
        .collect();
    assert_eq!(
        join_body,
        json!({
            "id": join_body["id"],
            "consumer_group": group_id,
            "client_agent": "expense-broker-test",
            "interests": [{
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "barrier_mode": "respect",
                "types": [REQUESTED],
                "filter": null,
                "unmatched_types": [],
            }],
            "assigned": assigned,
            "topology_version": 1,
            "created_at": join_body["created_at"],
        })
    );

    let denied_by_policy = |instance: &str| {
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": instance,
            "trace_id": TRACE_ID,
            "context": {
                "reason": "access denied by policy",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    };
    let no_identity = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
        "title": "Permission Denied",
        "status": 403,
        "detail": "You do not have permission to perform this operation",
        "instance": "/event-broker/v1/subscriptions",
        "trace_id": TRACE_ID,
        "context": {
            "reason": "the caller has no identity: its subject or tenant is the nil UUID",
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    });

    let nil_callers = [
        (
            "nil tenant",
            idp.token(TestClaims::of(Persona::WorkerA).tenant(Uuid::nil())),
            uuid!("e4000000-0000-4000-8000-000000000002"),
        ),
        (
            "nil subject",
            idp.token(TestClaims::of(Persona::WorkerA).subject_text(&Uuid::nil().to_string())),
            uuid!("e4000000-0000-4000-8000-000000000003"),
        ),
    ];
    for (caller, token, event_id) in nil_callers {
        let publish = Reply::send(
            report_ready(&client, &broker, &token, event_id),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(
            (
                caller,
                "publish",
                publish.status,
                publish.www_authenticate.clone()
            ),
            (caller, "publish", 403, Vec::<String>::new()),
            "{}",
            publish.body
        );
        assert_eq!(
            publish.json(),
            denied_by_policy("/event-broker/v1/events"),
            "{caller} publish"
        );

        let register =
            Reply::send(register_producer(&client, &broker, &token), REQUEST_BOUND).await;
        assert_eq!(
            (
                caller,
                "register",
                register.status,
                register.www_authenticate.clone()
            ),
            (caller, "register", 403, Vec::<String>::new()),
            "{}",
            register.body
        );
        assert_eq!(
            register.json(),
            denied_by_policy("/event-broker/v1/producers"),
            "{caller} register"
        );

        let joined = Reply::send(join(&client, &broker, &token, group_id), REQUEST_BOUND).await;
        assert_eq!(
            (
                caller,
                "join",
                joined.status,
                joined.www_authenticate.clone()
            ),
            (caller, "join", 403, Vec::<String>::new()),
            "{}",
            joined.body
        );
        assert_eq!(joined.json(), no_identity.clone(), "{caller} join");
    }
}
