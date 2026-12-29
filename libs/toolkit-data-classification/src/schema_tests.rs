//! What an inspection counts as its size. The limit itself needs a schema with
//! millions of combinations, see `tests/schema_memory.rs`.

use serde_json::json;

use super::*;

#[test]
fn a_field_counts_what_it_keeps_of_its_nodes() {
    let classification = SchemaClassification::new(json!({
        "allOf": [
            { KEYWORD: "wrong" },
            { KEYWORD: { "class": "opaque", "pii": ["/name/first"] } },
            {}
        ]
    }));

    let field = classification.field(classification.schema());

    let nodes = 4 * size_of::<&Node>();
    let issue = size_of::<IssueKind>() + "\"wrong\"".len();
    let path = 2 * size_of::<String>() + "name".len() + "first".len();
    let expected = nodes + issue + path;
    assert_eq!(field.issues.len(), 1);
    assert!(
        (expected..2 * expected).contains(&field.size()),
        "{} and not {expected}",
        field.size()
    );
}

/// Each of the 20 fields has its own schema and the 20 schemas for other names.
#[test]
fn an_inspection_counts_the_nodes_of_each_field() {
    let branches: Vec<Value> = (0..20)
        .map(|index| {
            json!({
                "additionalProperties": { KEYWORD: "public" },
                "properties": { format!("a{index}"): {} }
            })
        })
        .collect();
    let classification = SchemaClassification::new(json!({ "allOf": branches }));
    let mut inspector = Inspector::new(&classification);

    inspector.visit_all(classification.field(classification.schema()));

    // Once for the queue, and once for the list of the visited fields.
    let lists = 2 * 20 * 21 * size_of::<&Node>();
    assert!(inspector.size >= lists, "{}", inspector.size);
    assert_eq!(inspector.result, Inspection::default());
}
