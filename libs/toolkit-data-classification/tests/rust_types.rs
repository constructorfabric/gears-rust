//! Marks on normal Rust types.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::ser::Error;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use toolkit_data_classification::{
    DataClass, Exposed, Issue, IssueKind, IssueLocation, KEYWORD, Pii, PiiString, Redacted,
    SchemaClassification, Secret, SecretString, classify, lint_schema,
};

#[derive(Serialize, JsonSchema)]
struct Contact {
    #[schemars(transform = classify::pii)]
    email: String,
    role: String,
}

fn contact() -> Contact {
    Contact {
        email: "maria@example.com".to_owned(),
        role: "admin".to_owned(),
    }
}

fn printed<T: Serialize + JsonSchema + 'static>(value: &T) -> Value {
    let display = Redacted::new(value).to_string();
    assert_eq!(display, format!("{:?}", Redacted::new(value)));
    serde_json::from_str(&display).unwrap_or(Value::String(display))
}

#[test]
fn a_log_shows_only_public_fields() {
    #[derive(Serialize, JsonSchema)]
    struct Account {
        id: u32,
        token: Exposed<SecretString>,
        owner: Contact,
        backup: Option<Exposed<Pii<Contact>>>,
        members: Vec<Contact>,
        by_name: HashMap<String, Contact>,
    }

    assert_eq!(
        printed(&Account {
            id: 1,
            token: "t-1".into(),
            owner: contact(),
            backup: Some(contact().into()),
            members: vec![contact()],
            by_name: HashMap::from([("a".to_owned(), contact())]),
        }),
        json!({
            "id": 1,
            "token": "[REDACTED]",
            "owner": { "email": "[REDACTED]", "role": "admin" },
            "backup": "[REDACTED]",
            "members": [{ "email": "[REDACTED]", "role": "admin" }],
            "by_name": { "a": { "email": "[REDACTED]", "role": "admin" } }
        })
    );
}

#[test]
fn fields_are_found_under_the_names_that_are_written() {
    #[derive(Serialize, serde::Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase")]
    struct Login {
        #[schemars(transform = classify::pii)]
        pass_word: String,
        #[serde(rename(serialize = "out", deserialize = "in"))]
        #[schemars(transform = classify::pii)]
        renamed: String,
        #[serde(skip_deserializing)]
        #[schemars(transform = classify::pii)]
        only_written: String,
    }

    assert_eq!(
        printed(&Login {
            pass_word: "a".to_owned(),
            renamed: "b".to_owned(),
            only_written: "c".to_owned(),
        }),
        json!({ "passWord": "[REDACTED]", "out": "[REDACTED]", "onlyWritten": "[REDACTED]" })
    );
}

#[test]
fn enums_and_wrappers_keep_their_marks() {
    #[derive(Serialize, JsonSchema)]
    enum Target {
        Person {
            #[schemars(transform = classify::pii)]
            email: String,
        },
        Server(String),
    }
    #[derive(Serialize, JsonSchema)]
    #[schemars(transform = classify::pii)]
    struct Phone(String);

    assert_eq!(
        printed(&vec![
            Target::Person {
                email: "a".to_owned()
            },
            Target::Server("s-1".to_owned())
        ]),
        json!([{ "Person": { "email": "[REDACTED]" } }, { "Server": "s-1" }])
    );
    assert_eq!(printed(&vec![Phone("1".to_owned())]), json!(["[REDACTED]"]));
}

