#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Data classes (`x-cf-data-classification`) of types that the real registry stores and
//! resolves: `toolkit-data-classification` reads them from `resolved_schema`, as a gear
//! does. The registry itself does not know the keyword.

use gts::store::GtsStore;
use gts::{GtsId, GtsInstanceId, GtsTypeId};
use schemars::JsonSchema;
use secrecy::SecretString as Token;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_data_classification::{
    DataClass, Exposed, IssueKind, IssueLocation, KEYWORD, Pii, PiiString, SchemaClassification,
    Secret, SecretString, classify, lint_schema,
};
use toolkit_gts::{GtsSchema, gts_id, gts_type_schema_template};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry::domain::local_client::LocalClient;
use types_registry_sdk::{
    EntityField, FieldSelection, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
    PlatformTypesRegistryApiRestClient, Projection, Publication, PublisherContext, ReadOptions,
    TypeSchema, TypesRegistryApiExt, TypesRegistryApiRestClient,
};
use uuid::Uuid;

use crate::common::platform_server::{INTERNAL_TOKEN, PlatformServer, TENANT_BEARER, serve};

const PERSONAL_PARTS: &[&str] = &["/user/email", "/client_ip"];

#[gts_type_schema_template(
    dir_path = "schemas",
    type_id = gts_id!("cf.core.classify.event.v1~"),
    description = "Envelope",
    properties = "id,data",
    base = true,
    gts_abstract = true
)]
pub struct EnvelopeV1<P> {
    pub id: GtsInstanceId,
    pub data: P,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Actor {
    pub kind: String,
    pub email: Exposed<PiiString>,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = EnvelopeV1,
    type_id = gts_id!("cf.core.classify.event.v1~cf.core.classify.audit.v1~"),
    description = "Common fields",
    properties = "actor,label,payload",
    gts_abstract = true
)]
pub struct AuditV1<P> {
    pub actor: Actor,
    pub label: String,
    pub payload: P,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = AuditV1,
    type_id = gts_id!(
        "cf.core.classify.event.v1~cf.core.classify.audit.v1~cf.core.classify.sent.v1~"
    ),
    description = "A message was sent",
    properties = "template,recipient,phone,birth_year,token,key,response",
    // Here the label is the name of a person.
    overrides(AuditV1 = {
        label: PiiString,
    })
)]
pub struct SentV1 {
    pub template: String,
    pub recipient: Exposed<PiiString>,
    pub phone: Option<PiiString>,
    pub birth_year: Exposed<Pii<u16>>,
    pub token: SecretString,
    pub key: Secret<Vec<u8>>,
    #[schemars(transform = classify::opaque(PERSONAL_PARTS))]
    pub response: Value,
}

fn chain() -> [Value; 3] {
    [
        EnvelopeV1::<()>::gts_schema_with_refs(),
        AuditV1::<()>::gts_schema_with_refs(),
        SentV1::gts_schema_with_refs(),
    ]
}

/// The event as its owner writes it. The types that are not `Exposed` hide themselves.
fn sent_event() -> Value {
    let event = EnvelopeV1 {
        id: GtsInstanceId::new("cf.core.classify.event.v1~", "cf.core.classify._.one.v1"),
        data: AuditV1 {
            actor: Actor {
                kind: "user".to_owned(),
                email: "admin@example.com".into(),
            },
            label: "Maria Keller".to_owned(),
            payload: SentV1 {
                template: "welcome".to_owned(),
                recipient: "maria@example.com".into(),
                phone: Some("+49 30 1".into()),
                birth_year: 1990.into(),
                token: "t-1".into(),
                key: vec![1].into(),
                response: json!({
                    "status": 250,
                    "client_ip": "10.0.0.1",
                    "user": { "email": "maria@example.com" }
                }),
            },
        },
    };
    let mut event = serde_json::to_value(event).unwrap();
    event["id"] = json!(gts_id!(
        "cf.core.classify.event.v1~cf.core.classify.audit.v1~cf.core.classify.sent.v1~cf.core.classify.one.v1"
    ));
    event
}

