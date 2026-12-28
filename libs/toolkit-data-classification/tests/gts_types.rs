#![expect(clippy::unwrap_used, reason = "a test fails if a value is missing")]
//! Marks on GTS types, resolved by GTS itself.

use gts::store::GtsStore;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toolkit_data_classification::{
    DataClass, Exposed, IssueKind, KEYWORD, Pii, PiiString, SchemaClassification, Secret,
    SecretString, classify, lint_schema,
};
use toolkit_gts::{GtsInstanceId, GtsSchema, gts_type_schema_template};

#[gts_type_schema_template(
    dir_path = "schemas",
    type_id = gts_id!("test.cf.classify.event.v1~"),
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
    #[schemars(transform = classify::pii)]
    pub id: Option<String>,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = EnvelopeV1,
    type_id = gts_id!("test.cf.classify.event.v1~test.cf.classify.audit.v1~"),
    description = "Common fields",
    properties = "actor,on_behalf_of,label,payload",
    gts_abstract = true
)]
pub struct CommonV1<P> {
    pub actor: Actor,
    pub on_behalf_of: Option<Actor>,
    pub label: Option<String>,
    pub payload: P,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Recipient {
    #[schemars(transform = classify::pii)]
    pub email: String,
    pub role: String,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = CommonV1,
    type_id = gts_id!(
        "test.cf.classify.event.v1~test.cf.classify.audit.v1~test.cf.classify.sent.v1~"
    ),
    description = "A message was sent",
    properties = "template,owner,recipients,response",
    overrides(CommonV1 = {
        #[schemars(transform = classify::pii)]
        label: Option<String>,
    })
)]
pub struct SentV1 {
    pub template: String,
    #[schemars(transform = classify::pii)]
    pub owner: Recipient,
    pub recipients: Vec<Recipient>,
    #[schemars(transform = classify::opaque(&["/user/email", "/client_ip"]))]
    pub response: Value,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = CommonV1,
    type_id = gts_id!(
        "test.cf.classify.event.v1~test.cf.classify.audit.v1~test.cf.classify.invited.v1~"
    ),
    description = "Somebody was invited",
    properties = "team,email,phone,token,birth_year,contact,key"
)]
pub struct InvitedV1 {
    pub team: String,
    pub email: Exposed<PiiString>,
    pub phone: Option<Exposed<PiiString>>,
    pub token: Exposed<SecretString>,
    pub birth_year: Exposed<Pii<u16>>,
    pub contact: Option<Exposed<Pii<Actor>>>,
    pub key: Exposed<Secret<Vec<u8>>>,
}

/// Registers the types from the base to the last one, which GTS then resolves.
fn resolve<const N: usize>(documents: [&Value; N]) -> [Value; N] {
    let mut store = GtsStore::new();
    for document in documents {
        let id = document["$id"].as_str().unwrap();
        let id = id.strip_prefix("gts://").unwrap_or(id);
        store.register_schema(id, document).unwrap();
        store.validate_schema(id).unwrap();
    }
    documents.map(|document| store.resolve_schema_refs(document).unwrap())
}

fn sent_classification() -> SchemaClassification {
    let documents = [
        EnvelopeV1::<()>::gts_schema_with_refs(),
        CommonV1::<()>::gts_schema_with_refs(),
        SentV1::gts_schema_with_refs(),
    ];
    for document in &documents {
        assert_eq!(lint_schema(document), []);
    }
    let [_, _, sent] = resolve(documents.each_ref());
    SchemaClassification::new(sent)
}

fn sent_data() -> Value {
    json!({
        "actor": { "kind": "user", "id": "u-1" },
        "on_behalf_of": null,
        "label": "Maria",
        "payload": {
            "template": "welcome",
            "owner": { "email": "o@example.com", "role": "admin" },
            "recipients": [{ "email": "r@example.com", "role": "to" }],
            "response": { "status": 250, "client_ip": "10.0.0.1", "user": { "email": "r@example.com" } }
        }
    })
}

#[test]
fn a_type_can_check_which_fields_have_no_class() {
    let inspection = sent_classification().inspect("/data");

    assert_eq!(inspection.issues, []);
    assert_eq!(inspection.strictest, DataClass::Pii);
    assert_eq!(
        inspection.unclassified,
        [
            "/actor/kind",
            "/on_behalf_of/kind",
            "/payload/recipients/*/role",
            "/payload/template",
        ]
    );
}

#[test]
fn personal_data_of_every_level_is_hidden() {
    let mut data = sent_data();

    let hidden = sent_classification()
        .redact("/data", &mut data, DataClass::Public, &Value::Null)
        .unwrap();

    assert_eq!(
        data,
        json!({
            "actor": { "kind": "user", "id": null },
            "on_behalf_of": null,
            // The second level has no class for it, the third level says `pii`
            "label": null,
            "payload": {
                "template": "welcome",
                "owner": null,
                "recipients": [{ "email": null, "role": "to" }],
                "response": { "status": 250, "client_ip": null, "user": { "email": null } }
            }
        })
    );
    assert_eq!(
        hidden,
        [
            "/actor/id",
            "/label",
            "/payload/owner",
            "/payload/recipients/0/email",
            "/payload/response/client_ip",
            "/payload/response/user/email",
        ]
    );
}