/// The schema of an inlined type stands in the field itself, together with its
/// mark.
#[test]
fn a_field_cannot_weaken_the_class_of_its_type() {
    #[derive(Serialize, JsonSchema)]
    #[schemars(inline)]
    struct Key(Exposed<SecretString>);
    #[derive(Serialize, JsonSchema)]
    #[schemars(inline, transform = classify::opaque(&["/a"]))]
    struct Blob(Value);
    #[derive(Serialize, JsonSchema)]
    struct Holder {
        #[schemars(transform = classify::public)]
        public_key: Key,
        #[schemars(transform = classify::pii)]
        pii_key: Option<Key>,
        #[schemars(transform = classify::opaque(&["/a"]))]
        opaque_key: Key,
        #[schemars(transform = classify::public)]
        public_blob: Blob,
        #[schemars(transform = classify::opaque(&["/b"]))]
        blob: Blob,
        #[schemars(transform = classify::pii)]
        pii_blob: Blob,
    }
    let key = || Key("k".into());
    let blob = || Blob(json!({ "a": 1, "b": 2, "c": 3 }));
    let mut value = serde_json::to_value(Holder {
        public_key: key(),
        pii_key: Some(key()),
        opaque_key: key(),
        public_blob: blob(),
        blob: blob(),
        pii_blob: blob(),
    })
    .unwrap();
    let classification = SchemaClassification::of::<Holder>();

    classification
        .redact("", &mut value, DataClass::Pii, &Value::Null)
        .unwrap();
    assert_eq!(
        [
            &value["public_key"],
            &value["pii_key"],
            &value["opaque_key"]
        ],
        [&Value::Null; 3]
    );

    classification
        .redact("", &mut value, DataClass::Public, &Value::Null)
        .unwrap();
    assert_eq!(value["public_blob"], json!({ "a": null, "b": 2, "c": 3 }));
    assert_eq!(value["blob"], json!({ "a": null, "b": null, "c": 3 }));
    assert_eq!(value["pii_blob"], Value::Null);
}

/// A mark that cannot be read counts as `secret`. Another mark, of the field or of
/// the type, must not replace it.
#[test]
fn a_mark_that_cannot_be_read_is_not_replaced() {
    // A pointer starts with `/`. A text cannot be flattened, so its mark is not
    // also in an `allOf`.
    #[derive(Serialize, JsonSchema)]
    #[schemars(inline, transform = classify::opaque(&["a"]))]
    struct Broken(String);
    #[derive(Serialize, JsonSchema)]
    #[schemars(inline, transform = classify::pii)]
    struct Phone(String);
    #[derive(Serialize, JsonSchema)]
    #[schemars(inline, transform = classify::public)]
    struct Plain(Value);
    #[derive(Serialize, JsonSchema)]
    struct Holder {
        #[schemars(transform = classify::public)]
        public_broken: Broken,
        #[schemars(transform = classify::pii)]
        pii_broken: Broken,
        #[schemars(transform = classify::opaque(&["/a"]))]
        opaque_broken: Broken,
        #[schemars(transform = classify::opaque(&["a"]))]
        broken_phone: Phone,
        #[schemars(transform = classify::opaque(&["/a"]))]
        opaque_plain: Plain,
    }
    let fields = [
        "public_broken",
        "pii_broken",
        "opaque_broken",
        "broken_phone",
    ];
    let blob = || json!({ "a": 1, "b": 2 });
    let mut value = serde_json::to_value(Holder {
        public_broken: Broken("x".to_owned()),
        pii_broken: Broken("x".to_owned()),
        opaque_broken: Broken("x".to_owned()),
        broken_phone: Phone("1".to_owned()),
        opaque_plain: Plain(blob()),
    })
    .unwrap();
    let classification = SchemaClassification::of::<Holder>();

    classification
        .redact("", &mut value, DataClass::Pii, &Value::Null)
        .unwrap();

    for field in fields {
        assert_eq!(value[field], Value::Null, "{field}");
    }
    assert_eq!(value["opaque_plain"], blob());
    let mut invalid: Vec<_> = classification
        .inspect("")
        .issues
        .into_iter()
        .filter(|issue| matches!(issue.kind, IssueKind::InvalidMark(_)))
        .map(|issue| issue.location.as_str().to_owned())
        .collect();
    invalid.sort_unstable();
    assert_eq!(
        invalid,
        [
            "/broken_phone",
            "/opaque_broken",
            "/pii_broken",
            "/public_broken"
        ]
    );

    classification
        .redact("", &mut value, DataClass::Public, &Value::Null)
        .unwrap();
    assert_eq!(value["opaque_plain"], json!({ "a": null, "b": 2 }));
}

