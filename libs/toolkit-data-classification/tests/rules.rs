#![expect(clippy::unwrap_used, reason = "a test fails if a value is missing")]
#![expect(
    clippy::needless_pass_by_value,
    reason = "the helpers take `json!` literals"
)]
//! The rules, on small schemas.

use serde_json::{Value, json};
use toolkit_data_classification::{
    DataClass, Issue, IssueKind, IssueLocation, KEYWORD, PatternProblem, RedactError,
    SchemaClassification, lint_schema,
};

fn object(properties: Value) -> Value {
    json!({ "type": "object", "properties": properties })
}

fn field(class: impl Into<Value>) -> Value {
    json!({ "type": "string", KEYWORD: class.into() })
}

/// `value` as a reader who may only see public data gets it.
fn redacted(schema: Value, mut value: Value) -> Value {
    SchemaClassification::new(schema)
        .redact("", &mut value, DataClass::Public, &Value::Null)
        .unwrap();
    value
}

fn unclassified(schema: Value) -> Vec<String> {
    SchemaClassification::new(schema).inspect("").unclassified
}

fn issues(schema: Value) -> Vec<(String, IssueKind)> {
    into_pairs(SchemaClassification::new(schema).inspect("").issues)
}

fn into_pairs(issues: Vec<Issue>) -> Vec<(String, IssueKind)> {
    issues
        .into_iter()
        .map(|issue| (issue.location.as_str().to_owned(), issue.kind))
        .collect()
}

#[test]
fn a_field_without_a_class_is_public() {
    let schema = object(json!({ "a": field("public"), "b": { "type": "string" } }));
    let value = json!({ "a": "x", "b": "y", "undeclared": { "c": "z" } });

    assert_eq!(redacted(schema.clone(), value.clone()), value);
    assert_eq!(unclassified(schema), ["/b"]);
}

#[test]
fn a_reader_sees_every_class_up_to_the_given_one() {
    let classification = SchemaClassification::new(object(json!({
        "public": field("public"), "pii": field("pii"), "secret": field("secret")
    })));
    let cases = [
        (DataClass::Public, vec!["/pii", "/secret"]),
        (DataClass::Pii, vec!["/secret"]),
        (DataClass::Secret, vec![]),
    ];

    for (visible, expected) in cases {
        let mut value = json!({ "public": "a", "pii": "b", "secret": "c" });
        let hidden = classification
            .redact("", &mut value, visible, &json!("***"))
            .unwrap();
        assert_eq!(hidden, expected);
        for path in expected {
            assert_eq!(value.pointer(path), Some(&json!("***")));
        }
    }
}

#[test]
fn a_mark_that_cannot_be_understood_counts_as_secret() {
    let invalid = [
        json!("PII"),
        json!("internal"),
        json!(true),
        json!({ "class": "pii", "pii": ["/a"] }),
        json!({ "class": "opaque" }),
        json!({ "class": "opaque", "pii": [] }),
        json!({ "class": "opaque", "pii": ["a"] }),
        json!({ "class": "opaque", "pii": ["/a//b"] }),
        json!({ "class": "opaque", "pii": ["/a~2"] }),
        json!({ "class": "opaque", "pii": ["/a/*/b"] }),
        json!({ "class": "opaque", "pii": ["/a/-"] }),
        json!({ "class": "opaque", "pii": ["/a"], "secret": ["/b"] }),
    ];
    let invalid = invalid.into_iter().map(|mark| {
        (
            json!({ KEYWORD: mark }),
            IssueKind::InvalidMark(mark.to_string()),
        )
    });
    let other = [
        (
            json!({ "x-cf-data-clasification": "public" }),
            IssueKind::MisspelledKeyword("x-cf-data-clasification".to_owned()),
        ),
        (
            json!({ "x-cf-pii": true }),
            IssueKind::UnknownKeyword("x-cf-pii".to_owned()),
        ),
        (
            json!({ "$ref": "gts://other" }),
            IssueKind::UnresolvedRef("gts://other".to_owned()),
        ),
        (
            json!({ "$dynamicRef": "#a" }),
            IssueKind::UnresolvedRef("#a".to_owned()),
        ),
        (
            json!({ "$recursiveRef": "#" }),
            IssueKind::UnresolvedRef("#".to_owned()),
        ),
        (
            json!({ "properties": { KEYWORD: "pii" } }),
            IssueKind::MarkAmongProperties(KEYWORD.to_owned()),
        ),
        (
            json!({ "properties": { "x-cf-data-clasification": { "class": "opaque", "pii": ["/a"] } } }),
            IssueKind::MarkAmongProperties("x-cf-data-clasification".to_owned()),
        ),
    ];

    for (broken, issue) in invalid.chain(other) {
        // Another level says `public`.
        let schema = object(json!({ "a": { "allOf": [field("public"), broken] } }));
        let classification = SchemaClassification::new(schema.clone());
        let mut value = json!({ "a": "x" });

        assert_eq!(classification.inspect("").strictest, DataClass::Secret);
        assert_eq!(issues(schema), [("/a".to_owned(), issue)]);
        classification
            .redact("", &mut value, DataClass::Pii, &Value::Null)
            .unwrap();
        assert_eq!(value, json!({ "a": null }));
    }
}

#[test]
fn a_mistake_above_the_root_counts_for_the_root() {
    let mut schema = object(json!({ "data": object(json!({ "a": field("public") })) }));
    schema[KEYWORD] = json!("typo");
    let classification = SchemaClassification::new(schema);
    let mut data = json!({ "a": "x" });

    classification
        .redact("/data", &mut data, DataClass::Pii, &Value::Null)
        .unwrap();

    assert_eq!(classification.inspect("/data").issues.len(), 1);
    assert_eq!(data, Value::Null);
}

#[test]
fn a_root_that_the_schema_does_not_declare_is_hidden() {
    let mut schema = object(json!({ "a": field("public") }));
    schema["additionalProperties"] = json!(false);
    let classification = SchemaClassification::new(schema);

    for root in ["/b", "a"] {
        let mut value = json!("x");
        let result = classification.redact(root, &mut value, DataClass::Public, &Value::Null);
        assert_eq!(result, Err(RedactError::RootNotFound));
        assert_eq!(value, Value::Null);
        assert_eq!(
            into_pairs(classification.inspect(root).issues),
            [(String::new(), IssueKind::RootNotFound)]
        );
    }
}

#[test]
fn a_class_counts_for_everything_inside() {
    let mut inner = object(json!({ "a": { "type": "string" }, "b": field("pii") }));
    inner[KEYWORD] = json!("public");
    let mut hidden = object(json!({ "a": field("public") }));
    hidden[KEYWORD] = json!("pii");
    let schema = object(json!({ "inner": inner, "hidden": hidden }));

    // `public` on `inner` does not hide that `a` can be forgotten.
    assert_eq!(unclassified(schema.clone()), ["/inner/a"]);
    assert_eq!(
        redacted(
            schema,
            json!({ "inner": { "a": "x", "b": "y" }, "hidden": { "a": "z" } })
        ),
        json!({ "inner": { "a": "x", "b": null }, "hidden": null })
    );
}