fn platform() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn rest_client(server: &PlatformServer) -> PlatformTypesRegistryApiRestClient {
    let token = InternalTokenProvider::new(|| {
        CredentialState::Available(Token::from(INTERNAL_TOKEN.to_owned()))
    });
    let config = ClientConfig::new(server.base_url.clone()).with_internal_token_provider(token);
    PlatformTypesRegistryApiRestClient::new(config).unwrap()
}

/// The identifier of a document: `$id` of a type, `id` of an instance.
fn id_of(document: &Value) -> GtsId {
    let id = document["$id"].as_str().map_or_else(
        || document["id"].as_str().unwrap(),
        |id| &id["gts://".len()..],
    );
    GtsId::try_new(id).unwrap()
}

/// Publishes the documents as a gear does at its start, or as a new release of it.
async fn publish(server: &PlatformServer, documents: &[Value]) {
    let documents: Vec<_> = documents.iter().map(|d| (id_of(d), d.clone())).collect();
    let publisher = PublisherContext {
        name: "classification-test".to_owned(),
        version: "1.0.0".parse().unwrap(),
    };
    Publication::new(
        &rest_client(server) as &dyn PlatformTypesRegistryApi,
        publisher,
        documents,
    )
    .publish(&CancellationToken::new())
    .await
    .unwrap();
}

/// The default projection of a read has no documents.
fn with_documents() -> ReadOptions {
    ReadOptions {
        projection: Projection::Select(FieldSelection::with(&[
            EntityField::Content,
            EntityField::ResolvedSchema,
        ])),
        ..ReadOptions::default()
    }
}

async fn read(server: &PlatformServer, document: &Value) -> TypeSchema {
    let id = GtsTypeId::try_new(id_of(document).as_ref()).unwrap();
    rest_client(server)
        .get_type_schema(&platform(), &id, with_documents())
        .await
        .unwrap()
}

async fn classification(server: &PlatformServer, document: &Value) -> SchemaClassification {
    SchemaClassification::new(read(server, document).await.resolved_schema.unwrap())
}

/// What a reader who may see `visible` gets.
fn shown(classification: &SchemaClassification, value: &Value, visible: DataClass) -> Value {
    let mut value = value.clone();
    classification
        .redact("", &mut value, visible, &Value::Null)
        .unwrap();
    value
}

#[tokio::test]
async fn the_classes_of_every_level_reach_a_reader_of_the_registry() {
    let server = serve().await;
    let documents = chain();
    for document in &documents {
        assert_eq!(lint_schema(document), []);
    }
    publish(&server, &documents).await;

    let sent = read(&server, &documents[2]).await;
    assert_eq!(sent.content.as_ref(), Some(&documents[2]));
    let classification = SchemaClassification::new(sent.resolved_schema.unwrap());

    let inspection = classification.inspect("");
    assert_eq!(inspection.issues, []);
    assert_eq!(inspection.strictest, DataClass::Secret);
    assert_eq!(
        inspection.unclassified,
        ["/data/actor/kind", "/data/payload/template", "/id"]
    );

    let event = sent_event();
    let id = &event["id"];
    assert_eq!(
        shown(&classification, &event, DataClass::Public),
        json!({
            "id": id,
            "data": {
                "actor": { "kind": "user", "email": null },
                "label": null,
                "payload": {
                    "template": "welcome",
                    "recipient": null,
                    "phone": null,
                    "birth_year": null,
                    "token": null,
                    "key": null,
                    "response": { "status": 250, "client_ip": null, "user": { "email": null } }
                }
            }
        })
    );
    assert_eq!(
        shown(&classification, &event, DataClass::Pii),
        json!({
            "id": id,
            "data": {
                "actor": { "kind": "user", "email": "admin@example.com" },
                "label": "Maria Keller",
                "payload": {
                    "template": "welcome",
                    "recipient": "maria@example.com",
                    // Not `Exposed`, so the value was never in the event.
                    "phone": "[REDACTED]",
                    "birth_year": 1990,
                    "token": null,
                    "key": null,
                    "response": event["data"]["payload"]["response"]
                }
            }
        })
    );
}