/// This documents a limit of `schemars`, see the README. If the test fails, the
/// limit is gone.
#[test]
fn a_mark_on_a_flattened_field_is_lost() {
    #[derive(Serialize, JsonSchema)]
    struct Plain {
        name: String,
    }
    #[derive(Serialize, JsonSchema)]
    struct Marked {
        #[serde(flatten)]
        #[schemars(transform = classify::pii)]
        lost: Plain,
        #[serde(flatten)]
        kept: Contact,
    }

    assert_eq!(
        printed(&Marked {
            lost: Plain {
                name: "Maria".to_owned()
            },
            kept: contact(),
        }),
        json!({ "name": "Maria", "email": "[REDACTED]", "role": "admin" })
    );
}

#[test]
fn a_value_that_cannot_be_serialized_does_not_reach_the_log() {
    #[derive(JsonSchema)]
    struct Broken;
    impl Serialize for Broken {
        fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(S::Error::custom("the value hunter2 is wrong"))
        }
    }

    let printed = Redacted::new(&Broken).to_string();

    assert!(printed.ends_with("Broken cannot be serialized>"));
    assert!(!printed.contains("hunter2"));
}

#[test]
fn a_mark_never_stands_next_to_a_ref() {
    #[derive(Serialize, JsonSchema)]
    struct Holder {
        /// `schemars` writes this text next to the `$ref`.
        #[schemars(transform = classify::pii)]
        marked: Contact,
        /// The same.
        typed: Pii<Contact>,
    }
    let schema = schemars::schema_for!(Holder).to_value();

    assert_eq!(lint_schema(&schema), []);
    for field in ["marked", "typed"] {
        assert_eq!(schema["properties"][field][KEYWORD], "pii");
        assert_eq!(
            schema["properties"][field]["allOf"],
            json!([{ "$ref": "#/$defs/Contact" }, { KEYWORD: "pii" }])
        );
    }
}

#[test]
fn types_do_not_share_a_classification() {
    #[derive(Serialize, JsonSchema)]
    struct Other {
        email: String,
    }

    for _ in 0..2 {
        assert_eq!(
            SchemaClassification::of::<Contact>().inspect("").strictest,
            DataClass::Pii
        );
        assert_eq!(
            SchemaClassification::of::<Other>().inspect("").strictest,
            DataClass::Public
        );
    }
}

/// `schemars` keeps only one keyword when it merges flattened types.
#[test]
fn flattened_types_with_different_classes_keep_the_strictest() {
    #[derive(Serialize, JsonSchema)]
    #[schemars(transform = classify::public)]
    struct Label {
        label: String,
    }
    #[derive(Serialize, JsonSchema)]
    #[schemars(transform = classify::pii)]
    struct Person {
        name: String,
    }
    #[derive(Serialize, JsonSchema, zeroize::Zeroize)]
    struct Token {
        token: String,
    }
    #[derive(Serialize, JsonSchema)]
    #[schemars(transform = classify::opaque(&["/email"]))]
    struct Extra(Value);
    #[derive(Serialize, JsonSchema)]
    struct Two<A, B> {
        #[serde(flatten)]
        a: A,
        #[serde(flatten)]
        b: B,
    }
    fn shown<A, B>(a: A, b: B, visible: DataClass) -> String
    where
        A: Serialize + JsonSchema + 'static,
        B: Serialize + JsonSchema + 'static,
    {
        let mut value = serde_json::to_value(Two { a, b }).unwrap();
        let classification = SchemaClassification::of::<Two<A, B>>();
        classification
            .redact("", &mut value, visible, &Value::Null)
            .unwrap();
        value.to_string()
    }
    let label = || Label {
        label: "l".to_owned(),
    };
    let person = || Person {
        name: "maria".to_owned(),
    };
    let token = || {
        Exposed::<Secret<Token>>::from(Token {
            token: "t-1".to_owned(),
        })
    };
    let typed_person = || Exposed::<Pii<Person>>::from(person());
    let extra = || Extra(json!({ "email": "maria" }));

    for text in [
        shown(label(), person(), DataClass::Public),
        shown(person(), label(), DataClass::Public),
        shown(label(), extra(), DataClass::Public),
        shown(extra(), label(), DataClass::Public),
        shown(person(), token(), DataClass::Pii),
        shown(token(), person(), DataClass::Pii),
        shown(label(), token(), DataClass::Pii),
        shown(typed_person(), token(), DataClass::Pii),
        shown(typed_person(), label(), DataClass::Public),
    ] {
        assert!(!text.contains("maria") && !text.contains("t-1"), "{text}");
    }
}