#[test]
fn every_branch_of_a_union_counts() {
    let schema = object(json!({
        "a": { "anyOf": [field("public"), field("pii")] },
        "b": { "oneOf": [object(json!({ "c": field("pii") })), { "type": "string" }] },
        "c": { "if": { "type": "string" }, "then": field("pii"), "else": field("public") }
    }));

    assert_eq!(
        redacted(
            schema.clone(),
            json!({ "a": "x", "b": { "c": "y" }, "c": "z" })
        ),
        json!({ "a": null, "b": { "c": null }, "c": null })
    );
    assert_eq!(redacted(schema, json!({ "b": "x" })), json!({ "b": "x" }));
}

#[test]
fn maps_follow_the_schema_of_their_values() {
    let schema = object(json!({
        "open": { "type": "object", "additionalProperties": field("pii") },
        "pattern": { "type": "object", "patternProperties": { "^p_": field("pii") } },
        // Rust cannot compile a look-around, so the pattern matches every name.
        "lookahead": {
            "type": "object",
            "properties": { "a": field("public") },
            "patternProperties": { "^(?=x)": field("pii") }
        }
    }));

    assert_eq!(
        redacted(
            schema,
            json!({
                "open": { "k": "x" },
                "pattern": { "p_1": "x", "other": "z" },
                "lookahead": { "a": "x" }
            })
        ),
        json!({
            "open": { "k": null },
            "pattern": { "p_1": null, "other": "z" },
            "lookahead": { "a": null }
        })
    );
}

#[test]
fn lists_and_tuples_follow_the_schema_of_their_elements() {
    let schema = object(json!({
        "list": { "type": "array", "items": field("pii") },
        "tuple": { "type": "array", "items": [field("public"), field("pii")], "additionalItems": field("public") },
        "prefix": { "type": "array", "prefixItems": [field("pii")], "items": field("public") },
        "any": { "type": "array", "items": true }
    }));

    assert_eq!(unclassified(schema.clone()), ["/any/*"]);
    assert_eq!(
        redacted(
            schema,
            json!({ "list": ["a"], "tuple": ["a", "b", "c"], "prefix": ["a", "b"], "any": ["a"] })
        ),
        json!({ "list": [null], "tuple": ["a", null, "c"], "prefix": [null, "b"], "any": ["a"] })
    );
}

#[test]
fn a_recursive_type_ends() {
    let schema = json!({
        "$ref": "#/definitions/Node",
        "definitions": { "Node": object(json!({
            "name": field("pii"),
            "note": { "type": "string" },
            "children": { "type": "array", "items": { "$ref": "#/definitions/Node" } }
        })) }
    });

    assert_eq!(unclassified(schema.clone()), ["/children/*/note", "/note"]);
    assert_eq!(
        redacted(
            schema,
            json!({ "name": "a", "children": [{ "name": "b", "children": [] }] })
        ),
        json!({ "name": null, "children": [{ "name": null, "children": [] }] })
    );
}

#[test]
fn an_opaque_value_is_hidden_where_its_structure_ends() {
    let schema = object(json!({
        "blob": { KEYWORD: { "class": "opaque", "pii": ["/user/email", "/a~1b"] } }
    }));
    let cases = [
        (json!({ "x": 1 }), json!({ "x": 1 })),
        (json!({ "a/b": 1 }), json!({ "a/b": null })),
        (json!({ "user": null }), json!({ "user": null })),
        (
            json!({ "user": { "email": { "v": 1 }, "id": 2 } }),
            json!({ "user": { "email": null, "id": 2 } }),
        ),
        (json!({ "user": "maria" }), json!({ "user": null })),
        (
            json!({ "user": [{ "email": "m", "id": 1 }, "maria"] }),
            json!({ "user": [{ "email": null, "id": 1 }, null] }),
        ),
        (json!("{\"user\":1}"), json!(null)),
    ];

    assert_eq!(issues(schema.clone()), []);
    for (value, expected) in cases {
        assert_eq!(
            redacted(schema.clone(), json!({ "blob": value })),
            json!({ "blob": expected })
        );
    }
}

#[test]
fn an_opaque_path_can_name_a_list_element() {
    let hide = |path: &str, value: Value| {
        redacted(
            json!({ KEYWORD: { "class": "opaque", "pii": [path] } }),
            value,
        )
    };

    assert_eq!(
        hide("/a/0/b", json!({ "a": [{ "b": 1 }, { "b": 2 }, "x"] })),
        json!({ "a": [{ "b": null }, { "b": 2 }, "x"] })
    );
    assert_eq!(hide("/1", json!(["x", "y"])), json!(["x", null]));
    // A number can be a key, also in a list of maps.
    assert_eq!(
        hide("/7/b", json!([{ "7": { "b": 1 }, "8": 2 }])),
        json!([{ "7": { "b": null }, "8": 2 }])
    );
    assert_eq!(hide("/7/b", json!({ "7": "x" })), json!({ "7": null }));
}

#[test]
fn a_path_above_the_root_counts_below_it() {
    let mut data = object(json!({ "payload": object(json!({ "user": {}, "ip": {} })) }));
    data[KEYWORD] = json!({ "class": "opaque", "pii": ["/payload/user/email", "/payload/ip"] });
    let classification = SchemaClassification::new(object(json!({ "data": data })));
    let full = json!({ "payload": { "user": { "email": "m", "id": 1 }, "ip": "1.2.3.4" } });
    let expected = json!({ "payload": { "user": { "email": null, "id": 1 }, "ip": null } });

    for root in [
        "/data",
        "/data/payload",
        "/data/payload/user",
        "/data/payload/ip",
    ] {
        let path = root.trim_start_matches("/data");
        let mut value = full.pointer(path).unwrap().clone();

        classification
            .redact(root, &mut value, DataClass::Public, &Value::Null)
            .unwrap();

        assert_eq!(Some(&value), expected.pointer(path), "{root}");
        assert_eq!(classification.inspect(root).strictest, DataClass::Pii);
    }
}

#[test]
fn unevaluated_parts_have_a_class() {
    let base = object(json!({ "a": field("public") }));
    let schema = json!({
        "$defs": { "Base": base },
        "allOf": [{ "$ref": "#/$defs/Base" }],
        "anyOf": [object(json!({ "maybe": field("public") })), {}],
        "properties": {
            "list": { "prefixItems": [field("public")], "unevaluatedItems": field("pii") }
        },
        "unevaluatedProperties": field("pii")
    });

    assert_eq!(
        redacted(
            schema.clone(),
            json!({ "a": 1, "maybe": 2, "other": 3, "list": [4, 5] })
        ),
        json!({ "a": 1, "maybe": null, "other": null, "list": [4, null] })
    );
    assert_eq!(unclassified(schema), [""; 0]);
}

