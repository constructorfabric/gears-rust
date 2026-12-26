#![expect(clippy::unwrap_used, reason = "a test fails if a value is missing")]
//! What holds for every schema and every document.

use proptest::prelude::*;
use serde_json::{Map, Value, json};
use toolkit_data_classification::{DataClass, KEYWORD, SchemaClassification, lint_schema};

const NAMES: [&str; 4] = ["a", "b", "c", "a/b~c"];

/// A mark, also one that cannot be understood.
fn mark() -> impl Strategy<Value = Option<Value>> {
    prop_oneof![
        3 => Just(None),
        1 => Just(Some(json!("public"))),
        2 => Just(Some(json!("pii"))),
        2 => Just(Some(json!("secret"))),
        1 => Just(Some(json!("PII"))),
        1 => Just(Some(json!({ "class": "opaque", "pii": ["/a", "/b/0"] }))),
    ]
}

fn with_mark(mut schema: Map<String, Value>, mark: Option<Value>) -> Value {
    schema.extend(mark.map(|mark| (KEYWORD.to_owned(), mark)));
    Value::Object(schema)
}

fn schema() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(json!(true)),
        Just(json!(false)),
        Just(json!("pii")),
        ("string|integer|object|array", mark()).prop_map(|(name, mark)| {
            with_mark(Map::from_iter([("type".to_owned(), json!(name))]), mark)
        }),
    ];
    leaf.prop_recursive(4, 32, 4, |inner| {
        let properties =
            prop::collection::btree_map(prop::sample::select(&NAMES), inner.clone(), 0..4);
        prop_oneof![
            (properties, prop::option::of(inner.clone()), mark()).prop_map(
                |(properties, additional, mark)| {
                    let mut schema = Map::new();
                    schema.insert("properties".to_owned(), json!(properties));
                    schema.extend(additional.map(|s| ("additionalProperties".to_owned(), s)));
                    with_mark(schema, mark)
                }
            ),
            (
                prop::collection::vec(inner.clone(), 0..3),
                inner.clone(),
                mark()
            )
                .prop_map(|(tuple, rest, mark)| {
                    let schema = json!({ "prefixItems": tuple, "items": rest });
                    with_mark(schema.as_object().unwrap().clone(), mark)
                }),
            (
                "anyOf|oneOf|allOf",
                prop::collection::vec(inner.clone(), 1..3)
            )
                .prop_map(|(keyword, branches)| json!({ keyword: branches })),
            (inner.clone(), inner.clone(), inner).prop_map(|(condition, then, otherwise)| {
                json!({ "if": condition, "then": then, "else": otherwise })
            }),
        ]
    })
}

fn document() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i8>().prop_map(Value::from),
        "[a-z]{0,3}".prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 32, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::btree_map(prop::sample::select(&NAMES), inner, 0..4)
                .prop_map(|map| json!(map)),
        ]
    })
}

/// Whether `path` or something around it is in `hidden`.
fn is_covered(path: &str, hidden: &[String]) -> bool {
    hidden.iter().any(|around| {
        path.strip_prefix(around.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

proptest! {
    #[test]
    fn a_reader_who_may_see_less_sees_less(schema in schema(), document in document()) {
        let classification = SchemaClassification::new(schema.clone());
        let redact = |visible, mut value: Value| {
            let hidden = classification.redact("", &mut value, visible, &Value::Null).unwrap();
            (value, hidden)
        };

        let (for_public, hidden_for_public) = redact(DataClass::Public, document.clone());
        let (for_pii, hidden_for_pii) = redact(DataClass::Pii, document.clone());
        let (for_secret, hidden_for_secret) = redact(DataClass::Secret, document.clone());

        // A reader of secrets sees everything.
        prop_assert_eq!(&for_secret, &document);
        prop_assert!(hidden_for_secret.is_empty(), "{hidden_for_secret:?}");
        for path in &hidden_for_pii {
            prop_assert!(is_covered(path, &hidden_for_public), "{path} in {hidden_for_public:?}");
        }
        // Every path leads to a hidden value, and nothing else has changed.
        let mut expected = document;
        for path in &hidden_for_public {
            // A path can lead into a part that is hidden as a whole. It comes later.
            if let Some(value) = expected.pointer_mut(path) {
                *value = Value::Null;
            } else {
                let is_inside = hidden_for_public
                    .iter()
                    .any(|around| around != path && is_covered(path, std::slice::from_ref(around)));
                prop_assert!(is_inside, "nothing is at the path");
            }
        }
        prop_assert_eq!(&for_public, &expected);
        // Nothing more is hidden in what a reader has got already.
        prop_assert_eq!(redact(DataClass::Public, for_public.clone()).0, for_public);
        prop_assert_eq!(redact(DataClass::Pii, for_pii.clone()).0, for_pii);
        // They read every schema without a panic.
        drop(classification.inspect(""));
        drop(lint_schema(&schema));
    }
}