/// It fails and does not lose the fields without a warning.
#[test]
fn a_hidden_struct_cannot_be_flattened() {
    #[derive(Serialize)]
    struct Outer {
        #[serde(flatten)]
        contact: Pii<Contact>,
    }

    let error = serde_json::to_value(Outer {
        contact: contact().into(),
    })
    .unwrap_err();

    assert!(!error.to_string().contains("maria"), "{error}");
}

#[test]
fn the_types_mean_the_same_as_the_marks() {
    #[derive(JsonSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Typed {
        email: PiiString,
        old_email: Option<PiiString>,
        phones: Vec<PiiString>,
        birth_year: Option<Pii<u16>>,
        contact: Pii<Contact>,
        details: Exposed<Pii<Value>>,
    }
    #[derive(JsonSchema)]
    #[schemars(rename = "Typed")]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Marked {
        #[schemars(transform = classify::pii)]
        email: String,
        #[schemars(transform = classify::pii)]
        old_email: Option<String>,
        phones: Vec<Phone>,
        #[schemars(transform = classify::pii)]
        birth_year: Option<u16>,
        #[schemars(transform = classify::pii)]
        contact: Contact,
        #[schemars(transform = classify::pii)]
        details: Value,
    }
    #[derive(JsonSchema)]
    #[schemars(inline, transform = classify::pii)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Phone(String);

    let typed = schemars::schema_for!(Typed).to_value();

    assert_eq!(typed, schemars::schema_for!(Marked).to_value());
    assert_eq!(lint_schema(&typed), []);
    let inspection = SchemaClassification::of::<Typed>().inspect("");
    assert_eq!(inspection.unclassified, [""; 0]);
    assert_eq!(inspection.strictest, DataClass::Pii);
}

#[test]
fn a_mark_cannot_make_a_type_weaker() {
    #[derive(JsonSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Holder {
        #[schemars(transform = classify::public)]
        token: SecretString,
        #[schemars(transform = classify::pii)]
        key: Secret<Vec<u8>>,
    }
    let schema = schemars::schema_for!(Holder).to_value();

    assert_eq!(schema["properties"]["token"][KEYWORD], "secret");
    assert_eq!(schema["properties"]["key"][KEYWORD], "secret");
}

#[derive(Serialize, JsonSchema)]
struct Profile {
    id: u32,
    email: Exposed<PiiString>,
    /// Nobody asked to expose it.
    phone: PiiString,
    birth_year: Exposed<Pii<u16>>,
    token: SecretString,
}

fn profile() -> Profile {
    Profile {
        id: 1,
        email: "maria@example.com".into(),
        phone: "+1".into(),
        birth_year: 1990.into(),
        token: "t-1".into(),
    }
}

#[test]
fn an_answer_shows_what_the_reader_may_see() {
    let cases = [
        (
            DataClass::Public,
            json!({ "id": 1, "email": null, "phone": null, "birth_year": null, "token": null }),
        ),
        (
            DataClass::Pii,
            json!({
                "id": 1,
                "email": "maria@example.com",
                "phone": "[REDACTED]",
                "birth_year": 1990,
                "token": null
            }),
        ),
        // The type of a secret hides it, whatever the reader may see.
        (
            DataClass::Secret,
            json!({
                "id": 1,
                "email": "maria@example.com",
                "phone": "[REDACTED]",
                "birth_year": 1990,
                "token": "[REDACTED]"
            }),
        ),
    ];

    for (visible, expected) in cases {
        let profile = profile();
        let answer = Redacted::new(&profile)
            .visible_to(visible)
            .mask(Value::Null);
        assert_eq!(serde_json::to_value(answer).unwrap(), expected, "{visible}");
    }
}