#[test]
fn a_ref_can_be_percent_encoded() {
    let schema = json!({
        "$defs": { "A b/\u{e9}%": field("pii"), "Plain": field("public") },
        "properties": {
            "a": { "$ref": "#/$defs/A%20b~1%C3%A9%25" },
            "b": { "$ref": "#/%24defs/Plain" },
            "c": { "$ref": "#/$defs/%FF" }
        }
    });

    assert_eq!(
        issues(schema.clone()),
        [(
            "/c".to_owned(),
            IssueKind::UnresolvedRef("#/$defs/%FF".to_owned())
        )]
    );
    assert_eq!(
        redacted(schema, json!({ "a": 1, "b": 2, "c": 3 })),
        json!({ "a": null, "b": 2, "c": null })
    );
}

#[test]
fn a_described_opaque_value_follows_its_paths_and_its_fields() {
    let opaque = json!({ KEYWORD: { "class": "opaque", "pii": ["/email"] } });
    let described = object(json!({ "email": field("public"), "phone": field("pii") }));

    assert_eq!(
        redacted(
            json!({ "allOf": [opaque, described] }),
            json!({ "email": "x", "phone": "y", "note": "z" })
        ),
        json!({ "email": null, "phone": null, "note": "z" })
    );
}

#[test]
fn the_strictest_class_can_be_compared_with_the_class_of_a_whole_value() {
    let strictest = |schema: Value| {
        SchemaClassification::new(object(json!({ "value": schema })))
            .inspect("/value")
            .strictest
    };

    assert_eq!(strictest(json!({ "type": "string" })), DataClass::Public);
    assert_eq!(
        strictest(json!({ KEYWORD: { "class": "opaque", "pii": ["/a"] } })),
        DataClass::Pii
    );
    assert_eq!(
        strictest(object(json!({ "a": field("pii"), "b": field("secret") }))),
        DataClass::Secret
    );
}

#[test]
fn misprints_of_the_keyword_are_found() {
    for misprint in [
        "x-cf-data-clasification",
        "x-cf-data-classificaton",
        "x-cf-data_classification",
        "X-CF-Data-Classification",
        "x-data-classification",
        "cf-data-classification",
        "x-cf-classification",
        "dataClassification",
    ] {
        let schema = object(json!({ "a": { "type": "array", "items": { misprint: "pii" } } }));
        assert_eq!(
            into_pairs(lint_schema(&schema)),
            [(
                "/properties/a/items".to_owned(),
                IssueKind::MisspelledKeyword(misprint.to_owned())
            )]
        );
    }
}

#[test]
fn names_that_are_not_keywords_are_not_misprints() {
    let schema = json!({
        "type": "object",
        "properties": { "data_classification": { "type": "string", "x-enum-descriptions": [] } },
        "x-gts-traits": { "data_classification": "pii" },
        "x-gts-traits-schema": { "properties": { "data_classification": { "type": "string" } } },
        "classification": 1
    });

    assert_eq!(lint_schema(&schema), []);
    assert_eq!(issues(schema), []);
}

#[test]
fn lint_finds_what_a_document_loses_or_misstates() {
    let schema = json!({
        "allOf": [object(json!({ "a": { "$ref": "#/definitions/A", KEYWORD: "pii" } }))],
        "definitions": { "A": field("PII"), "B": { "x-cf-pii": true, "x-other-pii": true } },
        "properties": { KEYWORD: "pii", "data_classification": { "type": "string" } }
    });

    assert_eq!(
        into_pairs(lint_schema(&schema)),
        [
            (
                String::new(),
                IssueKind::MarkAmongProperties(KEYWORD.to_owned())
            ),
            ("/allOf/0/properties/a".to_owned(), IssueKind::BesideRef),
            (
                "/definitions/A".to_owned(),
                IssueKind::InvalidMark("\"PII\"".to_owned())
            ),
            (
                "/definitions/B".to_owned(),
                IssueKind::UnknownKeyword("x-cf-pii".to_owned())
            ),
        ]
    );
}

#[test]
fn a_class_has_one_spelling() {
    for class in [DataClass::Public, DataClass::Pii, DataClass::Secret] {
        assert_eq!(class.as_str().parse(), Ok(class));
        assert_eq!(serde_json::to_value(class).unwrap(), class.as_str());
        assert_eq!(class.to_string(), class.as_str());
    }
    assert_eq!(
        "Pii".parse::<DataClass>().unwrap_err().to_string(),
        "unknown data class `Pii`"
    );
    assert!(DataClass::Public < DataClass::Pii && DataClass::Pii < DataClass::Secret);
}

#[test]
fn an_issue_says_where_and_what() {
    let issue = Issue {
        location: IssueLocation::Schema(String::new()),
        kind: IssueKind::InvalidMark("\"PII\"".to_owned()),
    };

    assert_eq!(
        issue.to_string(),
        "/: invalid `x-cf-data-classification`: \"PII\""
    );
}

/// It is not known if the pattern matches, so both classes count.
#[test]
fn a_pattern_that_cannot_be_compiled_does_not_replace_the_class_of_other_names() {
    let schema = json!({
        "type": "object",
        "patternProperties": { "^(?!x-)": { "type": "string" } },
        "additionalProperties": field("pii")
    });

    assert_eq!(
        redacted(schema, json!({ "x-email": "maria" })),
        json!({ "x-email": null })
    );
}

#[test]
fn a_value_of_another_type_than_the_schema_is_hidden_if_a_part_has_a_class() {
    let schema = object(json!({
        "user": object(json!({ "email": field("pii") })),
        "untyped": { "properties": { "email": field("pii") } },
        "list": { "type": "array", "items": field("pii") },
        "deep": object(json!({ "a": object(json!({ "b": field("pii") })) })),
        "opaque_part": object(json!({
            "a": { KEYWORD: { "class": "opaque", "pii": ["/b"] } }
        })),
        "harmless": object(json!({ "a": { "type": "string" } }))
    }));
    let cases = [
        (json!({ "user": "maria" }), json!({ "user": null })),
        (
            json!({ "user": [{ "email": "maria" }] }),
            json!({ "user": null }),
        ),
        (json!({ "untyped": "maria" }), json!({ "untyped": null })),
        (json!({ "list": "maria" }), json!({ "list": null })),
        (json!({ "list": { "0": "m" } }), json!({ "list": null })),
        (json!({ "deep": "maria" }), json!({ "deep": null })),
        (json!({ "opaque_part": 1 }), json!({ "opaque_part": null })),
        // Nothing in it has a class.
        (json!({ "harmless": "x" }), json!({ "harmless": "x" })),
    ];

    for (value, expected) in cases {
        assert_eq!(redacted(schema.clone(), value), expected);
    }

    // The reader may see every class that is in it.
    let mut value = json!({ "user": "maria" });
    let hidden = SchemaClassification::new(schema)
        .redact("", &mut value, DataClass::Pii, &Value::Null)
        .unwrap();
    assert_eq!((value, hidden), (json!({ "user": "maria" }), vec![]));
}

