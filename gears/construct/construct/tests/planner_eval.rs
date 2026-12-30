#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use construct::config::AdmissionConfig;
use construct::domain::admission::meets_floor;
use construct::domain::plan::{Change, Forgetting, NodeKey, Plan, Step};
use construct::domain::planner::agent::{Planner, PlannerCaps};
use construct::domain::planner::catalog::Catalog;
use construct::domain::profile::{Fact, Profile};
use construct::domain::record_intake::{DropEvent, Envelope, IntakeEvents, ReceivedRecord};
use construct::infra::model::chat_completions::{ChatCompletionsModel, ChatCompletionsSettings};
use construct_sdk::gts::{
    CHAT_MESSAGE_TYPE, ENRICHMENT_FACT_CANDIDATE_TYPE, SCREEN_TEXT_TYPE, record_type_schema,
};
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
/// The token cap of one planner run, the gear's default.
const MAX_TOKENS: u64 = 50_000;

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
    #[serde(default)]
    links: Vec<ExpectedLink>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Held {
    property: String,
    value: Value,
}

/// A link the plan's outcome must hold.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedLink {
    kind: String,
    from: End,
    to: End,
}

/// One end of an expected link: a node of a kind.
/// With `name`, the node must hold that name.
/// Without it, any node of the kind fits, for nodes whose name the model words.
/// The unnamed ends of one kind in a case stand for one node.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct End {
    property: String,
    #[serde(default)]
    name: Option<String>,
}

impl End {
    fn shown(&self) -> String {
        match &self.name {
            Some(name) => format!("{} {name}", self.property),
            None => self.property.clone(),
        }
    }