#[test]
fn a_redacted_value_can_be_a_part_of_a_larger_one() {
    let error = json!({ "code": "conflict", "existing": Redacted::new(&contact()) });

    assert_eq!(
        error,
        json!({ "code": "conflict", "existing": { "email": "[REDACTED]", "role": "admin" } })
    );
}

/// `inspect` cannot list such a field, so nobody notices that it has no class.
#[test]
fn a_field_that_is_not_in_the_schema_is_hidden() {
    #[derive(Serialize, JsonSchema)]
    struct Account {
        id: u32,
        #[schemars(skip)]
        internal_note: String,
        nested: Nested,
    }
    #[derive(Serialize, JsonSchema)]
    struct Nested {
        #[schemars(skip)]
        owner: String,
        name: String,
    }
    let account = Account {
        id: 1,
        internal_note: "call maria".to_owned(),
        nested: Nested {
            owner: "maria".to_owned(),
            name: "n".to_owned(),
        },
    };

    assert_eq!(
        printed(&account),
        json!({
            "id": 1,
            "internal_note": "[REDACTED]",
            "nested": { "owner": "[REDACTED]", "name": "n" }
        })
    );
}

#[test]
fn a_field_with_free_content_is_not_hidden_as_undeclared() {
    #[derive(Serialize, JsonSchema)]
    struct Event {
        kind: String,
        details: Value,
        labels: HashMap<String, String>,
        #[serde(flatten)]
        extra: HashMap<String, Value>,
    }
    let extra = json!({ "more": { "b": 2 } });
    let event = Event {
        kind: "k".to_owned(),
        details: json!({ "a": 1 }),
        labels: HashMap::from([("env".to_owned(), "dev".to_owned())]),
        extra: serde_json::from_value(extra).unwrap(),
    };

    assert_eq!(
        printed(&event),
        json!({ "kind": "k", "details": { "a": 1 }, "labels": { "env": "dev" }, "more": { "b": 2 } })
    );
}

#[test]
fn the_error_of_a_failed_serialization_does_not_contain_the_value() {
    #[derive(JsonSchema)]
    struct Broken;
    impl Serialize for Broken {
        fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(S::Error::custom("the value hunter2 is wrong"))
        }
    }

    let error = serde_json::to_value(Redacted::new(&Broken)).unwrap_err();

    assert!(error.to_string().ends_with("Broken cannot be serialized"));
    assert!(!error.to_string().contains("hunter2"));
}

/// The table in the section "What happens to a value" of the guide
/// `docs/toolkit_unified_system/17_data_classification.md`.
#[test]
fn the_table_of_the_guide_is_right() {
    #[derive(Debug, Serialize, JsonSchema)]
    struct Fields {
        plain: String,
        #[schemars(transform = classify::pii)]
        pii_mark: String,
        pii: PiiString,
        pii_exposed: Exposed<PiiString>,
        pii_value: Pii<Value>,
        pii_value_exposed: Exposed<Pii<Value>>,
        secret: SecretString,
        secret_exposed: Exposed<SecretString>,
        secret_value: Secret<Vec<String>>,
        secret_value_exposed: Exposed<Secret<Vec<String>>>,
        #[schemars(transform = classify::opaque(&["/listed"]))]
        opaque: Value,
    }
    let fields = Fields {
        plain: "v".to_owned(),
        pii_mark: "v".to_owned(),
        pii: "v".into(),
        pii_exposed: "v".into(),
        pii_value: json!("v").into(),
        pii_value_exposed: json!("v").into(),
        secret: "v".into(),
        secret_exposed: "v".into(),
        secret_value: vec!["v".to_owned()].into(),
        secret_value_exposed: vec!["v".to_owned()].into(),
        opaque: json!({ "listed": "v" }),
    };
    let shown = |value: Value| {
        let mut names: Vec<_> = value
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, value)| value.to_string().contains("\"v\""))
            .map(|(name, _)| name.clone())
            .collect();
        names.sort_unstable();
        names
    };

    // Each field for itself: the text of a whole struct is not a stable format.
    let hidden = [
        format!("{:?}", fields.pii),
        format!("{:?}", fields.pii_exposed),
        format!("{:?}", fields.pii_value),
        format!("{:?}", fields.pii_value_exposed),
        format!("{:?}", fields.secret),
        format!("{:?}", fields.secret_exposed),
        format!("{:?}", fields.secret_value),
        format!("{:?}", fields.secret_value_exposed),
    ];
    assert!(hidden.iter().all(|text| text == "[REDACTED]"), "{hidden:?}");
    assert_eq!(format!("{fields:?}").matches("[REDACTED]").count(), 8);
    assert_eq!(format!("{:?}", fields.pii_mark), "\"v\"");
    assert_eq!(
        shown(serde_json::to_value(&fields).unwrap()),
        [
            "opaque",
            "pii_exposed",
            "pii_mark",
            "pii_value_exposed",
            "plain",
            "secret_exposed",
            "secret_value_exposed"
        ]
    );
    let redacted = Redacted::new(&fields);
    assert_eq!(shown(serde_json::to_value(&redacted).unwrap()), ["plain"]);
    assert_eq!(
        shown(serde_json::to_value(redacted.visible_to(DataClass::Pii)).unwrap()),
        [
            "opaque",
            "pii_exposed",
            "pii_mark",
            "pii_value_exposed",
            "plain"
        ]
    );
}