#[test]
fn a_value_that_the_schema_allows_beside_an_object_stays_visible() {
    let user = object(json!({ "email": field("pii") }));
    for other in [
        json!({ "type": "string" }),
        json!({ "const": "nobody" }),
        json!({ "enum": ["nobody", 1] }),
    ] {
        let schema = object(json!({ "user": { "anyOf": [user, other] } }));
        let value = json!({ "user": "nobody" });
        assert_eq!(redacted(schema, value.clone()), value);
    }
    let several = json!({
        "type": ["object", "integer", "null"], "properties": { "email": field("pii") }
    });
    for value in [json!(1), Value::Null, json!({ "id": 1 })] {
        assert_eq!(redacted(several.clone(), value.clone()), value);
    }
}

#[test]
fn a_property_that_the_schema_forbids_is_hidden() {
    let mut schema = object(json!({ "a": { "type": "string" } }));
    let value = json!({ "a": "x", "new": "y" });
    assert_eq!(redacted(schema.clone(), value.clone()), value);

    schema["additionalProperties"] = json!(false);

    assert_eq!(
        redacted(schema.clone(), value.clone()),
        json!({ "a": "x", "new": null })
    );
    let mut for_everything = value.clone();
    SchemaClassification::new(schema)
        .redact("", &mut for_everything, DataClass::Secret, &Value::Null)
        .unwrap();
    assert_eq!(for_everything, value);
}

/// `count` definitions in which almost every set of nodes describes some field.
fn many_combinations(count: usize) -> Value {
    let definition = |index: usize| json!({ "$ref": format!("#/$defs/s{index}") });
    let mut definitions = json!({});
    definitions["s0"] = object(json!({
        "a": { "anyOf": [definition(0), definition(1)] }, "b": definition(0)
    }));
    for index in 1..count {
        let next = definition(index + 1);
        definitions[format!("s{index}")] = object(json!({ "a": next, "b": next }));
    }
    definitions[format!("s{count}")] = object(json!({ "end": field("pii") }));
    json!({ "$defs": definitions, "$ref": "#/$defs/s0" })
}

fn assert_ends_and_hides(schema: Value) {
    let classification = SchemaClassification::new(schema);
    let mut value = json!("maria");
    classification
        .redact("", &mut value, DataClass::Public, &Value::Null)
        .unwrap();
    assert_eq!(value, Value::Null);

    let inspection = classification.inspect("");
    assert_eq!(inspection.strictest, DataClass::Secret);
    assert_eq!(
        into_pairs(inspection.issues),
        [(String::new(), IssueKind::TooManyFields)]
    );
}

#[test]
fn a_schema_with_many_combinations_ends() {
    assert_ends_and_hides(many_combinations(20));
}

#[test]
fn a_schema_with_a_long_chain_of_definitions_ends() {
    let mut chain = json!({ "s20000": field("pii") });
    for index in 0..20_000 {
        let next = json!({ "$ref": format!("#/$defs/s{}", index + 1) });
        chain[format!("s{index}")] = object(json!({ "a": next }));
    }
    assert_ends_and_hides(json!({ "$defs": chain, "$ref": "#/$defs/s0" }));
}

#[test]
fn many_values_of_an_unexpected_type_do_not_take_long() {
    let properties: serde_json::Map<_, _> = (0..500)
        .map(|index| (format!("p{index}"), field("public")))
        .collect();
    let schema = json!({ "type": "array", "items": object(properties.into()) });
    let mut value = json!(vec![1; 100_000]);
    let start = std::time::Instant::now();

    let hidden = SchemaClassification::new(schema)
        .redact("", &mut value, DataClass::Public, &Value::Null)
        .unwrap();

    assert!(hidden.is_empty());
    assert_eq!(value, json!(vec![1; 100_000]));
    // It took minutes without the precomputed classes.
    assert!(start.elapsed().as_secs() < 10);
}

#[test]
fn a_path_with_many_indexes_does_not_take_long() {
    let mut value = json!("maria");
    for _ in 0..60 {
        value = json!([{ "0": value }]);
    }
    let schema = json!({ KEYWORD: { "class": "opaque", "pii": ["/0".repeat(100)] } });
    let start = std::time::Instant::now();

    let shown = redacted(schema, value);

    assert!(!shown.to_string().contains("maria"));
    assert!(start.elapsed().as_secs() < 10);
}

#[test]
fn a_class_of_the_names_or_of_an_embedded_text_counts_for_the_whole_field() {
    let schema = object(json!({
        "names": { "type": "object", "propertyNames": field("pii") },
        "harmless_names": { "type": "object", "propertyNames": { "type": "string" } },
        "text": {
            "type": "string",
            "contentMediaType": "application/json",
            "contentSchema": object(json!({ "user": object(json!({ "email": field("pii") })) }))
        },
        "not": { "not": field("secret") }
    }));

    assert_eq!(
        redacted(
            schema,
            json!({ "names": { "maria": 1 }, "harmless_names": { "a": 1 }, "text": "{}", "not": 1 })
        ),
        json!({ "names": null, "harmless_names": { "a": 1 }, "text": null, "not": null })
    );
    // The type of the names is not a type of the object.
    let users = json!({
        "type": "object",
        "propertyNames": { "type": "string" },
        "additionalProperties": object(json!({ "email": field("pii") }))
    });
    assert_eq!(redacted(users, json!("maria")), Value::Null);
}

#[test]
fn a_ref_in_an_embedded_document_stays_in_it() {
    let order = |name: Value| {
        json!({
            "$id": "http://example.com/order",
            "$defs": { "Name": name },
            "properties": { "name": { "$ref": "#/$defs/Name" } }
        })
    };
    let schema = |order: Value| {
        json!({
            "$id": "http://example.com/root",
            "$defs": { "Name": field("public"), "Order": order },
            "properties": { "name": { "$ref": "#/$defs/Name" }, "order": { "$ref": "#/$defs/Order" } }
        })
    };
    let value = json!({ "name": "public", "order": { "name": "maria" } });

    assert_eq!(
        redacted(schema(order(field("pii"))), value.clone()),
        json!({ "name": "public", "order": { "name": null } })
    );
    // It does not lead to the definition of the outer document.
    let mut without_target = order(Value::Null);
    without_target["$defs"] = json!({});
    assert_eq!(
        redacted(schema(without_target), value),
        json!({ "name": "public", "order": { "name": null } })
    );
}

#[test]
fn a_ref_in_a_nested_embedded_document_stays_in_the_innermost_one() {
    let name = json!({ "$ref": "#/$defs/Name" });
    let item = json!({
        "$id": "http://example.com/item",
        "$defs": { "Name": field("secret") },
        "properties": { "name": name }
    });
    let order = json!({
        "$id": "http://example.com/order",
        "$defs": { "Name": field("pii"), "Item": item },
        "properties": { "name": name, "item": { "$ref": "#/$defs/Item" } }
    });
    let schema = json!({
        "$id": "http://example.com/root",
        "$defs": { "Name": field("public"), "Order": order },
        "properties": { "name": name, "order": { "$ref": "#/$defs/Order" } }
    });
    let classification = SchemaClassification::new(schema);
    let shown_to = |visible| {
        let mut value = json!({ "name": "a", "order": { "name": "b", "item": { "name": "c" } } });
        classification
            .redact("", &mut value, visible, &Value::Null)
            .unwrap();
        value
    };

    assert_eq!(
        shown_to(DataClass::Public),
        json!({ "name": "a", "order": { "name": null, "item": { "name": null } } })
    );
    assert_eq!(
        shown_to(DataClass::Pii),
        json!({ "name": "a", "order": { "name": "b", "item": { "name": null } } })
    );
}