    /// Whether `held` fits a stated name. An unnamed end fits through the case's binding, not here.
    fn names(&self, held: &HeldEnd) -> bool {
        self.name
            .as_ref()
            .is_none_or(|name| held.name.as_ref() == Some(&comparable(name)))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum CaseRecord {
    UserSays(String),
    FactCandidate(Value),
    ScreenText(Value),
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

/// One end of a link the outcome holds: the node, its kind and its comparable `name`, when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HeldEnd {
    key: NodeKey,
    property: String,
    name: Option<String>,
}

#[derive(Debug)]
struct HeldLink {
    kind: String,
    from: HeldEnd,
    to: HeldEnd,
}

/// A step of the plan with its label for the report.
struct LabelledStep {
    label: String,
    step: Step,
}

/// A link of the plan or the profile, by the keys of its ends.
struct JoinedLink {
    kind: String,
    from: NodeKey,
    to: NodeKey,
}

struct Outcome {
    decided: BTreeMap<String, Decision>,
    /// How many operations the plan holds per kind of node. A remove and an add of one kind are one replace and
    /// count once; a link is not an operation on a kind.
    operations: BTreeMap<String, usize>,
    held: Vec<(String, Value)>,
    /// The links the plan adds, joined with the ones the profile holds, as the held nodes are.
    links: Vec<HeldLink>,
    steps: Vec<LabelledStep>,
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
        CaseRecord::ScreenText(payload) => ("screen", SCREEN_TEXT_TYPE, payload.clone()),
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
        candidates: Vec::new(),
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
        links: held_links(profile, plan),
        steps: labelled_steps(plan),
        dropped: plan.is_none(),
    }
}

/// The links the profile holds that the plan leaves, plus the ones it adds. A link whose end the plan retires goes
/// with it, and a link with an end no node of the profile or the plan holds is left out.
fn held_links(profile: &Profile, plan: Option<&Plan>) -> Vec<HeldLink> {
    let end = |key: &NodeKey, property: &str, value: &Value| HeldEnd {
        key: key.clone(),
        property: property.to_owned(),
        name: value.get("name").map(stored),
    };
    let mut ends: HashMap<NodeKey, HeldEnd> = profile
        .facts
        .iter()
        .map(|fact| {
            (
                fact.node_key.clone(),
                end(&fact.node_key, &fact.property, &fact.value),
            )
        })
        .collect();
    let mut links: Vec<JoinedLink> = profile
        .links
        .iter()
        .map(|link| JoinedLink {
            kind: link.kind.clone(),
            from: link.from.clone(),
            to: link.to.clone(),
        })
        .collect();
    let mut retired = HashSet::new();
    for step in plan.map(|plan| plan.steps.as_slice()).unwrap_or_default() {
        match &step.change {
            Change::AddEntity {
                key, properties, ..
            } => {
                if let Some(property) = properties.first() {
                    ends.insert(key.clone(), end(key, &property.name, &property.value));
                }
            }
            Change::ReplaceEntity {
                old,
                key,
                properties,
                ..
            } => {
                if key != old {
                    retired.insert(old.clone());
                }
                if let Some(property) = properties.first() {
                    ends.insert(key.clone(), end(key, &property.name, &property.value));
                }
            }
            Change::RemoveEntity { entity } => {
                retired.insert(entity.clone());
            }
            Change::AddLink { kind, from, to, .. } => links.push(JoinedLink {
                kind: kind.clone(),
                from: from.clone(),
                to: to.clone(),
            }),
            Change::RemoveLink { kind, from, to } => {
                links.retain(|link| !(link.kind == *kind && link.from == *from && link.to == *to));
            }
            // The planner changes whole entities, and `outcome` refuses any other change.
            Change::AddProperty { .. }
            | Change::ReplaceProperty { .. }
            | Change::RemoveProperty { .. } => {}
        }
    }
    links
        .into_iter()
        .filter(|link| !retired.contains(&link.from) && !retired.contains(&link.to))
        .filter_map(|link| {
            Some(HeldLink {
                kind: link.kind,
                from: ends.get(&link.from)?.clone(),
                to: ends.get(&link.to)?.clone(),
            })
        })
        .collect()
}

/// Each step of the plan, labelled by what it does and to which kind.
fn labelled_steps(plan: Option<&Plan>) -> Vec<LabelledStep> {
    plan.map(|plan| plan.steps.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|step| {
            let verb = match &step.change {
                Change::AddEntity { .. } => "add",
                Change::ReplaceEntity { .. } => "replace",
                Change::RemoveEntity { .. } => "remove",
                Change::AddProperty { .. } => "add property of",
                Change::ReplaceProperty { .. } => "replace property of",
                Change::RemoveProperty { .. } => "remove property of",
                Change::AddLink { .. } => "link",
                Change::RemoveLink { .. } => "unlink",
            };
            LabelledStep {
                label: format!("{verb} {}", step.entity_kind),
                step: step.clone(),
            }
        })
        .collect()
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

/// The steps of the plan Admission would drop it for: those that do not meet its default confidence floor.
fn unsure(outcome: &Outcome) -> Vec<String> {
    let floor = AdmissionConfig::default().confidence_floor;
    outcome
        .steps
        .iter()
        .filter(|labelled| !meets_floor(&labelled.step, floor))
        .map(|labelled| match labelled.step.confidence {
            Some(confidence) => format!(
                "{} at {confidence} is under the confidence floor {floor}",
                labelled.label
            ),
            None => format!("{} has no confidence, the floor is {floor}", labelled.label),
        })
        .collect()
}

/// The node each kind without a stated name stands for.
type Binding<'a> = HashMap<&'a str, &'a NodeKey>;

/// Every way to pick one node per unnamed kind. A kind no held link ends at has no node to pick and stays unbound.
fn bindings<'a>(case: &'a Case, outcome: &'a Outcome) -> Vec<Binding<'a>> {
    let unnamed: BTreeSet<&str> = case
        .links
        .iter()
        .flat_map(|link| [&link.from, &link.to])
        .filter(|end| end.name.is_none())
        .map(|end| end.property.as_str())
        .collect();
    let mut all = vec![Binding::new()];
    for property in unnamed {
        let mut nodes: Vec<&NodeKey> = Vec::new();
        for held in outcome.links.iter().flat_map(|link| [&link.from, &link.to]) {
            if held.property == property && !nodes.contains(&&held.key) {
                nodes.push(&held.key);
            }
        }
        if nodes.is_empty() {
            continue;
        }
        all = all
            .into_iter()
            .flat_map(|binding| {
                nodes.iter().map(move |node| {
                    let mut picked = binding.clone();
                    picked.insert(property, node);
                    picked
                })
            })
            .collect();
    }
    all
}

/// Whether the outcome holds `expected`, an unnamed end being the node `binding` gives its kind.
fn holds(outcome: &Outcome, expected: &ExpectedLink, binding: &Binding) -> bool {
    let fits = |end: &End, held: &HeldEnd| {
        end.property == held.property
            && end.names(held)
            && (end.name.is_some() || binding.get(end.property.as_str()) == Some(&&held.key))
    };
    outcome.links.iter().any(|held| {
        held.kind == expected.kind
            && fits(&expected.from, &held.from)
            && fits(&expected.to, &held.to)
    })
}

/// The links the case expects that the outcome does not hold.
/// The unnamed ends of one kind stand for one node: the links are held only when one node of the kind has all of them.
/// Otherwise the report is against the node that has the most.
fn missing_links(case: &Case, outcome: &Outcome) -> Vec<String> {
    let mut best: Option<Vec<&ExpectedLink>> = None;
    for binding in bindings(case, outcome) {
        let lacking: Vec<&ExpectedLink> = case
            .links
            .iter()
            .filter(|expected| !holds(outcome, expected, &binding))
            .collect();
        if best.as_ref().is_none_or(|best| lacking.len() < best.len()) {
            best = Some(lacking);
        }
    }
    best.unwrap_or_default()
        .into_iter()
        .map(|expected| {
            format!(
                "link {} from {} to {} is not held",
                expected.kind,
                expected.from.shown(),
                expected.to.shown()
            )
        })
        .collect()
}

/// The nodes held twice: two of one kind with the same name. A planner that adds a node the profile already holds
/// leaves such a pair, whatever the case expects.
fn duplicates(outcome: &Outcome) -> Vec<String> {
    let mut seen: Vec<(&String, String)> = Vec::new();
    let mut twice = Vec::new();
    for (property, value) in &outcome.held {
        let Some(name) = value.get("name") else {
            continue;
        };
        let key = (property, stored(name));
        if seen.contains(&key) {
            twice.push(format!("{property}: {name} is held twice"));
        } else {
            seen.push(key);
        }
    }
    twice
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
    fn dropped(&self, event: DropEvent) {
        self.0.lock().expect("the drop list").push(format!(
            "{} {}",
            event.stage.name(),
            event.reason.name()
        ));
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
    async fn get_upstream_by_alias(
        &self,
        _: SecurityContext,
        _: &str,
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
    async fn delete_upstream(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: Option<oagw_sdk::Revision>,
    ) -> Result<(), CanonicalError> {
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
    async fn delete_route(
        &self,
        _: SecurityContext,
        _: Uuid,
        _: Option<oagw_sdk::Revision>,
    ) -> Result<(), CanonicalError> {
        unimplemented!()
    }
    async fn resolve_proxy_target(
        &self,
        _: SecurityContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<oagw_sdk::ResolvedTarget, CanonicalError> {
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
        // endpoint that redirects therefore drops every case, and the drop line does not say why: point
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
            max_tokens: NonZeroU64::new(MAX_TOKENS).expect("tokens"),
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
        for link in &case.links {
            let spec = catalog
                .link(&link.kind)
                .unwrap_or_else(|| panic!("{}: no link kind {}", case.name, link.kind));
            assert!(
                spec.kind().from.contains(&link.from.property.as_str()),
                "{}: a {} link does not start at a {}",
                case.name,
                link.kind,
                link.from.property
            );
            assert!(
                spec.kind().to.contains(&link.to.property.as_str()),
                "{}: a {} link does not end at a {}",
                case.name,
                link.kind,
                link.to.property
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
    /// The nodes the plan leaves held twice: a node the profile holds, added again.
    duplicated: Vec<String>,
    /// Whether the first call dropped the record and a second one was made.
    retried: bool,
    /// Why each call dropped the record, in the order of the calls.
    drops: Vec<String>,
}

/// Plans one case. With `retry`, a record the planner drops is planned once more: a dropped call says the model or
/// the endpoint failed, which a second call mostly clears.
async fn judge(
    planner: &Planner,
    drops: &Drops,
    ctx: &SecurityContext,
    catalog: &Catalog,
    case: &Case,
    retry: bool,
) -> Judged {
    let profile = profile(case, catalog);
    let mut plan = planner.plan(ctx, &received(case), profile.clone()).await;
    let retried = retry && plan.is_none();
    if retried {
        plan = planner.plan(ctx, &received(case), profile.clone()).await;
    }
    let outcome = outcome(&profile, plan.as_ref());
    let contradicting = contradictions(case, &outcome);
    let not_held = missing(case, &outcome);
    let duplicated = duplicates(&outcome);
    Judged {
        outcome,
        contradicting,
        not_held,
        duplicated,
        retried,
        drops: drops.take(),
    }
}

/// Why a case missed, or `None` when it was decided and held as expected.
/// Every step must meet the confidence floor, and every expected link must be held.
/// A second node of an expected kind is not a miss here: it counts against precision in the tallies.
/// Only the decision-target test fails on a miss.
/// The persona test reports the `MISS` line and scores its tallies as before.
fn miss(case: &Case, judged: &Judged) -> Option<String> {
    if judged.outcome.dropped {
        Some("dropped".to_owned())
    } else if judged.outcome.decided != case.expect {
        Some(format!(
            "expected {}, decided {}",
            shown(&case.expect),
            shown(&judged.outcome.decided)
        ))
    } else {
        let why: Vec<String> = judged
            .not_held
            .iter()
            .cloned()
            .chain(unsure(&judged.outcome))
            .chain(missing_links(case, &judged.outcome))
            .collect();
        (!why.is_empty()).then(|| why.join(", "))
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
    /// The nodes a plan left held twice.
    duplicated: usize,
    /// The records that needed a second call, per persona. Only the persona run makes a second call.
    retries: BTreeMap<String, usize>,
    /// The cases that expect nothing and were dropped, on every call made: no plan was seen for them.
    unobserved: Vec<String>,
    personas: BTreeMap<String, Tally>,
    kinds: BTreeMap<String, Tally>,
}

/// Adds what one case came to into the run: the report lines, the counters and the tallies.
fn record(run: &mut Run, case: &Case, judged: &Judged) {
    match miss(case, judged) {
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
        if let Some(persona) = &case.persona {
            *run.retries.entry(persona.clone()).or_default() += 1;
        }
    }
    // A dropped record leaves the profile as it was: that is a miss, not a node held against the case.
    if !judged.outcome.dropped {
        run.not_held += judged.not_held.len();
        run.contradictions += judged.contradicting.len();
        run.duplicated += judged.duplicated.len();
        for pair in &judged.contradicting {
            writeln!(run.report, "CONTRADICTION {}: {pair}", case.name).expect("a line");
        }
        for pair in &judged.duplicated {
            writeln!(run.report, "DUPLICATE {}: {pair}", case.name).expect("a line");
        }
    }
    for (kind, tally) in kind_tallies(case, &judged.outcome) {
        run.kinds.entry(kind).or_default().add(tally);
        if let Some(persona) = &case.persona {
            run.personas.entry(persona.clone()).or_default().add(tally);
        }
    }
}

/// Plans every case and keeps the report and the tallies. With `retry`, a dropped record is planned a second time.
async fn run(cases: &[Case], retry: bool) -> Run {
    let catalog =
        Catalog::load(&construct_sdk::linked_schema::default_schema()).expect("the catalog");
    let (planner, drops) = planner(
        Catalog::load(&construct_sdk::linked_schema::default_schema()).expect("the catalog"),
    );
    let ctx = context();
    let mut run = Run::default();
    for case in cases {
        let judged = judge(&planner, &drops, &ctx, &catalog, case, retry).await;
        record(&mut run, case, &judged);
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
    // No second call here: a dropped record is a miss.
    let mut run = run(&cases, false).await;
    #[allow(clippy::cast_precision_loss)]
    let score = run.right as f64 / cases.len() as f64;
    writeln!(
        run.report,
        "decisions: {}/{} ({:.1} %), contradicting pairs: {}",
        run.right,
        cases.len(),
        score * 100.0,
        run.contradictions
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
/// case holds missing, a node held twice) are not floor-based: any of them on a completed plan fails the test. Only a
/// dropped record is tolerated there, once per persona.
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

/// What fails a persona run: a score under its floor, a floor with no case, more than one record needing a second
/// call in a persona, a case that expects nothing and was dropped on both calls, and the held-node checks (a
/// superseded node still held, a node the case holds missing, a node added that the profile already holds). The
/// floors are on the decisions, so they accept one wrong or invented node per persona; the held-node checks accept
/// none.
///
/// A kind the model invents has a row and no floor: it counts against its persona's precision, and its own row is
/// for reading only.
fn floor_failures(
    run: &Run,
    persona_floors: &[(&str, f64, f64)],
    kind_floors: &[(&str, f64, f64)],
) -> Vec<String> {
    let mut failures = Vec::new();
    for (title, rows, floors) in [
        ("persona", &run.personas, persona_floors),
        ("kind", &run.kinds, kind_floors),
    ] {
        for (name, tally) in rows {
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
    if run.contradictions > 0 || run.not_held > 0 || run.duplicated > 0 {
        failures.push(format!(
            "held nodes: {} superseded still held, {} expected not held, {} held twice",
            run.contradictions, run.not_held, run.duplicated
        ));
    }
    failures
}

#[tokio::test]
#[ignore = "calls a model: set CONSTRUCT_EVAL_URL, CONSTRUCT_EVAL_MODEL, CONSTRUCT_EVAL_API_KEY and, when the key goes in its own header, CONSTRUCT_EVAL_API_KEY_HEADER"]
async fn the_planner_holds_its_floors_on_every_persona() {
    let cases = cases_of(true);
    let mut run = run(&cases, true).await;
    for (title, rows) in [("persona", &run.personas), ("kind", &run.kinds)] {
        for (name, tally) in rows {
            writeln!(
                run.report,
                "{title} {name}: precision {:.3}, recall {:.3}",
                tally.precision(),
                tally.recall()
            )
            .expect("a line");
        }
    }
    let failures = floor_failures(&run, &PERSONA_FLOORS, &KIND_FLOORS);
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
        links: Vec::new(),
        steps: Vec::new(),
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
            candidates: Vec::new(),
        },
        keys,
    )
}

fn canned_plan(changes: Vec<(&str, Change)>) -> Plan {
    Plan {
        tenant_id: TENANT,
        subject_id: SUBJECT,
        origin: construct::domain::plan::Origin::Retention,
        restated: Vec::new(),
        forgetting: Forgetting::default(),
        profile_version: Some(1),
        steps: changes
            .into_iter()
            .map(|(kind, change)| construct::domain::plan::Step {
                entity_kind: kind.to_owned(),
                change,
                confidence: None,
            })
            .collect(),
        candidates: None,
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

fn run_of(persona: Tally) -> Run {
    let mut run = Run::default();
    run.personas.insert("learner".to_owned(), persona);
    run
}

const GOOD: Tally = Tally {
    right: 5,
    decided: 5,
    expected: 5,
};

#[test]
fn a_persona_under_its_floor_fails_and_one_at_it_passes() {
    let floors = [("learner", 0.6, 0.6)];
    let at = Tally {
        right: 3,
        decided: 5,
        expected: 5,
    };
    let under = Tally {
        right: 2,
        decided: 5,
        expected: 5,
    };
    assert!(floor_failures(&run_of(at), &floors, &[]).is_empty());
    let failures = floor_failures(&run_of(under), &floors, &[]);
    assert!(failures.iter().any(|line| line.contains("precision under")));
    assert!(failures.iter().any(|line| line.contains("recall under")));
}

#[test]
fn a_floor_with_no_case_fails() {
    let failures = floor_failures(
        &run_of(GOOD),
        &[("learner", 0.6, 0.6)],
        &[("team", 0.5, 0.5)],
    );
    assert_eq!(failures, ["kind team: a floor with no case"]);
}

#[test]
fn a_kind_the_model_invents_has_no_floor_to_fail() {
    let mut run = run_of(GOOD);
    run.kinds.insert(
        "me".to_owned(),
        Tally {
            right: 0,
            decided: 1,
            expected: 0,
        },
    );
    assert!(floor_failures(&run, &[("learner", 0.6, 0.6)], &[]).is_empty());
}

#[test]
fn a_second_call_is_tolerated_once_per_persona() {
    let floors = [("learner", 0.6, 0.6)];
    let mut run = run_of(GOOD);
    run.retries.insert("learner".to_owned(), 1);
    assert!(floor_failures(&run, &floors, &[]).is_empty());
    run.retries.insert("learner".to_owned(), 2);
    let failures = floor_failures(&run, &floors, &[]);
    assert_eq!(
        failures,
        ["persona learner: 2 records needed a second call"]
    );
}

#[test]
fn a_case_that_expects_nothing_and_was_dropped_twice_fails() {
    let mut run = run_of(GOOD);
    run.unobserved
        .push("learner-question-states-no-fact".to_owned());
    let failures = floor_failures(&run, &[("learner", 0.6, 0.6)], &[]);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("dropped on both calls"));
}

#[test]
fn a_held_node_failure_fails_whatever_the_floors_say() {
    let floors = [("learner", 0.6, 0.6)];
    for (contradictions, not_held, duplicated) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
        let mut run = run_of(GOOD);
        run.contradictions = contradictions;
        run.not_held = not_held;
        run.duplicated = duplicated;
        let failures = floor_failures(&run, &floors, &[]);
        assert_eq!(
            failures.len(),
            1,
            "{contradictions} {not_held} {duplicated}"
        );
    }
}

#[test]
fn a_node_added_that_the_profile_holds_is_held_twice() {
    let held = |nodes: &[(&str, &str)]| {
        let nodes: Vec<(&str, Value)> = nodes
            .iter()
            .map(|(kind, name)| (*kind, json!({ "name": name })))
            .collect();
        duplicates(&canned_outcome(&[], &[], &nodes))
    };
    assert_eq!(
        held(&[("person", "Ines Haugen"), ("person", " ines haugen ")]).len(),
        1
    );
    assert!(held(&[("person", "Ines Haugen"), ("person", "Jonas Reyes")]).is_empty());
    assert!(held(&[("person", "Helix"), ("partner", "Helix")]).is_empty());
}

fn persona_case(name: &str, expect: &Value) -> Case {
    serde_json::from_value(json!({
        "name": name,
        "persona": "learner",
        "profile": [],
        "record": { "user_says": "x" },
        "expect": expect,
    }))
    .expect("a case")
}

fn judged(outcome: Outcome) -> Judged {
    Judged {
        outcome,
        contradicting: Vec::new(),
        not_held: Vec::new(),
        duplicated: Vec::new(),
        retried: false,
        drops: Vec::new(),
    }
}

#[test]
fn a_completed_plan_feeds_every_held_node_counter_and_the_tallies() {
    let case = persona_case("added", &json!({ "person": "add" }));
    let mut result = judged(canned_outcome(
        &[("person", Decision::Add)],
        &[("person", 1)],
        &[],
    ));
    result.contradicting = vec!["a".to_owned()];
    result.not_held = vec!["b".to_owned(), "c".to_owned()];
    result.duplicated = vec!["d".to_owned()];
    let mut run = Run::default();
    record(&mut run, &case, &result);
    assert_eq!(
        (run.contradictions, run.not_held, run.duplicated),
        (1, 2, 1)
    );
    assert!(run.report.contains("CONTRADICTION added: a"));
    assert!(run.report.contains("DUPLICATE added: d"));
    assert_eq!(run.personas["learner"].right, 1);
    assert_eq!(run.kinds["person"].decided, 1);
}

#[test]
fn a_dropped_record_is_a_miss_and_no_held_node_failure() {
    let case = persona_case("dropped", &json!({ "person": "add" }));
    let mut outcome = canned_outcome(&[], &[], &[]);
    outcome.dropped = true;
    let mut result = judged(outcome);
    result.contradicting = vec!["a".to_owned()];
    result.not_held = vec!["b".to_owned()];
    result.duplicated = vec!["d".to_owned()];
    result.retried = true;
    result.drops = vec![
        "planner token_cap".to_owned(),
        "planner token_cap".to_owned(),
    ];
    let mut run = Run::default();
    record(&mut run, &case, &result);
    assert_eq!(
        (run.contradictions, run.not_held, run.duplicated),
        (0, 0, 0)
    );
    assert!(run.report.contains("MISS dropped: dropped"));
    assert!(
        run.report
            .contains("DROP dropped call 2: planner token_cap")
    );
    assert_eq!(run.retries["learner"], 1);
    assert!(run.unobserved.is_empty());
    assert_eq!(run.personas["learner"].expected, 1);
}

#[test]
fn only_a_dropped_case_that_expects_nothing_is_unobserved() {
    let mut outcome = canned_outcome(&[], &[], &[]);
    outcome.dropped = true;
    let mut run = Run::default();
    record(
        &mut run,
        &persona_case("nothing", &json!({})),
        &judged(outcome),
    );
    assert_eq!(run.unobserved, ["nothing"]);
    assert!(run.retries.is_empty());
}

#[test]
fn a_case_decided_and_held_as_expected_scores_right() {
    let case = persona_case("right", &json!({ "person": "add" }));
    let result = judged(canned_outcome(
        &[("person", Decision::Add)],
        &[("person", 1)],
        &[],
    ));
    let mut run = Run::default();
    record(&mut run, &case, &result);
    assert_eq!(run.right, 1);
    assert!(!run.report.contains("MISS"));
}

#[test]
fn a_wrong_decision_or_a_missing_held_node_is_a_miss() {
    let case = persona_case("wrong", &json!({ "person": "add" }));
    let wrong = judged(canned_outcome(
        &[("person", Decision::Remove)],
        &[("person", 1)],
        &[],
    ));
    let mut run = Run::default();
    record(&mut run, &case, &wrong);
    assert_eq!(run.right, 0);
    assert!(
        run.report
            .contains("MISS wrong: expected add person, decided remove person")
    );

    let mut lacking = judged(canned_outcome(
        &[("person", Decision::Add)],
        &[("person", 1)],
        &[],
    ));
    lacking.not_held = vec!["person: {\"name\":\"X\"} is not held (held: nothing)".to_owned()];
    let mut run = Run::default();
    record(&mut run, &case, &lacking);
    assert_eq!(run.right, 0);
    assert!(run.report.contains("MISS wrong: person:"));
}

fn held_names(outcome: &Outcome) -> Vec<(String, String)> {
    outcome
        .held
        .iter()
        .map(|(kind, value)| {
            (
                kind.clone(),
                value["name"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_held_nodes_are_the_profile_facts_a_plan_leaves_plus_what_it_adds() {
    let (profile, keys) = canned_profile(&[("project", "Tiny Lisp"), ("partner", "Helix Systems")]);
    let none = outcome(&profile, None);
    assert!(none.dropped);
    assert_eq!(
        held_names(&none),
        [
            ("project".to_owned(), "Tiny Lisp".to_owned()),
            ("partner".to_owned(), "Helix Systems".to_owned())
        ]
    );

    let remove = planned(&[(
        "project".to_owned(),
        Change::RemoveEntity {
            entity: keys[0].clone(),
        },
    )]);
    assert_eq!(
        held_names(&outcome(&profile, Some(&remove))),
        [("partner".to_owned(), "Helix Systems".to_owned())]
    );

    let replace = planned(&[(
        "partner".to_owned(),
        Change::ReplaceEntity {
            old: keys[1].clone(),
            key: keys[1].clone(),
            owner: None,
            properties: vec![construct::domain::plan::Property::new(
                "partner",
                json!({ "name": "Helix Systems", "status": "signed" }),
            )],
        },
    )]);
    let replaced = outcome(&profile, Some(&replace));
    assert_eq!(replaced.held.len(), 2);
    assert!(
        replaced
            .held
            .iter()
            .any(|(kind, value)| kind == "partner" && value["status"] == "signed")
    );
    assert!(
        !replaced
            .held
            .iter()
            .any(|(kind, value)| kind == "partner" && value.get("status").is_none())
    );

    let added = outcome(&profile, Some(&planned(&[add("person", "Ines Haugen")])));
    assert_eq!(added.held.len(), 3);
}

#[test]
fn missing_and_duplicates_read_the_held_nodes_of_a_real_outcome() {
    let (profile, _) = canned_profile(&[("person", "Ines Haugen")]);
    let plan = planned(&[add("person", " ines haugen "), add("project", "Tiny Lisp")]);
    let result = outcome(&profile, Some(&plan));
    let case: Case = serde_json::from_value(json!({
        "name": "held",
        "profile": [],
        "record": { "user_says": "x" },
        "expect": {},
        "holds": [
            { "property": "project", "value": { "name": "Tiny Lisp" } },
            { "property": "project", "value": { "name": "Nobody" } },
        ],
    }))
    .expect("a case");
    let lacking = missing(&case, &result);
    assert_eq!(lacking.len(), 1);
    assert!(lacking[0].contains("Nobody") && lacking[0].contains("Tiny Lisp"));
    assert_eq!(duplicates(&result).len(), 1);
}

fn key_of(node: &(String, Change)) -> NodeKey {
    match &node.1 {
        Change::AddEntity { key, .. } => key.clone(),
        _ => unreachable!("an added node"),
    }
}

fn link(kind: &str, from: &NodeKey, to: &NodeKey) -> (String, Change) {
    (
        kind.to_owned(),
        Change::AddLink {
            kind: kind.to_owned(),
            from: from.clone(),
            to: to.clone(),
            properties: Vec::new(),
        },
    )
}

/// Gives every step of the plan `confidence`.
fn confident(mut plan: Plan, confidence: f32) -> Plan {
    for step in &mut plan.steps {
        step.confidence = Some(confidence);
    }
    plan
}

/// The case a request to the person makes: the commitment is owned by `me` and is to the asker.
fn request_case() -> Case {
    serde_json::from_value(json!({
        "name": "request",
        "profile": [{ "property": "me", "value": { "name": "Dana" } }],
        "record": { "user_says": "x" },
        "expect": { "person": "add", "commitment": "add" },
        "links": [
            {
                "kind": "owner",
                "from": { "property": "commitment" },
                "to": { "property": "me", "name": "dana" }
            },
            {
                "kind": "counterpart",
                "from": { "property": "commitment" },
                "to": { "property": "person", "name": "Priya Shah" }
            }
        ],
    }))
    .expect("a case")
}

enum Owner {
    Me,
    Asker,
    Nobody,
    /// A `counterpart` link to `me`, where the case expects an `owner` link.
    CounterpartMe,
    /// The `owner` link to `me` on a second commitment, not the one the `counterpart` link is on.
    OtherCommitment,
}

/// What the planner made of the request: the person `asker` and the commitment, a `counterpart` link to the asker,
/// and an `owner` link to `owner`.
fn request_outcome(owner: &Owner, asker: &str) -> Outcome {
    let (profile, keys) = canned_profile(&[("me", "Dana")]);
    let asker = add("person", asker);
    let commitment = add("commitment", "send the draft");
    let mut changes = vec![
        link("counterpart", &key_of(&commitment), &key_of(&asker)),
        asker.clone(),
        commitment.clone(),
    ];
    match owner {
        Owner::Me => changes.push(link("owner", &key_of(&commitment), &keys[0])),
        Owner::Asker => changes.push(link("owner", &key_of(&commitment), &key_of(&asker))),
        Owner::Nobody => {}
        Owner::CounterpartMe => {
            changes.push(link("counterpart", &key_of(&commitment), &keys[0]));
        }
        Owner::OtherCommitment => {
            let other = add("commitment", "book the room");
            changes.push(link("owner", &key_of(&other), &keys[0]));
            changes.push(other);
        }
    }
    outcome(&profile, Some(&confident(planned(&changes), 0.7)))
}

const ASKER: &str = "Priya Shah";

#[test]
fn a_plan_with_the_expected_links_is_right() {
    let case = request_case();
    let result = judged(request_outcome(&Owner::Me, ASKER));
    assert_eq!(miss(&case, &result), None);
}

#[test]
fn a_plan_with_an_owner_link_to_someone_else_misses_and_names_the_link() {
    let case = request_case();
    let result = judged(request_outcome(&Owner::Asker, ASKER));
    let mut run = Run::default();
    record(&mut run, &case, &result);
    assert_eq!(run.right, 0);
    assert_eq!(
        run.report,
        "MISS request: link owner from commitment to me dana is not held\n"
    );
}

#[test]
fn a_plan_with_no_owner_link_or_one_of_another_kind_misses() {
    let case = request_case();
    for owner in [Owner::Nobody, Owner::CounterpartMe] {
        let result = judged(request_outcome(&owner, ASKER));
        assert_eq!(
            miss(&case, &result).as_deref(),
            Some("link owner from commitment to me dana is not held")
        );
    }
}

#[test]
fn a_counterpart_link_to_another_person_misses() {
    let case = request_case();
    let result = judged(request_outcome(&Owner::Me, "Tom Berg"));
    assert_eq!(
        miss(&case, &result).as_deref(),
        Some("link counterpart from commitment to person Priya Shah is not held")
    );
}

#[test]
fn links_on_two_commitments_do_not_make_the_one_the_case_expects() {
    let case = request_case();
    let result = judged(request_outcome(&Owner::OtherCommitment, ASKER));
    assert_eq!(
        miss(&case, &result).as_deref(),
        Some("link owner from commitment to me dana is not held")
    );
}

#[test]
fn a_stated_name_does_not_fit_a_node_without_one() {
    let case: Case = serde_json::from_value(json!({
        "name": "named",
        "profile": [],
        "record": { "user_says": "x" },
        "links": [{
            "kind": "owner",
            "from": { "property": "commitment" },
            "to": { "property": "person", "name": "Priya Shah" }
        }],
    }))
    .expect("a case");
    let (profile, _) = canned_profile(&[]);
    let nameless = (
        "person".to_owned(),
        Change::AddEntity {
            key: NodeKey(format!("construct:{TENANT}:{}", Uuid::new_v4())),
            owner: None,
            properties: vec![construct::domain::plan::Property::new(
                "person",
                json!({ "role": "manager" }),
            )],
        },
    );
    let commitment = add("commitment", "book the room");
    let plan = planned(&[
        link("owner", &key_of(&commitment), &key_of(&nameless)),
        nameless,
        commitment,
    ]);
    assert_eq!(
        missing_links(&case, &outcome(&profile, Some(&plan))).len(),
        1
    );
}

#[test]
fn a_link_the_profile_holds_is_held_until_the_plan_removes_it_or_an_end() {
    let (mut profile, keys) = canned_profile(&[("me", "Dana"), ("project", "Tiny Lisp")]);
    profile.links.push(construct::domain::profile::Link {
        kind: "works_on".to_owned(),
        from: keys[0].clone(),
        to: keys[1].clone(),
        fields: json!({}),
    });
    let case: Case = serde_json::from_value(json!({
        "name": "held link",
        "profile": [],
        "record": { "user_says": "x" },
        "links": [{
            "kind": "works_on",
            "from": { "property": "me", "name": "Dana" },
            "to": { "property": "project", "name": "Tiny Lisp" }
        }],
    }))
    .expect("a case");
    assert!(missing_links(&case, &outcome(&profile, None)).is_empty());
    let unlinked = planned(&[(
        "works_on".to_owned(),
        Change::RemoveLink {
            kind: "works_on".to_owned(),
            from: keys[0].clone(),
            to: keys[1].clone(),
        },
    )]);
    let removed = planned(&[(
        "project".to_owned(),
        Change::RemoveEntity {
            entity: keys[1].clone(),
        },
    )]);
    let retired_from = planned(&[(
        "me".to_owned(),
        Change::RemoveEntity {
            entity: keys[0].clone(),
        },
    )]);
    let replaced = |kept: &NodeKey| {
        planned(&[(
            "project".to_owned(),
            Change::ReplaceEntity {
                old: keys[1].clone(),
                key: kept.clone(),
                owner: None,
                properties: vec![construct::domain::plan::Property::new(
                    "project",
                    json!({ "name": "Tiny Lisp", "status": "finished" }),
                )],
            },
        )])
    };
    let moved = replaced(&NodeKey(format!("construct:{TENANT}:{}", Uuid::new_v4())));
    for plan in [unlinked, removed, retired_from, moved] {
        assert_eq!(
            missing_links(&case, &outcome(&profile, Some(&plan))).len(),
            1
        );
    }
    let in_place = replaced(&keys[1]);
    assert!(missing_links(&case, &outcome(&profile, Some(&in_place))).is_empty());
}

fn person_at(confidence: Option<f32>) -> Outcome {
    let (profile, _) = canned_profile(&[]);
    let mut plan = planned(&[add("person", "Ines Haugen")]);
    plan.steps[0].confidence = confidence;
    outcome(&profile, Some(&plan))
}

#[test]
fn a_step_under_the_confidence_floor_misses_and_the_report_names_it() {
    let case = canned_case(&json!({ "person": "add" }), &json!([]));
    let mut run = Run::default();
    record(&mut run, &case, &judged(person_at(Some(0.5))));
    assert_eq!(run.right, 0);
    assert_eq!(
        run.report,
        "MISS canned: add person at 0.5 is under the confidence floor 0.6\n"
    );
}

#[test]
fn a_step_at_the_confidence_floor_is_not_a_miss() {
    let case = canned_case(&json!({ "person": "add" }), &json!([]));
    let floor = AdmissionConfig::default().confidence_floor;
    assert_eq!(miss(&case, &judged(person_at(Some(floor)))), None);
}

#[test]
fn a_step_with_no_confidence_or_one_that_is_not_a_number_misses_as_in_admission() {
    let case = canned_case(&json!({ "person": "add" }), &json!([]));
    for confidence in [None, Some(f32::NAN)] {
        assert!(
            miss(&case, &judged(person_at(confidence))).is_some(),
            "{confidence:?}"
        );
    }
}