/// `serde` leaves the element out, so the others have another index than in the
/// schema.
#[test]
fn a_tuple_with_a_missing_element_is_hidden() {
    #[derive(Serialize, JsonSchema)]
    struct Pair(
        #[serde(skip_serializing_if = "Option::is_none")] Option<u32>,
        #[schemars(transform = classify::pii)] String,
    );
    #[derive(Serialize, JsonSchema)]
    struct Skipped(#[schemars(skip)] String, String);
    #[derive(Serialize, JsonSchema)]
    enum Variant {
        Token(
            #[serde(skip_serializing_if = "Option::is_none")] Option<u32>,
            Exposed<SecretString>,
        ),
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(untagged)]
    enum Untagged {
        Pair(Pair),
        #[expect(dead_code, reason = "only the schema is used")]
        One((u32,)),
    }

    assert_eq!(
        printed(&Pair(Some(1), "maria".to_owned())),
        json!([1, "[REDACTED]"])
    );
    assert_eq!(
        printed(&Pair(None, "maria".to_owned())),
        json!("[REDACTED]")
    );
    assert_eq!(
        printed(&Skipped("maria".to_owned(), "b".to_owned())),
        json!("[REDACTED]")
    );
    assert_eq!(
        printed(&Variant::Token(None, "t-1".into())),
        json!({ "Token": "[REDACTED]" })
    );
    assert_eq!(
        printed(&Untagged::Pair(Pair(None, "maria".to_owned()))),
        json!("[REDACTED]")
    );
}

#[test]
fn a_value_that_differs_from_the_schema_is_hidden() {
    #[derive(Serialize, JsonSchema)]
    struct OnlySkipped {
        #[schemars(skip)]
        token: String,
    }
    #[derive(Serialize, JsonSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    enum State {
        On,
        Off,
        #[schemars(skip)]
        By {
            email: String,
        },
    }
    #[derive(Serialize, JsonSchema)]
    struct Replaced {
        #[schemars(with = "String")]
        owner: Contact,
    }

    assert_eq!(
        printed(&OnlySkipped {
            token: "t-1".to_owned()
        }),
        json!({ "token": "[REDACTED]" })
    );
    assert_eq!(printed(&State::On), json!("On"));
    assert_eq!(
        printed(&State::By {
            email: "maria".to_owned()
        }),
        json!("[REDACTED]")
    );
    assert_eq!(
        printed(&Replaced { owner: contact() }),
        json!({ "owner": "[REDACTED]" })
    );
}