/// Embedded documents below the same name share the way to this name.
#[test]
fn a_ref_in_one_of_many_embedded_documents_stays_in_its_own() {
    let part = |id: &str, class: &str| {
        json!({
            "$id": id,
            "$defs": { "Name": field(class) },
            "properties": { id: { "$ref": "#/$defs/Name" } }
        })
    };
    let parts = [part("a", "pii"), part("b", "secret"), part("c", "public")];
    let classification = SchemaClassification::new(json!({
        "$defs": { "Name": field("public") },
        "properties": { "name": { "$ref": "#/$defs/Name" }, "order": { "allOf": parts } }
    }));
    let shown_to = |visible| {
        let mut value = json!({ "name": "n", "order": { "a": "x", "b": "y", "c": "z" } });
        classification
            .redact("", &mut value, visible, &Value::Null)
            .unwrap();
        value
    };

    assert_eq!(
        shown_to(DataClass::Public),
        json!({ "name": "n", "order": { "a": null, "b": null, "c": "z" } })
    );
    assert_eq!(
        shown_to(DataClass::Pii),
        json!({ "name": "n", "order": { "a": "x", "b": null, "c": "z" } })
    );
}

/// A name of 64 KiB is a part of the location of every field below it.
#[test]
fn a_long_name_alone_does_not_stop_the_inspection() {
    let name = "a".repeat(64 << 10);
    let inner = object(json!({ "email": field("pii"), "id": { "type": "string" } }));
    let schema = object(json!({ name.clone(): inner }));

    let inspection = SchemaClassification::new(schema).inspect("");

    assert_eq!(inspection.issues, []);
    assert_eq!(inspection.strictest, DataClass::Pii);
    assert_eq!(inspection.unclassified, [format!("/{name}/id")]);
}

/// The locations of 5,000 fields below a name of 64 KiB would need 300 MiB.
#[test]
fn many_fields_below_a_long_name_are_not_inspected() {
    let name = "a".repeat(64 << 10);
    let fields: serde_json::Map<_, _> = (0..5_000)
        .map(|index| (index.to_string(), json!({ "type": "string" })))
        .collect();
    let schema = object(json!({ name: object(fields.into()) }));

    let inspection = SchemaClassification::new(schema).inspect("");

    assert_eq!(inspection.strictest, DataClass::Secret);
    assert_eq!(
        into_pairs(inspection.issues),
        [(String::new(), IssueKind::TooManyFields)]
    );
    assert!(inspection.unclassified.is_empty());
}

/// An issue quotes a value that stands in the place of a schema. Here it is the
/// schema of every field, so a copy for each field would need 200 MiB.
#[test]
fn a_long_value_that_is_no_schema_is_not_copied_for_many_fields() {
    let fields: serde_json::Map<_, _> = (0..200)
        .map(|index| (index.to_string(), json!({})))
        .collect();
    let schema = json!({
        "patternProperties": { ".": "x".repeat(1 << 20) },
        "properties": fields
    });

    let inspection = SchemaClassification::new(schema).inspect("");

    assert_eq!(inspection.strictest, DataClass::Secret);
    assert_eq!(
        into_pairs(inspection.issues),
        [(String::new(), IssueKind::TooManyFields)]
    );
}

/// The locations of 5,000 misprints below a name of 64 KiB would need 300 MiB.
#[test]
fn the_linter_stops_if_the_locations_of_its_issues_are_too_large() {
    let name = "a".repeat(64 << 10);
    let fields: serde_json::Map<_, _> = (0..5_000)
        .map(|index| {
            (
                index.to_string(),
                json!({ "x-cf-data-clasification": "pii" }),
            )
        })
        .collect();
    let schema = object(json!({ name: object(fields.into()) }));

    let issues = lint_schema(&schema);

    let size: usize = issues.iter().map(|issue| issue.to_string().len()).sum();
    assert!(size < 80 << 20, "the issues have {size} bytes");
    let last = issues.last().unwrap();
    assert_eq!(last.kind, IssueKind::TooManyFields);
    assert_eq!(last.location, IssueLocation::Schema(String::new()));
}

/// `\w` matches only ASCII letters in a JSON Schema, but all letters in Rust.
#[test]
fn a_pattern_that_rust_reads_differently_does_not_lose_a_class() {
    for (pattern, name) in [
        ("^\\w+$", "\u{41c}\u{430}\u{440}\u{438}\u{44f}"),
        ("^\\d+$", "\u{661}\u{662}"),
        ("^[a&&b]+$", "ab"),
    ] {
        let others = json!({
            "patternProperties": { pattern: { "type": "string" } },
            "additionalProperties": field("pii")
        });
        assert_eq!(
            redacted(others, json!({ name: "x" })),
            json!({ name: null })
        );
    }
    let schema = json!({ "patternProperties": { "^\\W+$": field("pii") } });
    assert_eq!(
        redacted(
            schema.clone(),
            json!({ "\u{41c}\u{430}\u{440}\u{438}\u{44f}": "x" })
        ),
        json!({ "\u{41c}\u{430}\u{440}\u{438}\u{44f}": null })
    );
    assert_eq!(
        redacted(schema, json!({ "abc": "x" })),
        json!({ "abc": "x" })
    );
}

#[test]
fn a_part_that_the_schema_forbids_is_hidden() {
    let schema = object(json!({
        "prefix": { "prefixItems": [{ "type": "string" }], "items": false },
        "tuple": { "items": [{ "type": "string" }], "additionalItems": false },
        "unevaluated": { "prefixItems": [{ "type": "string" }], "unevaluatedItems": false },
        "password": false,
        "either": { "anyOf": [
            { "prefixItems": [{ "type": "string" }], "items": false },
            { "prefixItems": [{ "type": "string" }, { "type": "string" }], "items": false }
        ] }
    }));

    assert_eq!(
        redacted(
            schema,
            json!({
                "prefix": ["a", "maria"], "tuple": ["a", "maria"], "unevaluated": ["a", "maria"],
                "password": "p", "either": ["a", "b", "maria"]
            })
        ),
        json!({
            "prefix": ["a", null], "tuple": ["a", null], "unevaluated": ["a", null],
            "password": null, "either": ["a", "b", null]
        })
    );
}

#[test]
fn an_opaque_path_with_an_index_hides_a_single_object() {
    let schema = json!({ KEYWORD: { "class": "opaque", "pii": ["/users/0/email"] } });

    assert_eq!(
        redacted(schema.clone(), json!({ "users": { "email": "maria" } })),
        json!({ "users": null })
    );
    assert_eq!(
        redacted(schema, json!({ "users": {} })),
        json!({ "users": {} })
    );
}