/// A gear in the same process, a gear in another one, and a tenant read the same classes.
#[tokio::test]
async fn every_client_of_the_registry_returns_the_same_classes() {
    let server = serve().await;
    let documents = chain();
    publish(&server, &documents).await;
    let id = GtsTypeId::try_new(SentV1::TYPE_ID).unwrap();

    let over_rest = rest_client(&server)
        .get_type_schema(&platform(), &id, with_documents())
        .await
        .unwrap();
    let in_process = PlatformTypesRegistryApiExt::get_type_schema(
        &LocalClient::new(server.service.clone()),
        &platform(),
        &id,
        with_documents(),
    )
    .await
    .unwrap();
    let tenant = SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
        .bearer_token(TENANT_BEARER.to_owned())
        .build()
        .unwrap();
    let for_tenant = TypesRegistryApiRestClient::new(ClientConfig::new(server.base_url.clone()))
        .unwrap()
        .get_type_schema(&tenant, &id, with_documents())
        .await
        .unwrap();

    let expected = resolve_with_gts(&documents);
    for schema in [over_rest, in_process, for_tenant] {
        assert_eq!(schema.resolved_schema.as_ref(), Some(&expected));
    }
}

/// The last document, resolved by GTS without a registry.
fn resolve_with_gts(documents: &[Value]) -> Value {
    let mut store = GtsStore::new();
    for document in documents {
        store
            .register_schema(id_of(document).as_ref(), document)
            .unwrap();
    }
    store
        .resolve_schema_refs(documents.last().unwrap())
        .unwrap()
}

#[tokio::test]
async fn an_instance_of_a_classified_type_is_admitted_and_can_be_hidden() {
    let server = serve().await;
    let [envelope, audit, sent] = chain();
    let mut event = sent_event();
    // The type of `key` hides itself, and here the text `[REDACTED]` is not valid.
    event["data"]["payload"]["key"] = json!([1]);
    publish(&server, &[envelope, audit, sent.clone(), event.clone()]).await;

    let id = GtsInstanceId::try_new(id_of(&event).as_ref()).unwrap();
    let stored = rest_client(&server)
        .get_instance(&platform(), &id, with_documents())
        .await
        .unwrap();
    let content = stored.content.unwrap();
    assert_eq!(content, event);

    let classification = classification(&server, &sent).await;
    let visible = shown(&classification, &content, DataClass::Public).to_string();
    for value in ["admin@", "maria@", "Keller", "1990", "10.0.0.1", "REDACTED"] {
        assert!(!visible.contains(value), "{value} is in {visible}");
    }
}

/// `[REDACTED]` is a text. The registry refuses it where the schema wants a list, so an
/// owner who forgot `Exposed` finds out before the value is lost.
#[tokio::test]
async fn a_hidden_value_that_is_no_text_is_not_valid() {
    let server = serve().await;
    let documents = chain();
    publish(&server, &documents).await;

    let validator = read(&server, &documents[2])
        .await
        .compile_payload_validator()
        .unwrap();

    let mut event = sent_event();
    assert_eq!(event["data"]["payload"]["key"], "[REDACTED]");
    validator.validate(&event).unwrap_err();
    event["data"]["payload"]["key"] = json!([1]);
    validator.validate(&event).unwrap();
}

fn base(label: &Value) -> Value {
    json!({
        "$id": concat!("gts://", gts_id!("cf.core.classify.base.v1~")),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "required": ["label"],
        "properties": { "id": { "type": "string" }, "label": label }
    })
}

fn derived(properties: &Value) -> Value {
    json!({
        "$id": concat!("gts://", gts_id!("cf.core.classify.base.v1~cf.core.classify.derived.v1~")),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "allOf": [
            { "$ref": concat!("gts://", gts_id!("cf.core.classify.base.v1~")) },
            { "type": "object", "properties": properties }
        ]
    })
}