#[test]
fn lint_finds_a_value_in_the_default_of_a_hidden_field() {
    #[derive(Serialize, JsonSchema)]
    #[serde(default)]
    struct Config {
        host: String,
        password: Exposed<SecretString>,
        empty: Exposed<SecretString>,
        hidden: SecretString,
    }
    impl Default for Config {
        fn default() -> Self {
            Self {
                host: "localhost".to_owned(),
                password: "p-123".into(),
                empty: "".into(),
                hidden: "p-123".into(),
            }
        }
    }

    let issues = lint_schema(&schemars::schema_for!(Config).to_value());

    assert_eq!(
        issues,
        [Issue {
            location: IssueLocation::Schema("/properties/password".to_owned()),
            kind: IssueKind::DefaultWithValue
        }]
    );
}

/// Nobody could classify the fields of a variant that is not in the schema.
#[test]
fn redacted_hides_a_variant_that_is_not_in_the_schema() {
    #[derive(Serialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Target {
        Host {
            address: String,
        },
        #[schemars(skip)]
        Mail {
            address: String,
        },
    }
    #[derive(Serialize, JsonSchema)]
    enum Level {
        Low,
        #[schemars(skip)]
        Hidden,
    }
    #[derive(Serialize, JsonSchema)]
    struct Event {
        target: Target,
        level: Level,
    }
    let log =
        |target, level| serde_json::to_value(Redacted::new(&Event { target, level })).unwrap();

    assert_eq!(
        log(
            Target::Host {
                address: "a".into()
            },
            Level::Low
        ),
        json!({ "target": { "kind": "Host", "address": "a" }, "level": "Low" })
    );
    assert_eq!(
        log(
            Target::Mail {
                address: "maria".into()
            },
            Level::Hidden
        ),
        json!({ "target": "[REDACTED]", "level": "[REDACTED]" })
    );
}

/// An enum can have a variant that allows everything.
#[test]
fn redacted_shows_a_public_variant_with_free_content() {
    use std::collections::BTreeMap;

    #[derive(Serialize, JsonSchema)]
    #[serde(tag = "type", content = "value")]
    enum Setting {
        Text(String),
        Json(Value),
        Personal(Exposed<Pii<u8>>),
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        a: u8,
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(tag = "type")]
    enum Event {
        Created { id: u8 },
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(untagged)]
    enum Known<T> {
        Yes(T),
        No(BTreeMap<String, Value>),
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(untagged)]
    enum Any {
        Known(Strict),
        Other(Value),
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(tag = "type", content = "value")]
    #[expect(dead_code, reason = "only the schema is used")]
    enum Content {
        Empty,
        Yes(bool),
        Range(u8, u8),
        Set(Vec<u8>),
        Json(Value),
    }
    #[derive(Serialize, JsonSchema)]
    #[serde(untagged)]
    enum Shape {
        Point(f64, f64),
        Line(Vec<f64>),
    }
    fn assert_visible<T: Serialize + JsonSchema + 'static>(value: &T) {
        assert_eq!(
            serde_json::to_value(Redacted::new(value)).unwrap(),
            serde_json::to_value(value).unwrap()
        );
    }
    let free = || {
        BTreeMap::from([
            ("type".to_owned(), json!("new")),
            ("n".to_owned(), json!(1)),
        ])
    };

    assert_visible(&Known::Yes(Strict { a: 1 }));
    assert_visible(&Known::<Strict>::No(free()));
    assert_visible(&Known::Yes(Event::Created { id: 1 }));
    assert_visible(&Known::<Event>::No(free()));
    assert_visible(&Any::Known(Strict { a: 1 }));
    assert_visible(&Any::Other(json!("x")));
    assert_visible(&Any::Other(json!({ "x": 1 })));
    assert_visible(&Content::Json(json!({ "a": 1 })));
    assert_visible(&Content::Set(vec![1, 2, 3]));
    assert_visible(&Content::Range(1, 2));
    assert_visible(&Shape::Point(1.0, 2.0));
    assert_visible(&Shape::Line(vec![1.0, 2.0, 3.0]));

    // A class in one variant still counts for all of them.
    let hidden = json!("[REDACTED]");
    for setting in [
        Setting::Text("a".into()),
        Setting::Json(json!({ "a": 1 })),
        Setting::Personal(7.into()),
    ] {
        let log = serde_json::to_value(Redacted::new(&setting)).unwrap();
        assert_eq!(log["value"], hidden);
    }
}