#[test]
fn a_malformed_or_differently_written_keyword_hides_the_field() {
    for (broken, issue) in [
        (
            json!({ "$ref": ["#/x"] }),
            IssueKind::UnresolvedRef("[\"#/x\"]".to_owned()),
        ),
        (
            json!({ "allOf": field("pii") }),
            IssueKind::MalformedKeyword("allOf".to_owned()),
        ),
        (
            json!({ "X-CF-Class": "pii" }),
            IssueKind::UnknownKeyword("X-CF-Class".to_owned()),
        ),
        (
            json!({ "x_cf_class": "pii" }),
            IssueKind::UnknownKeyword("x_cf_class".to_owned()),
        ),
    ] {
        let schema = object(json!({ "a": broken }));
        assert_eq!(
            redacted(schema.clone(), json!({ "a": "x" })),
            json!({ "a": null })
        );
        assert_eq!(issues(schema), [("/a".to_owned(), issue)]);
    }
}

#[test]
fn lint_finds_a_real_value_in_a_default() {
    let with_default = |mut schema: Value, default: Value| {
        schema["default"] = default;
        into_pairs(lint_schema(&object(json!({ "a": schema }))))
    };
    let year = json!({ "type": "integer", KEYWORD: "pii" });
    let user = object(json!({ "email": field("pii"), "role": field("public") }));
    let found = [("/properties/a".to_owned(), IssueKind::DefaultWithValue)];

    assert_eq!(with_default(field("pii"), json!("maria")), found);
    assert_eq!(with_default(year.clone(), json!(1990)), found);
    assert_eq!(
        with_default(user.clone(), json!({ "email": "maria" })),
        found
    );
    for harmless in [
        json!(null),
        json!(0),
        json!(""),
        json!("[REDACTED]"),
        json!([]),
    ] {
        assert_eq!(with_default(year.clone(), harmless), []);
    }
    assert_eq!(
        with_default(user, json!({ "email": "", "role": "admin" })),
        []
    );
    // It also looks into a schema for the content of a text.
    let text = json!({ "contentSchema": { "x-cf-pii": true } });
    assert_eq!(lint_schema(&text).len(), 1);
}

#[test]
fn alternatives_that_allow_other_properties_show_them() {
    let closed = json!({ "properties": { "a": {} }, "additionalProperties": false });
    let open = json!({ "type": "object", "properties": { "c": field("pii") } });
    let value = json!({ "b": 1, "c": "x" });
    let shown = json!({ "b": 1, "c": null });
    let hidden = json!({ "b": null, "c": null });
    let cases = [
        (json!({ "oneOf": [closed, open] }), &shown),
        (
            json!({ "anyOf": [open, { "$ref": "#/$defs/closed" }] }),
            &shown,
        ),
        (json!({ "oneOf": [closed, false] }), &hidden),
        (
            json!({ "oneOf": [closed, { "$ref": "#/$defs/closed" }] }),
            &hidden,
        ),
        (
            json!({ "allOf": [open, { "$ref": "#/$defs/closed" }] }),
            &hidden,
        ),
        (json!({ "if": {}, "then": closed }), &hidden),
        (json!({ "dependentSchemas": { "c": closed } }), &hidden),
        (
            json!({ "allOf": [{ "additionalProperties": true }, open], "unevaluatedProperties": false }),
            &shown,
        ),
        (
            json!({ "allOf": [open], "unevaluatedProperties": false }),
            &hidden,
        ),
    ];

    for (mut schema, expected) in cases {
        schema["$defs"]["closed"] = closed.clone();
        schema["$defs"]["c"] = json!({ "properties": { "c": field("pii") } });
        let schema =
            json!({ "allOf": [schema, { "$ref": "#/$defs/c" }], "$defs": schema["$defs"] });
        assert_eq!(
            &redacted(schema.clone(), value.clone()),
            expected,
            "{schema}"
        );
    }
}