fn text(class: Option<&str>) -> Value {
    let mut schema = json!({ "type": "string" });
    if let Some(class) = class {
        schema[KEYWORD] = json!(class);
    }
    schema
}

/// The label of an event as a reader without rights gets it.
async fn label(server: &PlatformServer, document: &Value) -> Value {
    let classification = classification(server, document).await;
    shown(
        &classification,
        &json!({ "label": "Maria" }),
        DataClass::Public,
    )["label"]
        .take()
}

#[tokio::test]
async fn a_derived_type_can_hide_but_never_show_a_field_of_its_base_type() {
    for (in_base, in_derived, shown_in_base, shown_in_derived) in [
        (Some("pii"), Some("public"), Value::Null, Value::Null),
        (Some("pii"), None, Value::Null, Value::Null),
        (None, Some("pii"), json!("Maria"), Value::Null),
        (Some("public"), Some("secret"), json!("Maria"), Value::Null),
        (None, None, json!("Maria"), json!("Maria")),
    ] {
        let server = serve().await;
        let base = base(&text(in_base));
        let derived = derived(&json!({ "label": text(in_derived) }));
        publish(&server, &[base.clone(), derived.clone()]).await;

        let case = format!("{in_base:?} in the base type, {in_derived:?} in the derived type");
        assert_eq!(label(&server, &base).await, shown_in_base, "{case}");
        assert_eq!(label(&server, &derived).await, shown_in_derived, "{case}");
    }
}

/// A forgotten class is corrected with a new revision under the same identifier. The
/// registry resolves the derived types again, so the old data is hidden there too.
#[tokio::test]
async fn a_class_that_is_added_later_reaches_the_derived_types() {
    let server = serve().await;
    let derived = derived(&json!({ "note": { "type": "string" } }));
    publish(&server, &[base(&text(None)), derived.clone()]).await;
    assert_eq!(label(&server, &derived).await, json!("Maria"));

    let corrected = base(&text(Some("pii")));
    publish(&server, std::slice::from_ref(&corrected)).await;

    assert_eq!(label(&server, &corrected).await, Value::Null);
    assert_eq!(label(&server, &derived).await, Value::Null);
}

/// The registry does not know the keyword, so it does not refuse a revision that takes a
/// class away. The guide says that a review must find it.
#[tokio::test]
async fn the_registry_admits_a_revision_without_the_class() {
    let server = serve().await;
    publish(&server, &[base(&text(Some("pii")))]).await;

    let weaker = base(&text(None));
    publish(&server, std::slice::from_ref(&weaker)).await;

    assert_eq!(label(&server, &weaker).await, json!("Maria"));
}

/// The registry also admits a class with a mistake. The field is hidden, and both the
/// author's check and the reader's check report it.
#[tokio::test]
async fn a_class_with_a_mistake_is_admitted_but_hides_the_field() {
    let misspelled = json!({ "type": "string", "x-cf-data-clasification": "pii" });
    for (label_schema, expected) in [
        (
            text(Some("PII")),
            IssueKind::InvalidMark("\"PII\"".to_owned()),
        ),
        (
            misspelled,
            IssueKind::MisspelledKeyword("x-cf-data-clasification".to_owned()),
        ),
    ] {
        let server = serve().await;
        let document = base(&label_schema);
        publish(&server, std::slice::from_ref(&document)).await;

        let written = lint_schema(&document);
        assert_eq!(written.len(), 1);
        assert_eq!(
            written[0].location,
            IssueLocation::Schema("/properties/label".to_owned())
        );
        assert_eq!(written[0].kind, expected);

        let inspection = classification(&server, &document).await.inspect("");
        assert_eq!(inspection.issues.len(), 1);
        assert_eq!(
            inspection.issues[0].location,
            IssueLocation::Field("/label".to_owned())
        );
        assert_eq!(inspection.issues[0].kind, expected);
        assert_eq!(label(&server, &document).await, Value::Null);
    }
}
