#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use construct::domain::plan::{Change, NodeKey, Plan};
use construct::domain::planner::agent::{Planner, PlannerCaps};
use construct::domain::planner::catalog::Catalog;
use construct::domain::profile::{Fact, Profile};
use construct::domain::record_intake::{DropEvent, Envelope, IntakeEvents, ReceivedRecord};
use construct::infra::model::chat_completions::{ChatCompletionsModel, ChatCompletionsSettings};
use construct_sdk::gts::{CHAT_MESSAGE_TYPE, ENRICHMENT_FACT_CANDIDATE_TYPE, record_type_schema};
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName};
use oagw_sdk::{Body, ServiceGatewayClientV1};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const TENANT: Uuid = Uuid::from_u128(0x3f7a_1c5e_8b2d_4e6f_9a0b_1c2d_3e4f_5a6b);
const SUBJECT: Uuid = Uuid::from_u128(0x7e2b_9d4c_1a3f_4b5e_8c6d_0f1a_2b3c_4d5e);
const UPSTREAM: &str = "eval";
const DECISION_TARGET: f64 = 0.95;
const MODEL_TIMEOUT: Duration = Duration::from_mins(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    /// The persona the case belongs to; the cases without one are scored together.
    #[serde(default)]
    persona: Option<String>,
    profile: Vec<Held>,
    record: CaseRecord,
    #[serde(default)]
    expect: BTreeMap<String, Decision>,
    #[serde(default)]
    gone: Vec<Held>,
    #[serde(default)]
    holds: Vec<Held>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Held {
    property: String,
    value: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum CaseRecord {
    UserSays(String),
    FactCandidate(Value),
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Add,
    Replace,
    Remove,
}

impl Decision {
    fn name(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Replace => "replace",
            Self::Remove => "remove",
        }
    }
}

fn shown(decisions: &BTreeMap<String, Decision>) -> String {
    if decisions.is_empty() {
        return "no change".to_owned();
    }
    decisions
        .iter()
        .map(|(property, decision)| format!("{} {property}", decision.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

struct Outcome {
    decided: BTreeMap<String, Decision>,
    /// How many operations the plan holds per kind of node. A remove and an add of one kind are one replace and
    /// count once; a link is not an operation on a kind.
    operations: BTreeMap<String, usize>,
    held: Vec<(String, Value)>,
    dropped: bool,
}

fn cases() -> Vec<Case> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/eval");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("the eval directory")
        .map(|entry| entry.expect("an eval file").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    files.sort();
    files
        .iter()
        .flat_map(|path| {
            let text = std::fs::read_to_string(path).expect("a readable eval file");
            serde_json::from_str::<Vec<Case>>(&text)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        })
        .collect()
}

fn received(case: &Case) -> ReceivedRecord {
    let (connector, type_id, payload) = match &case.record {
        CaseRecord::UserSays(text) => ("chat_engine", CHAT_MESSAGE_TYPE, chat("user", text)),
        CaseRecord::FactCandidate(payload) => (
            "enrichment",
            ENRICHMENT_FACT_CANDIDATE_TYPE,
            payload.clone(),
        ),
    };
    let provenance = format!("eval/{}", case.name);
    let now = OffsetDateTime::now_utc();
    let observed_at = now.format(&Rfc3339).expect("a time");
    ReceivedRecord {
        tenant_id: TENANT,
        connector: connector.to_owned(),
        envelope: Envelope {
            type_id: type_id.to_owned(),
            provenance: provenance.clone(),
            version: "v1".to_owned(),
            subject_id: Some(SUBJECT),
            observed_at: now,
        },
        record: json!({
            "type": type_id,
            "provenance": provenance,
            "version": "v1",
            "observed_at": observed_at,
            "subject_id": SUBJECT,
            "payload": payload,
        }),
        generation: 0,
    }
}

fn chat(role: &str, text: &str) -> Value {
    json!({
        "source": "chat_engine",
        "message_id": "message-1",
        "thread_id": "thread-1",
        "role": role,
        "text": text,
    })
}

fn profile(case: &Case, catalog: &Catalog) -> Profile {
    Profile {
        version: Some(1),
        facts: case
            .profile
            .iter()
            .map(|held| Fact {
                node_key: NodeKey(format!("construct:{TENANT}:{}", Uuid::new_v4())),
                category: catalog
                    .kind(&held.property)
                    .expect("a listed kind")
                    .category,
                property: held.property.clone(),
                value: held.value.clone(),
                owner: None,
            })
            .collect(),
        links: Vec::new(),
        marks: Vec::new(),
    }
}

fn outcome(profile: &Profile, plan: Option<&Plan>) -> Outcome {
    let property_of = |key: &NodeKey| {
        profile
            .facts
            .iter()
            .find(|fact| fact.node_key == *key)
            .map(|fact| fact.property.clone())
            .expect("a step on a key of the profile")
    };
    let mut adds = BTreeSet::new();
    let mut replaces = BTreeSet::new();
    let mut removes = BTreeSet::new();
    let mut add_steps: BTreeMap<String, usize> = BTreeMap::new();
    let mut replace_steps: BTreeMap<String, usize> = BTreeMap::new();
    let mut remove_steps: BTreeMap<String, usize> = BTreeMap::new();
    let mut gone = HashSet::new();
    let mut held: Vec<(String, Value)> = Vec::new();
    for step in plan.map(|plan| plan.steps.as_slice()).unwrap_or_default() {
        match &step.change {
            Change::AddEntity { properties, .. } => {
                for property in properties {
                    adds.insert(property.name.clone());
                    *add_steps.entry(property.name.clone()).or_default() += 1;
                    held.push((property.name.clone(), property.value.clone()));
                }
            }
            Change::ReplaceEntity {
                old, properties, ..
            } => {
                let property = property_of(old);
                *replace_steps.entry(property.clone()).or_default() += 1;
                replaces.insert(property);
                gone.insert(old.clone());
                for property in properties {
                    held.push((property.name.clone(), property.value.clone()));
                }
            }
            Change::RemoveEntity { entity } => {
                let property = property_of(entity);
                *remove_steps.entry(property.clone()).or_default() += 1;
                removes.insert(property);
                gone.insert(entity.clone());
            }
            // A link joins nodes the decisions already name.
            Change::AddLink { .. } | Change::RemoveLink { .. } => {}
            _ => panic!("the planner changes whole entities and links only"),
        }
    }
    held.extend(
        profile
            .facts
            .iter()
            .filter(|fact| !gone.contains(&fact.node_key))
            .map(|fact| (fact.property.clone(), fact.value.clone())),
    );
    let decided = adds
        .iter()
        .chain(&replaces)
        .chain(&removes)
        .map(|property| {
            let decision = if replaces.contains(property)
                || (removes.contains(property) && adds.contains(property))
            {
                Decision::Replace
            } else if adds.contains(property) {
                Decision::Add
            } else {
                Decision::Remove
            };
            (property.clone(), decision)
        })
        .collect();
    // A remove and an add of one kind are one replace, so they count once.
    let operations = adds
        .iter()
        .chain(&replaces)
        .chain(&removes)
        .map(|property| {
            let count = |steps: &BTreeMap<String, usize>| steps.get(property).copied().unwrap_or(0);
            (
                property.clone(),
                count(&replace_steps) + count(&add_steps).max(count(&remove_steps)),
            )
        })
        .collect();
    Outcome {
        decided,
        operations,
        held,
        dropped: plan.is_none(),
    }
}

fn comparable(text: &str) -> String {
    text.trim().to_lowercase()
}

fn stored(value: &Value) -> String {
    match value {
        Value::String(text) => comparable(text),
        other => comparable(&other.to_string()),
    }
}

fn same_value(left: &Value, right: &Value) -> bool {
    stored(left) == stored(right)
}

fn contradictions(case: &Case, outcome: &Outcome) -> Vec<String> {
    case.gone
        .iter()
        .filter(|gone| {
            outcome
                .held
                .iter()
                .any(|(property, value)| *property == gone.property && covers(value, &gone.value))
        })
        .map(|gone| format!("{}: {} is still held", gone.property, gone.value))
        .collect()
}

/// Whether a held value carries every field of the expected one: a node may hold more fields than the case states.
fn covers(held: &Value, expected: &Value) -> bool {
    match (held, expected) {
        (Value::Object(held), Value::Object(expected)) => expected.iter().all(|(field, value)| {
            held.get(field)
                .is_some_and(|actual| same_value(actual, value))
        }),
        _ => same_value(held, expected),
    }
}

fn missing(case: &Case, outcome: &Outcome) -> Vec<String> {
    case.holds
        .iter()
        .filter(|kept| {
            !outcome
                .held
                .iter()
                .any(|(property, value)| *property == kept.property && covers(value, &kept.value))
        })
        .map(|kept| {
            let held: Vec<String> = outcome
                .held
                .iter()
                .filter(|(property, _)| *property == kept.property)
                .map(|(_, value)| value.to_string())
                .collect();
            let held = if held.is_empty() {
                "nothing".to_owned()
            } else {
                held.join(", ")
            };
            format!(
                "{}: {} is not held (held: {held})",
                kept.property, kept.value
            )
        })
        .collect()
}

/// Keeps why the planner dropped a record, so the report says which case dropped, on which attempt and why.
#[derive(Default)]
struct Drops(Mutex<Vec<String>>);

impl Drops {
    /// The reasons of the drops since the last call.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().expect("the drop list"))
    }
}

impl IntakeEvents for Drops {
    #[allow(clippy::use_debug)]
    fn dropped(&self, event: DropEvent) {
        self.0
            .lock()
            .expect("the drop list")
            .push(format!("{:?} {:?}", event.stage, event.reason));
    }
}

struct DirectGateway {
    http: reqwest::Client,
    url: String,
    key: Option<String>,
    /// The header that carries the key; `Authorization: Bearer` when unset.
    key_header: Option<HeaderName>,
}

#[async_trait]
impl ServiceGatewayClientV1 for DirectGateway {
    async fn create_upstream(
        &self,
        _: SecurityContext,
        _: oagw_sdk::CreateUpstreamRequest,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn get_upstream(
        &self,
        _: SecurityContext,
        _: Uuid,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn list_upstreams(
        &self,
        _: SecurityContext,
        _: &oagw_sdk::ListQuery,
    ) -> Result<Vec<oagw_sdk::Upstream>, CanonicalError> {
        unimplemented!()
    }
    async fn update_upstream(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: oagw_sdk::UpdateUpstreamRequest,
    ) -> Result<oagw_sdk::Upstream, CanonicalError> {
        unimplemented!()
    }
    async fn delete_upstream(&self, _: SecurityContext, _: Uuid) -> Result<(), CanonicalError> {
        unimplemented!()
    }
    async fn create_route(
        &self,
        _: SecurityContext,
        _: oagw_sdk::CreateRouteRequest,
    ) -> Result<oagw_sdk::Route, CanonicalError> {
        unimplemented!()
    }
    async fn get_route(
        &self,
        _: SecurityContext,
        _: Uuid,
    ) -> Result<oagw_sdk::Route, CanonicalError> {
        unimplemented!()
    }
    async fn list_routes(
        &self,
        _: SecurityContext,
        _: Option<Uuid>,
        _: &oagw_sdk::ListQuery,
    ) -> Result<Vec<oagw_sdk::Route>, CanonicalError> {
        unimplemented!()
    }
    async fn update_route(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: oagw_sdk::UpdateRouteRequest,
    ) -> Result<oagw_sdk::Route, CanonicalError> {
        unimplemented!()
    }
    async fn delete_route(&self, _: SecurityContext, _: Uuid) -> Result<(), CanonicalError> {
        unimplemented!()
    }
    async fn resolve_proxy_target(
        &self,
        _: SecurityContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(oagw_sdk::Upstream, oagw_sdk::Route), CanonicalError> {
        unimplemented!()
    }
    async fn proxy_request(
        &self,
        _: SecurityContext,
        request: http::Request<Body>,
    ) -> Result<http::Response<Body>, CanonicalError> {
        let body = request
            .into_body()
            .into_bytes()
            .await
            .map_err(|error| CanonicalError::internal(error.to_string()).create())?;
        let mut post = self
            .http
            .post(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(key) = &self.key {
            post = match &self.key_header {
                Some(header) => post.header(header, key),
                None => post.header(AUTHORIZATION, format!("Bearer {key}")),
            };
        }
        let response = post
            .send()
            .await
            .map_err(|error| CanonicalError::internal(error.to_string()).create())?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|error| CanonicalError::internal(error.to_string()).create())?;
        Ok(http::Response::builder()
            .status(status.as_u16())
            .body(Body::Bytes(Bytes::from(bytes.to_vec())))
            .expect("a response"))
    }
}

fn planner(catalog: Catalog) -> (Planner, Arc<Drops>) {
    let required = |name: &str| {
        std::env::var(name).unwrap_or_else(|_| panic!("set {name} to run the evaluation"))
    };
    let drops = Arc::new(Drops::default());
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn ServiceGatewayClientV1>(Arc::new(DirectGateway {
        // No redirects: a redirect to another origin would carry a key kept in its own header along with it. An
        // endpoint that redirects therefore drops every case, with a refused HTTP 30x as the reason: point
        // `CONSTRUCT_EVAL_URL` at the final address.
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("an http client"),
        url: required("CONSTRUCT_EVAL_URL"),
        key: std::env::var("CONSTRUCT_EVAL_API_KEY").ok(),
        key_header: std::env::var("CONSTRUCT_EVAL_API_KEY_HEADER")
            .ok()
            .filter(|name| !name.is_empty())
            .map(|name| HeaderName::try_from(name).expect("a valid header name")),
    }));
    let model = ChatCompletionsModel::new(
        hub,
        ChatCompletionsSettings {
            upstream_alias: UPSTREAM.to_owned(),
            model: required("CONSTRUCT_EVAL_MODEL"),
            timeout: MODEL_TIMEOUT,
        },
    )
    .expect("a valid upstream alias");
    let planner = Planner::new(
        Arc::new(model),
        Arc::new(catalog),
        drops.clone(),
        PlannerCaps {
            max_rounds: NonZeroU32::new(10).expect("rounds"),
            max_tokens: NonZeroU64::new(30_000).expect("tokens"),
        },
    );
    (planner, drops)
}

fn context() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(TENANT)
        .build()
        .expect("a security context")
}

fn payload_schema(type_id: &str) -> Value {
    record_type_schema(type_id)
        .expect("a record type")
        .pointer("/allOf/1/properties/payload")
        .cloned()
        .expect("a payload schema")
}

#[test]
fn every_case_fits_the_profile_schema_and_its_record_type() {
    let catalog =
        Catalog::load(&construct_sdk::linked_schema::default_schema()).expect("the catalog");
    let cases = cases();
    let mut names = BTreeSet::new();
    for case in &cases {
        assert!(
            names.insert(case.name.clone()),
            "{}: a second case of this name",
            case.name
        );
        for held in case.profile.iter().chain(&case.gone).chain(&case.holds) {
            let spec = catalog
                .kind(&held.property)
                .unwrap_or_else(|| panic!("{}: no kind {}", case.name, held.property));
            spec.check(&held.value)
                .unwrap_or_else(|error| panic!("{}: {}: {error}", case.name, held.property));
        }
        for gone in &case.gone {
            assert!(
                case.profile
                    .iter()
                    .any(|held| held.property == gone.property
                        && same_value(&held.value, &gone.value)),
                "{}: {} is gone but not in the profile",
                case.name,
                gone.property
            );
        }
        for kept in &case.holds {
            assert!(
                !case
                    .gone
                    .iter()
                    .any(|gone| gone.property == kept.property
                        && same_value(&gone.value, &kept.value)),
                "{}: {} must be both gone and held",
                case.name,
                kept.property
            );
        }
        for property in case.expect.keys() {
            assert!(
                catalog.kind(property).is_some(),
                "{}: no kind {property}",
                case.name
            );
        }
        let record = received(case);
        let schema = payload_schema(&record.envelope.type_id);
        let validator = jsonschema::validator_for(&schema).expect("a valid schema");
        assert!(
            validator.is_valid(&record.record["payload"]),
            "{}: the payload does not fit its record type",
            case.name
        );
    }
}

/// What one case came to: the decisions, and the held-node checks.
struct Judged {
    outcome: Outcome,
    contradicting: Vec<String>,
    not_held: Vec<String>,
    /// Whether the first call dropped the record and a second one was made.
    retried: bool,
    /// Why each call dropped the record, in the order of the calls.
    drops: Vec<String>,
}

/// Plans one case. A record the planner drops is planned once more: a dropped call says the model or the endpoint
/// failed, which a second call mostly clears.
async fn judge(
    planner: &Planner,
    drops: &Drops,
    ctx: &SecurityContext,
    catalog: &Catalog,
    case: &Case,
) -> Judged {
    let profile = profile(case, catalog);
    let mut plan = planner.plan(ctx, &received(case), profile.clone()).await;
    let retried = plan.is_none();
    if retried {
        plan = planner.plan(ctx, &received(case), profile.clone()).await;
    }
    let outcome = outcome(&profile, plan.as_ref());
    let contradicting = contradictions(case, &outcome);
    let not_held = missing(case, &outcome);
    Judged {
        outcome,
        contradicting,
        not_held,
        retried,
        drops: drops.take(),
    }
}

/// Why a case missed, or `None` when it was decided and held as expected. A second node of an expected kind does not
/// make a case miss here: it counts against precision in the persona and kind tallies, which are what the persona
/// floors gate, and the decision-target test scores whole cases only.
fn miss(case: &Case, judged: &Judged) -> Option<String> {
    if judged.outcome.dropped {
        Some("dropped".to_owned())
    } else if judged.outcome.decided != case.expect {
        Some(format!(
            "expected {}, decided {}",
            shown(&case.expect),
            shown(&judged.outcome.decided)
        ))
    } else if !judged.not_held.is_empty() {
        Some(judged.not_held.join(", "))
    } else {
        None
    }
}

#[derive(Default, Clone, Copy)]
struct Tally {
    right: usize,
    decided: usize,
    expected: usize,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.right += other.right;
        self.decided += other.decided;
        self.expected += other.expected;
    }

    fn ratio(right: usize, whole: usize) -> f64 {
        if whole == 0 {
            return 1.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let score = right as f64 / whole as f64;
        score
    }

    fn precision(self) -> f64 {
        Self::ratio(self.right, self.decided)
    }

    fn recall(self) -> f64 {
        Self::ratio(self.right, self.expected)
    }
}

/// The case's decisions per kind of node: right when the kind and the decision are both expected. A case expects one
/// node of a kind, so each operation the plan holds beyond the first on a kind is a wrong one.
fn kind_tallies(case: &Case, outcome: &Outcome) -> BTreeMap<String, Tally> {
    let kinds: BTreeSet<&String> = case.expect.keys().chain(outcome.decided.keys()).collect();
    kinds
        .into_iter()
        .map(|kind| {
            let decided = outcome.decided.get(kind);
            let tally = Tally {
                right: usize::from(decided.is_some() && decided == case.expect.get(kind)),
                decided: outcome.operations.get(kind).copied().unwrap_or(0),
                expected: usize::from(case.expect.contains_key(kind)),
            };
            (kind.clone(), tally)
        })
        .collect()
}

#[derive(Default)]
struct Run {
    report: String,
    right: usize,
    contradictions: usize,
    not_held: usize,
    /// The records that needed a second call, per persona (the cases of no persona under an empty name).
    retries: BTreeMap<String, usize>,
    /// The cases that expect nothing and were dropped on both calls: no plan was ever seen for them.
    unobserved: Vec<String>,
    personas: BTreeMap<String, Tally>,
    kinds: BTreeMap<String, Tally>,
}

/// Plans every case and keeps the report and the tallies.
async fn run(cases: &[Case]) -> Run {
    let catalog =
        Catalog::load(&construct_sdk::linked_schema::default_schema()).expect("the catalog");
    let (planner, drops) = planner(
        Catalog::load(&construct_sdk::linked_schema::default_schema()).expect("the catalog"),
    );
    let ctx = context();
    let mut run = Run::default();
    for case in cases {
        let judged = judge(&planner, &drops, &ctx, &catalog, case).await;
        match miss(case, &judged) {
            Some(why) => writeln!(run.report, "MISS {}: {why}", case.name).expect("a line"),
            None => run.right += 1,
        }
        for (attempt, why) in judged.drops.iter().enumerate() {
            writeln!(run.report, "DROP {} call {}: {why}", case.name, attempt + 1).expect("a line");
        }
        if judged.outcome.dropped && case.expect.is_empty() {
            run.unobserved.push(case.name.clone());
        }
        if judged.retried {
            writeln!(run.report, "RETRIED {}", case.name).expect("a line");
            *run.retries
                .entry(case.persona.clone().unwrap_or_default())
                .or_default() += 1;
        }
        // A dropped record leaves the profile as it was: that is a miss, not a node held against the case.
        if !judged.outcome.dropped {
            run.not_held += judged.not_held.len();
            run.contradictions += judged.contradicting.len();
            for pair in &judged.contradicting {
                writeln!(run.report, "CONTRADICTION {}: {pair}", case.name).expect("a line");
            }
        }
        for (kind, tally) in kind_tallies(case, &judged.outcome) {
            run.kinds.entry(kind).or_default().add(tally);
            if let Some(persona) = &case.persona {
                run.personas.entry(persona.clone()).or_default().add(tally);
            }
        }
    }
    run
}

fn cases_of(with_persona: bool) -> Vec<Case> {
    cases()
        .into_iter()
        .filter(|case| case.persona.is_some() == with_persona)
        .collect()
}

// @cpt-dod:cpt-cf-construct-dod-planner-eval:p1
#[tokio::test]
#[ignore = "calls a model: set CONSTRUCT_EVAL_URL, CONSTRUCT_EVAL_MODEL, CONSTRUCT_EVAL_API_KEY and, when the key goes in its own header, CONSTRUCT_EVAL_API_KEY_HEADER"]
async fn the_planner_meets_the_decision_target() {
    let cases = cases_of(false);
    let mut run = run(&cases).await;
    #[allow(clippy::cast_precision_loss)]
    let score = run.right as f64 / cases.len() as f64;
    writeln!(
        run.report,
        "decisions: {}/{} ({:.1} %), contradicting pairs: {}, records retried: {}",
        run.right,
        cases.len(),
        score * 100.0,
        run.contradictions,
        run.retries.values().sum::<usize>()
    )
    .expect("a line");
    println!("{}", run.report);
    assert!(
        score >= DECISION_TARGET && run.contradictions == 0,
        "{}",
        run.report
    );
}

/// Precision and recall floors per persona, on the decisions (which kind of node, add, replace or remove). A floor
/// tolerates a persona's largest case decided wrong. The held-node checks (a superseded node still held, a node the
/// case holds missing) are not floor-based: any of them on a completed plan fails the test. Only a dropped record is
/// tolerated there, once per persona.
const PERSONA_FLOORS: [(&str, f64, f64); 3] = [
    ("learner", 0.6, 0.6),
    ("instructor", 0.75, 0.75),
    ("researcher", 0.6, 0.6),
];

/// Precision and recall floors per kind of node: each persona that has the kind may get one case wrong, which costs
/// the kind at most one expected node. A floor of 0 leaves a kind to the persona floors.
const KIND_FLOORS: [(&str, f64, f64); 6] = [
    ("activity", 0.0, 0.0),
    ("competitor", 0.0, 0.0),
    ("partner", 0.5, 0.5),
    ("person", 1.0 / 3.0, 1.0 / 3.0),
    ("project", 0.4, 0.4),
    ("team", 0.0, 0.0),
];

// A kind the model invents has a row and no floor: it counts against the persona's precision, and its own row is
// printed for reading only.
#[tokio::test]
#[ignore = "calls a model: set CONSTRUCT_EVAL_URL, CONSTRUCT_EVAL_MODEL, CONSTRUCT_EVAL_API_KEY and, when the key goes in its own header, CONSTRUCT_EVAL_API_KEY_HEADER"]
async fn the_planner_holds_its_floors_on_every_persona() {
    let cases = cases_of(true);
    let mut run = run(&cases).await;
    let mut failures = Vec::new();
    for (title, rows, floors) in [
        ("persona", &run.personas, &PERSONA_FLOORS[..]),
        ("kind", &run.kinds, &KIND_FLOORS[..]),
    ] {
        for (name, tally) in rows {
            writeln!(
                run.report,
                "{title} {name}: precision {:.3}, recall {:.3}",
                tally.precision(),
                tally.recall()
            )
            .expect("a line");
            if let Some((_, precision, recall)) = floors.iter().find(|(floor, ..)| floor == name) {
                if tally.precision() < *precision {
                    failures.push(format!("{title} {name}: precision under {precision}"));
                }
                if tally.recall() < *recall {
                    failures.push(format!("{title} {name}: recall under {recall}"));
                }
            }
        }
        for (floor, ..) in floors {
            if !rows.contains_key(*floor) {
                failures.push(format!("{title} {floor}: a floor with no case"));
            }
        }
    }
    // A second call clears one dropped record per persona; more says the planner or the endpoint is failing.
    for (persona, retried) in &run.retries {
        if *retried > 1 {
            failures.push(format!(
                "persona {persona}: {retried} records needed a second call"
            ));
        }
    }
    // A case that expects nothing and drops on both calls scores perfectly whatever the planner does: it fails.
    for case in &run.unobserved {
        failures.push(format!("{case}: dropped on both calls, no plan was seen"));
    }
    if run.contradictions > 0 || run.not_held > 0 {
        failures.push(format!(
            "held nodes: {} superseded still held, {} expected not held",
            run.contradictions, run.not_held
        ));
    }
    println!("{}", run.report);
    assert!(
        failures.is_empty(),
        "{}\n{}",
        failures.join("\n"),
        run.report
    );
}

fn canned_case(expect: &Value, gone: &Value) -> Case {
    serde_json::from_value(json!({
        "name": "canned",
        "profile": [],
        "record": { "user_says": "x" },
        "expect": expect,
        "gone": gone,
    }))
    .expect("a case")
}

fn canned_outcome(
    decided: &[(&str, Decision)],
    operations: &[(&str, usize)],
    held: &[(&str, Value)],
) -> Outcome {
    Outcome {
        decided: decided
            .iter()
            .map(|(kind, decision)| ((*kind).to_owned(), *decision))
            .collect(),
        operations: operations
            .iter()
            .map(|(kind, count)| ((*kind).to_owned(), *count))
            .collect(),
        held: held
            .iter()
            .map(|(kind, value)| ((*kind).to_owned(), value.clone()))
            .collect(),
        dropped: false,
    }
}

#[test]
fn a_held_value_may_carry_more_fields_than_the_case_states() {
    let expected = json!({ "name": "Tiny Lisp", "status": "finished" });
    assert!(covers(
        &json!({ "name": "Tiny Lisp ", "status": "Finished", "stage": "x" }),
        &expected
    ));
    assert!(!covers(
        &json!({ "name": "Tiny Lisp", "status": "in progress" }),
        &expected
    ));
    assert!(!covers(&json!({ "name": "Tiny Lisp" }), &expected));
}

#[test]
fn a_superseded_node_is_flagged_however_it_is_still_held() {
    let case = canned_case(
        &json!({ "project": "replace" }),
        &json!([{ "property": "project", "value": { "name": "Tiny Lisp", "status": "in progress" } }]),
    );
    let flagged = |held: Value| {
        let outcome = canned_outcome(
            &[("project", Decision::Replace)],
            &[("project", 1)],
            &[("project", held)],
        );
        !contradictions(&case, &outcome).is_empty()
    };
    assert!(flagged(
        json!({ "name": "Tiny Lisp", "status": "in progress" })
    ));
    assert!(flagged(
        json!({ "name": "Tiny Lisp", "status": "in progress " })
    ));
    assert!(flagged(
        json!({ "name": "Tiny Lisp", "status": "in progress", "stage": "x" })
    ));
    assert!(!flagged(
        json!({ "name": "Tiny Lisp", "status": "finished" })
    ));
}

#[test]
fn a_second_node_of_an_expected_kind_is_a_wrong_decision() {
    let case = canned_case(&json!({ "person": "add" }), &json!([]));
    let one = canned_outcome(&[("person", Decision::Add)], &[("person", 1)], &[]);
    let two = canned_outcome(&[("person", Decision::Add)], &[("person", 2)], &[]);
    let tally = |outcome: &Outcome| kind_tallies(&case, outcome)["person"];
    assert!((tally(&one).precision() - 1.0).abs() < f64::EPSILON);
    assert!((tally(&two).precision() - 0.5).abs() < f64::EPSILON);
    assert!((tally(&two).recall() - 1.0).abs() < f64::EPSILON);
}

#[test]
fn a_node_decided_where_none_is_expected_costs_precision_only() {
    let case = canned_case(&json!({}), &json!([]));
    let outcome = canned_outcome(&[("me", Decision::Add)], &[("me", 1)], &[]);
    let tally = kind_tallies(&case, &outcome)["me"];
    assert!(tally.precision().abs() < f64::EPSILON);
    assert!((tally.recall() - 1.0).abs() < f64::EPSILON);
}

fn canned_profile(kinds: &[(&str, &str)]) -> (Profile, Vec<NodeKey>) {
    let catalog =
        Catalog::load(&construct_sdk::linked_schema::default_schema()).expect("the catalog");
    let keys: Vec<NodeKey> = kinds
        .iter()
        .map(|_| NodeKey(format!("construct:{TENANT}:{}", Uuid::new_v4())))
        .collect();
    let facts = kinds
        .iter()
        .zip(&keys)
        .map(|((kind, name), key)| Fact {
            node_key: key.clone(),
            category: catalog.kind(kind).expect("a listed kind").category,
            property: (*kind).to_owned(),
            value: json!({ "name": name }),
            owner: None,
        })
        .collect();
    (
        Profile {
            version: Some(1),
            facts,
            links: Vec::new(),
            marks: Vec::new(),
        },
        keys,
    )
}

fn canned_plan(changes: Vec<(&str, Change)>) -> Plan {
    Plan {
        tenant_id: TENANT,
        subject_id: SUBJECT,
        origin: construct::domain::plan::Origin::Retention,
        profile_version: Some(1),
        steps: changes
            .into_iter()
            .map(|(kind, change)| construct::domain::plan::Step {
                entity_kind: kind.to_owned(),
                change,
                confidence: None,
            })
            .collect(),
    }
}

fn add(kind: &str, name: &str) -> (String, Change) {
    (
        kind.to_owned(),
        Change::AddEntity {
            key: NodeKey(format!("construct:{TENANT}:{}", Uuid::new_v4())),
            owner: None,
            properties: vec![construct::domain::plan::Property::new(
                kind,
                json!({ "name": name }),
            )],
        },
    )
}

fn planned(changes: &[(String, Change)]) -> Plan {
    canned_plan(
        changes
            .iter()
            .map(|(kind, change)| (kind.as_str(), change.clone()))
            .collect(),
    )
}

#[test]
fn two_adds_of_one_kind_are_two_operations_and_one_decision() {
    let (profile, _) = canned_profile(&[]);
    let plan = planned(&[add("person", "Ines Haugen"), add("person", "Jonas Reyes")]);
    let outcome = outcome(&profile, Some(&plan));
    assert_eq!(outcome.operations.get("person"), Some(&2));
    assert_eq!(outcome.decided.get("person"), Some(&Decision::Add));
}

#[test]
fn a_remove_and_an_add_of_one_kind_are_one_replace() {
    let (profile, keys) = canned_profile(&[("project", "Tiny Lisp")]);
    let plan = planned(&[
        (
            "project".to_owned(),
            Change::RemoveEntity {
                entity: keys[0].clone(),
            },
        ),
        add("project", "Tiny Lisp"),
    ]);
    let outcome = outcome(&profile, Some(&plan));
    assert_eq!(outcome.operations.get("project"), Some(&1));
    assert_eq!(outcome.decided.get("project"), Some(&Decision::Replace));
}

#[test]
fn one_replace_entity_is_one_operation_and_a_replace() {
    let (profile, keys) = canned_profile(&[("partner", "Helix Systems")]);
    let plan = planned(&[(
        "partner".to_owned(),
        Change::ReplaceEntity {
            old: keys[0].clone(),
            key: keys[0].clone(),
            owner: None,
            properties: vec![construct::domain::plan::Property::new(
                "partner",
                json!({ "name": "Helix Systems", "status": "signed" }),
            )],
        },
    )]);
    let outcome = outcome(&profile, Some(&plan));
    assert_eq!(outcome.operations.get("partner"), Some(&1));
    assert_eq!(outcome.decided.get("partner"), Some(&Decision::Replace));
}

#[test]
fn a_link_is_not_an_operation_on_a_kind() {
    let (profile, keys) = canned_profile(&[("person", "Ines Haugen")]);
    let new = add("project", "Tiny Lisp");
    let new_key = match &new.1 {
        Change::AddEntity { key, .. } => key.clone(),
        _ => unreachable!(),
    };
    let plan = planned(&[
        new,
        (
            "works_on".to_owned(),
            Change::AddLink {
                kind: "works_on".to_owned(),
                from: keys[0].clone(),
                to: new_key,
                properties: Vec::new(),
            },
        ),
    ]);
    let outcome = outcome(&profile, Some(&plan));
    assert_eq!(outcome.operations.len(), 1);
    assert_eq!(outcome.operations.get("project"), Some(&1));
}