/// Somebody can write the class in the place of the schema.
#[test]
fn a_value_that_is_not_a_schema_counts_as_secret() {
    let not_a_schema = || IssueKind::NotASchema(r#""pii""#.to_owned());
    let malformed = |keyword: &str| IssueKind::MalformedKeyword(keyword.to_owned());
    let unresolved = |target: &str| IssueKind::UnresolvedRef(target.to_owned());
    let cases = [
        (
            json!({ "properties": { "e": "pii" } }),
            "/e",
            not_a_schema(),
        ),
        (
            json!({ "additionalProperties": "pii" }),
            "/*",
            not_a_schema(),
        ),
        (json!({ "properties": ["e"] }), "", malformed("properties")),
        (
            json!({ "$ref": "#/$defs/A/type", "$defs": { "A": { "type": "object" } } }),
            "",
            unresolved("#/$defs/A/type"),
        ),
    ];

    for (schema, location, issue) in cases {
        assert_eq!(
            issues(schema.clone()),
            [(location.to_owned(), issue)],
            "{schema}"
        );
        let value = redacted(schema.clone(), json!({ "e": "maria" }));
        assert!(!value.to_string().contains("maria"), "{schema}");
        // The class also counts for a value of another type.
        assert_eq!(
            redacted(schema.clone(), json!("maria")),
            Value::Null,
            "{schema}"
        );
    }
    assert_eq!(
        into_pairs(lint_schema(
            &json!({ "properties": { "e": "pii" }, "allOf": {} })
        )),
        [
            (String::new(), malformed("allOf")),
            ("/properties/e".to_owned(), not_a_schema()),
        ]
    );
    // These are names of properties.
    let dependencies = json!({ "dependencies": { "a": ["b"] } });
    assert!(lint_schema(&dependencies).is_empty());
    assert!(issues(dependencies).is_empty());
}

#[test]
fn a_part_that_is_forbidden_is_also_hidden_as_the_root() {
    let schema = object(json!({ "data": false }));
    let mut value = json!({ "a": 1 });
    let hidden = SchemaClassification::new(schema)
        .redact("/data", &mut value, DataClass::Pii, &Value::Null)
        .unwrap();
    assert_eq!((value, hidden), (Value::Null, vec![String::new()]));
}

#[test]
fn more_patterns_that_rust_reads_differently_do_not_lose_a_class() {
    for (pattern, name) in [
        ("^[a[b]c]$", "bc]"),
        ("^\\<x\\>$", "<x>"),
        ("^\\Ax$", "Ax"),
        ("^note.$", "note\r"),
        // Rust would need too much memory for this one.
        ("^\\w{1,60000}$", "a"),
    ] {
        let schema = json!({
            "patternProperties": { pattern: field("public") },
            "additionalProperties": field("pii")
        });
        assert_eq!(
            redacted(schema, json!({ name: "x" })),
            json!({ name: null }),
            "{pattern}"
        );
    }
    // The usual patterns are understood.
    for pattern in [
        "^[a-zA-Z0-9._-]{1,255}$",
        "^\\w{1,64}$",
        "^(?:a|b)[^/]*$",
        "^\\p{L}\\d+\\.x$",
    ] {
        let schema = json!({
            "patternProperties": { pattern: field("public") },
            "additionalProperties": field("pii")
        });
        let value = json!({ "b1.x": "x" });
        let expected = if pattern.starts_with("^\\w") {
            json!({ "b1.x": null })
        } else {
            value.clone()
        };
        assert_eq!(redacted(schema, value), expected, "{pattern}");
    }
}

/// Each hidden value has a path, and each path contains the long key.
#[test]
fn a_document_with_long_keys_does_not_use_all_memory() {
    let classification = SchemaClassification::new(json!({
        "additionalProperties": { "type": "array", "items": field("pii") }
    }));
    let key = "k".repeat(1 << 20);
    let redact = |count: usize| {
        let mut value = json!({ key.as_str(): vec!["x"; count] });
        let hidden = classification.redact("", &mut value, DataClass::Public, &json!("*"));
        (value, hidden)
    };

    assert_eq!(redact(10).1.unwrap().len(), 10);
    assert_eq!(redact(100), (json!("*"), Err(RedactError::TooManyPaths)));
}

/// Each hidden value has a path. A path of a few bytes needs far more than its
/// text: it is a text of its own, in a list.
#[test]
fn a_document_with_very_many_hidden_values_does_not_use_all_memory() {
    let classification = SchemaClassification::new(json!({ "items": field("pii") }));
    let redact = |count: usize| {
        let mut value = Value::Array(vec![json!(1); count]);
        let hidden = classification.redact("", &mut value, DataClass::Public, &json!("*"));
        (value, hidden.map(|paths| paths.len()))
    };

    assert_eq!(redact(1_000), (json!(vec!["*"; 1_000]), Ok(1_000)));
    assert_eq!(
        redact(1_500_000),
        (json!("*"), Err(RedactError::TooManyPaths))
    );
}

/// The paths are sorted as texts, also if the values are hidden in another order.
#[test]
fn the_paths_of_hidden_values_are_sorted() {
    let classification = SchemaClassification::new(json!({ "items": field("pii") }));
    let mut value = Value::Array(vec![json!(1); 12]);
    let hidden = classification.redact("", &mut value, DataClass::Public, &json!("*"));
    let expected = [
        "/0", "/1", "/10", "/11", "/2", "/3", "/4", "/5", "/6", "/7", "/8", "/9",
    ];
    assert_eq!(hidden.unwrap(), expected);
}

/// Each hidden element of the default has a path, and each path contains the
/// long name. The paths of 1,100 elements need more than 64 MiB.
#[test]
fn lint_finds_a_value_in_a_default_with_too_many_hidden_parts() {
    let name = "a".repeat(64 << 10);
    let with_default = |count: usize| {
        let schema = json!({
            "properties": { name.as_str(): { "type": "array", "items": field("secret") } },
            "default": { name.as_str(): vec!["x"; count] }
        });
        into_pairs(lint_schema(&schema))
    };
    let found = [(String::new(), IssueKind::DefaultWithValue)];

    assert_eq!(with_default(10), found);
    assert_eq!(with_default(1_100), found);
}

#[test]
fn many_unevaluated_parts_do_not_take_long() {
    let mut definitions = json!({ "d1000": field("public") });
    for index in 0..1000 {
        let next = format!("#/$defs/d{}", index + 1);
        definitions[format!("d{index}")] =
            json!({ "allOf": [{ "$ref": next }], "unevaluatedProperties": field("pii") });
    }
    let schema = json!({ "$ref": "#/$defs/d0", "$defs": definitions });
    let names = || (0..50).map(|index| format!("p{index}"));
    let value: Value = names().map(|name| (name, json!("x"))).collect();
    let expected: Value = names().map(|name| (name, Value::Null)).collect();
    assert_eq!(redacted(schema, value), expected);
}

/// `lint_schema` reads GTS documents before their references are resolved.
#[test]
fn a_default_below_an_unresolved_ref_is_no_mistake() {
    let base = json!({ "$ref": "gts://gts.x.y.z.v1~" });
    for schema in [base.clone(), json!({ "allOf": [base] })] {
        let mut schema = object(json!({ "a": schema, "b": field("pii") }));
        schema["default"] = json!({ "a": { "x": 5 } });
        assert_eq!(lint_schema(&schema), []);
        schema["default"]["b"] = json!("maria");
        assert_eq!(
            into_pairs(lint_schema(&schema)),
            [(String::new(), IssueKind::DefaultWithValue)]
        );
    }
}

#[test]
fn a_hidden_path_escapes_the_name_of_a_field() {
    let schema = object(json!({ "a/b~c": field("pii") }));
    let mut value = json!({ "a/b~c": "maria" });

    let hidden = SchemaClassification::new(schema)
        .redact("", &mut value, DataClass::Public, &Value::Null)
        .unwrap();

    assert_eq!(hidden, ["/a~1b~0c"]);
    assert_eq!(value, json!({ "a/b~c": null }));
}

#[test]
fn a_pattern_after_the_limit_counts_for_every_name() {
    let mut patterns: serde_json::Map<_, _> = (0..1_000)
        .map(|index| (format!("^p{index:04}$"), json!({ "type": "string" })))
        .collect();
    // The names are sorted, so this pattern is the last one.
    patterns.insert("^z$".to_owned(), field("pii"));
    let schema = json!({ "type": "object", "patternProperties": patterns });

    let shown = redacted(schema.clone(), json!({ "other": "maria" }));

    assert_eq!(shown, json!({ "other": null }));
    // The linter says that the pattern itself is right.
    let too_many = (
        String::new(),
        IssueKind::UnusablePattern("^z$".to_owned(), PatternProblem::TooManyPatterns),
    );
    assert_eq!(into_pairs(lint_schema(&schema)), [too_many]);
}

#[test]
fn the_linter_reports_a_pattern_that_cannot_be_used() {
    // Rust has no look-around, reads `(?i)` differently, and cannot compile `^(a`.
    let schema = json!({
        "type": "object",
        "patternProperties": {
            "^(a": field("pii"),
            "^(?=x)": field("pii"),
            "(?i)^a": field("pii"),
            "^p_": field("pii")
        }
    });

    assert_eq!(
        into_pairs(lint_schema(&schema)),
        [
            (
                String::new(),
                IssueKind::UnusablePattern("(?i)^a".to_owned(), PatternProblem::ReadDifferently)
            ),
            (
                String::new(),
                IssueKind::UnusablePattern("^(?=x)".to_owned(), PatternProblem::ReadDifferently)
            ),
            (
                String::new(),
                IssueKind::UnusablePattern("^(a".to_owned(), PatternProblem::NotCompiled)
            ),
        ]
    );
    assert_eq!(
        Issue {
            location: IssueLocation::Schema(String::new()),
            kind: IssueKind::UnusablePattern("^(a".to_owned(), PatternProblem::NotCompiled),
        }
        .to_string(),
        "/: the pattern `^(a` cannot be used, because Rust cannot compile it, so its class \
         counts for every property"
    );
    // The redactor uses the class for every name, and does not count it as a mistake.
    assert!(issues(schema.clone()).is_empty());
    assert_eq!(
        redacted(schema, json!({ "other": "maria" })),
        json!({ "other": null })
    );
}

#[test]
fn an_issue_says_which_kind_of_path_it_has() {
    let schema = object(json!({ "a": field("PII") }));

    let linted = lint_schema(&schema);
    let inspected = SchemaClassification::new(schema).inspect("").issues;

    assert_eq!(
        linted[0].location,
        IssueLocation::Schema("/properties/a".to_owned())
    );
    assert_eq!(inspected[0].location, IssueLocation::Field("/a".to_owned()));
}

#[test]
fn a_part_that_is_forbidden_in_every_way_is_hidden() {
    let never = json!({ "$defs": { "never": false } });
    for forbidden in [
        json!({ "allOf": [{ "type": "string" }, false] }),
        json!({ "allOf": [{ "allOf": [false] }] }),
        json!({ "$ref": "#/$defs/never" }),
        json!({ "anyOf": [false, false] }),
        json!({ "anyOf": [{ "allOf": [false] }] }),
        json!({ "oneOf": [{ "$ref": "#/$defs/never" }, false] }),
        json!({ "allOf": [{ "anyOf": [{ "oneOf": [{ "allOf": [false] }] }, false] }] }),
    ] {
        let mut schema = object(json!({ "label": forbidden }));
        schema["$defs"] = never["$defs"].clone();
        assert_eq!(
            redacted(schema, json!({ "label": "x" })),
            json!({ "label": null }),
            "{forbidden}"
        );
    }
}

#[test]
fn a_part_that_an_alternative_allows_is_not_forbidden() {
    for allowed in [
        json!({ "anyOf": [false, true] }),
        json!({ "oneOf": [{ "allOf": [false] }, { "type": "string" }] }),
        json!({ "anyOf": [{ "anyOf": [{ "allOf": [false] }, true] }, false] }),
        json!({ "if": { "const": "y" }, "then": { "allOf": [false] } }),
        json!({ "if": { "const": "y" }, "then": false }),
        json!({ "not": false }),
    ] {
        let schema = object(json!({ "label": allowed }));
        assert_eq!(
            redacted(schema, json!({ "label": "x" })),
            json!({ "label": "x" }),
            "{allowed}"
        );
    }
}

#[test]
fn a_default_inherits_the_class_of_everything_around_it() {
    let label = json!({ "type": "string", "default": "maria@example.com" });
    let mut marked = object(json!({ "contacts": { "items": object(json!({ "email": label })) } }));
    marked[KEYWORD] = json!("pii");
    let found = "/properties/contacts/items/properties/email";
    assert_eq!(
        into_pairs(lint_schema(&marked)),
        [(found.to_owned(), IssueKind::DefaultWithValue)]
    );

    let beside = json!({ "allOf": [{ KEYWORD: "pii" }, object(json!({ "email": label }))] });
    assert_eq!(
        into_pairs(lint_schema(&beside)),
        [(
            "/allOf/1/properties/email".to_owned(),
            IssueKind::DefaultWithValue
        )]
    );

    // A definition is used in other places too, so it has only its own class.
    let mut definition = json!({ "$defs": { "email": label } });
    definition[KEYWORD] = json!("pii");
    assert_eq!(lint_schema(&definition), []);
    marked["properties"]["contacts"]["items"]["properties"]["email"]["default"] = json!("");
    assert_eq!(lint_schema(&marked), []);
}

#[test]
fn an_alternative_that_allows_nothing_does_not_open_a_type() {
    let closed = json!({ "properties": { "a": {} }, "additionalProperties": false });
    for nothing in [json!(false), json!({ "allOf": [false] })] {
        let schema = json!({ "anyOf": [closed, nothing] });
        assert_eq!(
            redacted(schema, json!({ "a": 1, "b": 2 })),
            json!({ "a": 1, "b": null }),
            "{nothing}"
        );
    }
}

#[test]
fn a_default_has_the_class_that_another_schema_gives_the_field() {
    let found = |schema: Value| into_pairs(lint_schema(&schema));
    let secret = json!({ KEYWORD: "secret" });
    let value = json!({ "type": "string", "default": "p-123" });
    let is_at = |location: &str| vec![(location.to_owned(), IssueKind::DefaultWithValue)];

    for (marked, with_default, location) in [
        (
            json!({ "properties": { "password": secret } }),
            json!({ "properties": { "password": value } }),
            "/allOf/1/properties/password",
        ),
        (
            json!({ "items": { "properties": { "password": secret } } }),
            json!({ "items": { "properties": { "password": value } } }),
            "/allOf/1/items/properties/password",
        ),
        (
            json!({ "prefixItems": [{}, secret] }),
            json!({ "prefixItems": [{ "default": "public" }, value] }),
            "/allOf/1/prefixItems/1",
        ),
        (
            json!({ "additionalProperties": secret }),
            json!({ "additionalProperties": value }),
            "/allOf/1/additionalProperties",
        ),
        (
            json!({ "patternProperties": { "^p": secret } }),
            json!({ "properties": { "password": value } }),
            "/allOf/1/properties/password",
        ),
    ] {
        assert_eq!(
            found(json!({ "allOf": [marked, with_default] })),
            is_at(location)
        );
        let by_ref = json!({
            "$defs": { "base": marked },
            "allOf": [{ "$ref": "#/$defs/base" }, with_default]
        });
        assert_eq!(found(by_ref), is_at(location));
        // Without a relation between them, the definitions are separate.
        let separate = json!({ "$defs": { "a": marked, "b": with_default } });
        assert_eq!(found(separate), []);
    }
}

#[test]
fn a_default_in_a_type_that_is_not_resolved_yet_is_no_mistake() {
    // As GTS writes a derived type. Nobody knows here what the base type says.
    let derived = |label: Value| {
        json!({ "allOf": [
            { "$ref": "gts://gts.cf.core.events.event.v1~" },
            object(json!({ "data": object(json!({ "label": label })) }))
        ] })
    };
    let public = json!({ "type": "string", "default": "new" });
    assert_eq!(lint_schema(&derived(public)), []);

    let personal = json!({ "type": "string", "default": "maria", KEYWORD: "pii" });
    assert_eq!(
        into_pairs(lint_schema(&derived(personal))),
        [(
            "/allOf/1/properties/data/properties/label".to_owned(),
            IssueKind::DefaultWithValue
        )]
    );
}

#[test]
fn an_invalid_opaque_mark_among_the_properties_is_found() {
    let mark = json!({ "class": "opaque", "pii": ["email"] });
    let schema = object(json!({ KEYWORD: mark, "email": { "type": "string" } }));

    assert_eq!(
        into_pairs(lint_schema(&schema)),
        [(
            String::new(),
            IssueKind::MarkAmongProperties(KEYWORD.to_owned())
        )]
    );
    assert_eq!(redacted(schema, json!({ "email": "x" })), Value::Null);
}