#[test]
fn a_reader_of_personal_data_sees_everything() {
    let mut data = sent_data();

    let hidden = sent_classification()
        .redact("/data", &mut data, DataClass::Pii, &Value::Null)
        .unwrap();

    assert_eq!(data, sent_data());
    assert_eq!(hidden, [""; 0]);
}

#[test]
fn a_type_that_is_not_resolved_shows_nothing() {
    let unresolved = SchemaClassification::new(SentV1::gts_schema_with_refs());
    let mut data = sent_data();

    unresolved
        .redact("/data", &mut data, DataClass::Pii, &Value::Null)
        .unwrap();

    assert_eq!(data, Value::Null);
    assert!(
        unresolved
            .inspect("/data")
            .issues
            .iter()
            .any(|issue| matches!(issue.kind, IssueKind::UnresolvedRef(_)))
    );
}

/// `/data/label` of a base type and of a type derived from it, as a reader who
/// may only see public data gets it.
fn shown_labels(label: &Value, derived_data: &Value, derived_type_class: &Value) -> [Value; 2] {
    let base_id = toolkit_gts::gts_id!("test.cf.classify.base.v1~");
    let derived_id = toolkit_gts::gts_id!("test.cf.classify.base.v1~test.cf.classify.derived.v1~");
    let base = json!({
        "$id": format!("gts://{base_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": { "data": { "type": "object", "properties": { "label": label } } }
    });
    let mut derived = json!({
        "$id": format!("gts://{derived_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "allOf": [
            { "$ref": format!("gts://{base_id}") },
            { "type": "object", "properties": { "data": derived_data } }
        ]
    });
    if !derived_type_class.is_null() {
        derived[KEYWORD] = derived_type_class.clone();
    }
    resolve([&base, &derived]).map(|schema| {
        let mut data = json!({ "label": "x" });
        SchemaClassification::new(schema)
            .redact("/data", &mut data, DataClass::Public, &Value::Null)
            .unwrap();
        data.get("label").cloned().unwrap_or_default()
    })
}

/// The places where a derived type can state a class that touches `label`.
fn derived_with(class: &str) -> [(Value, Value); 3] {
    let object = |properties: Value| json!({ "type": "object", "properties": properties });
    let mut marked_object = object(json!({}));
    marked_object[KEYWORD] = json!(class);
    [
        (
            object(json!({ "label": { "type": "string", KEYWORD: class } })),
            Value::Null,
        ),
        (marked_object, Value::Null),
        (object(json!({})), json!(class)),
    ]
}

#[test]
fn a_derived_type_cannot_make_a_field_of_its_base_type_visible() {
    let label = json!({ "type": "string", KEYWORD: "pii" });

    for (data, type_class) in derived_with("public") {
        assert_eq!(
            shown_labels(&label, &data, &type_class),
            [Value::Null, Value::Null]
        );
    }
}

#[test]
fn a_derived_type_can_hide_a_field_of_its_base_type_only_for_itself() {
    for label in [
        json!({ "type": "string" }),
        json!({ "type": "string", KEYWORD: "public" }),
    ] {
        for (data, type_class) in derived_with("pii") {
            assert_eq!(
                shown_labels(&label, &data, &type_class),
                [json!("x"), Value::Null]
            );
        }
    }
}

#[test]
fn the_string_types_are_valid_in_a_gts_type() {
    let documents = [
        EnvelopeV1::<()>::gts_schema_with_refs(),
        CommonV1::<()>::gts_schema_with_refs(),
        InvitedV1::gts_schema_with_refs(),
    ];
    assert_eq!(lint_schema(&documents[2]), []);
    // `resolve` also validates each type.
    let [_, _, resolved] = resolve(documents.each_ref());
    let classification = SchemaClassification::new(resolved);

    let inspection = classification.inspect("/data/payload");
    assert_eq!(inspection.issues, []);
    assert_eq!(inspection.unclassified, ["/team"]);
    assert_eq!(inspection.strictest, DataClass::Secret);

    // A classified field of an event must be exposed: a plain one does not compile.
    // So every value is in the event, and the consumer hides it with the schema.
    let event = EnvelopeV1 {
        id: GtsInstanceId::new("test.cf.classify.event.v1~", "test.cf.classify._.one.v1"),
        data: CommonV1 {
            actor: Actor {
                kind: "user".to_owned(),
                id: None,
            },
            on_behalf_of: None,
            label: None,
            payload: InvitedV1 {
                team: "support".to_owned(),
                email: "maria@example.com".into(),
                phone: Some("+1".into()),
                token: "t-1".into(),
                birth_year: 1990.into(),
                contact: Some(
                    Actor {
                        kind: "user".to_owned(),
                        id: Some("u-1".to_owned()),
                    }
                    .into(),
                ),
                key: vec![1].into(),
            },
        },
    };
    let mut payload = serde_json::to_value(event).unwrap()["data"]["payload"].take();
    assert_eq!(
        payload,
        json!({
            "team": "support",
            "email": "maria@example.com",
            "phone": "+1",
            "token": "t-1",
            "birth_year": 1990,
            "contact": { "kind": "user", "id": "u-1" },
            "key": [1]
        })
    );
    classification
        .redact(
            "/data/payload",
            &mut payload,
            DataClass::Public,
            &Value::Null,
        )
        .unwrap();
    assert_eq!(
        payload,
        json!({
            "team": "support", "email": null, "phone": null, "token": null,
            "birth_year": null, "contact": null, "key": null
        })
    );
}
