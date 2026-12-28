use zeroize::Zeroize;

use crate::{Pii, Secret};

#[test]
fn debug_hides_every_type() {
    assert_eq!(format!("{:?}", Pii::new(1990)), "[REDACTED]");
    assert_eq!(format!("{:#?}", Pii::new(vec!["maria"])), "[REDACTED]");
    assert_eq!(
        format!("{:?}", Some(Secret::new([7_u8; 4]))),
        "Some([REDACTED])"
    );
}

#[test]
fn the_value_can_be_read_on_purpose() {
    let year: Pii<u16> = 1990.into();

    assert_eq!(*year.expose(), 1990);
    assert_eq!(year.into_inner(), 1990);
    assert_eq!(Secret::new(vec![7_u8]).expose(), &[7]);
}

#[test]
fn personal_data_can_be_compared() {
    assert_eq!(Pii::new(1), Pii::new(1));
    assert_ne!(Pii::new(1), Pii::new(2));
}

#[test]
fn a_secret_is_wiped() {
    fn is_wiped_on_drop<T: zeroize::ZeroizeOnDrop>(_: &T) {}
    let mut key = Secret::new([7_u8; 4]);
    is_wiped_on_drop(&key);

    key.zeroize();

    assert_eq!(key.expose(), &[0; 4]);
}

mod serialization {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use zeroize::Zeroize;

    use crate::{Exposed, Pii, Secret};

    #[derive(Serialize, Deserialize, Zeroize)]
    struct Login {
        user: String,
        pin: u16,
    }

    /// The plain types have no `Serialize`: their documentation has `compile_fail`
    /// examples. So a field is either exposed or skipped.
    #[test]
    fn a_field_is_serialized_with_the_value_or_not_at_all() {
        #[derive(Serialize)]
        struct Holder {
            #[serde(skip_serializing)]
            year: Pii<u16>,
            no_year: Option<Exposed<Pii<u16>>>,
            shown_year: Exposed<Pii<u16>>,
            #[serde(skip_serializing)]
            login: Secret<Login>,
            shown_login: Exposed<Secret<Login>>,
        }
        let login = || Login {
            user: "maria".to_owned(),
            pin: 1234,
        };
        let holder = Holder {
            year: 1990.into(),
            no_year: None,
            shown_year: 1990.into(),
            login: login().into(),
            shown_login: login().into(),
        };

        assert_eq!(
            serde_json::to_value(&holder).unwrap(),
            json!({
                "no_year": null,
                "shown_year": 1990,
                "shown_login": { "user": "maria", "pin": 1234 }
            })
        );
        assert_eq!(*holder.year.expose(), 1990);
        assert_eq!(holder.login.expose().pin, 1234);
        assert_eq!(format!("{:?}", holder.shown_login), "[REDACTED]");
    }

    #[test]
    fn deserialize_reads_the_value_and_never_quotes_it() {
        let year: Exposed<Pii<u16>> = serde_json::from_value(json!(1990)).unwrap();
        assert_eq!(*year.expose(), 1990);

        for error in [
            serde_json::from_value::<Pii<u16>>(json!("maria")).unwrap_err(),
            serde_json::from_value::<Secret<u16>>(json!("maria")).unwrap_err(),
            serde_json::from_value::<Pii<Login>>(json!({ "user": "x", "pin": "maria" }))
                .unwrap_err(),
        ] {
            assert!(error.to_string().contains("details withheld"), "{error}");
            assert!(!error.to_string().contains("maria"), "{error}");
        }
    }

    /// `Value` and a type around a text accept every text.
    #[test]
    fn the_redacted_form_cannot_be_read_back() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Name(String);
        let redacted = || json!("[REDACTED]");

        assert!(serde_json::from_value::<Pii<Value>>(redacted()).is_err());
        assert!(serde_json::from_value::<Pii<Name>>(redacted()).is_err());
        assert!(serde_json::from_value::<Pii<u16>>(redacted()).is_err());
        assert!(serde_json::from_value::<Secret<String>>(redacted()).is_err());

        for text in ["", "[", "[REDACTED", "[REDACTED]]", "maria"] {
            let read: Pii<Name> = serde_json::from_value(json!(text)).unwrap();
            assert_eq!(read.expose().0, text);
        }
        for value in [
            json!(null),
            json!({}),
            json!(["[REDACTED]"]),
            json!({ "a": "[REDACTED]" }),
        ] {
            let read: Pii<Value> = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(read.expose(), &value);
        }
        let map: Pii<BTreeMap<String, u8>> = serde_json::from_value(json!({ "a": 1 })).unwrap();
        assert_eq!(map.expose()["a"], 1);
    }
}

#[test]
fn the_json_schema_has_the_class() {
    use serde_json::{Value, json};

    use crate::{Exposed, SecretString};

    #[derive(schemars::JsonSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Address {
        city: String,
    }
    #[derive(schemars::JsonSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Holder {
        year: Option<Pii<u16>>,
        address: Pii<Address>,
        shown: Exposed<Pii<Address>>,
        anything: Pii<Value>,
        key: Secret<Vec<u8>>,
        stricter: Pii<SecretString>,
    }

    let mark = json!({ "x-cf-data-classification": "pii" });
    let schema = schemars::schema_for!(Holder).to_value();
    let fields = &schema["properties"];

    assert_eq!(
        fields["year"],
        json!({
            "type": ["integer", "null"], "format": "uint16", "minimum": 0, "maximum": 65535,
            "x-cf-data-classification": "pii"
        })
    );
    assert_eq!(
        fields["address"],
        json!({
            "allOf": [{ "$ref": "#/$defs/Address" }, mark], "x-cf-data-classification": "pii"
        })
    );
    assert_eq!(fields["shown"], fields["address"]);
    assert_eq!(
        fields["anything"],
        json!({ "allOf": [mark], "x-cf-data-classification": "pii" })
    );
    assert_eq!(fields["key"]["x-cf-data-classification"], "secret");
    assert_eq!(
        fields["stricter"],
        json!({ "type": "string", "x-cf-data-classification": "secret" })
    );
}

/// The names of two components must differ, and every `$ref` must have a target.
#[cfg(feature = "utoipa")]
#[test]
fn the_openapi_schema_has_the_class() {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};
    use utoipa::{PartialSchema, ToSchema};

    use crate::Exposed;

    #[derive(ToSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Address {
        city: String,
    }
    #[derive(ToSchema)]
    #[expect(dead_code, reason = "only the schema is used")]
    struct Dto {
        year: Pii<u16>,
        shown_year: Exposed<Pii<u16>>,
        active: Exposed<Pii<bool>>,
        address: Option<Exposed<Pii<Address>>>,
        key: Secret<Vec<u8>>,
    }
    let mut components = Vec::new();
    Dto::schemas(&mut components);
    let components: BTreeMap<String, Value> = components
        .into_iter()
        .map(|(name, schema)| (name, serde_json::to_value(schema).unwrap()))
        .collect();
    let dto = serde_json::to_value(Dto::schema()).unwrap();
    let text = json!([components, dto]).to_string();

    for (name, class) in [
        ("Pii_u16", "pii"),
        ("Exposed_Pii_u16", "pii"),
        ("Exposed_Pii_bool", "pii"),
        ("Exposed_Pii_Address", "pii"),
        ("Secret_Vec_u8", "secret"),
    ] {
        assert_eq!(
            components[name]["x-cf-data-classification"], class,
            "{name}"
        );
    }

    for reference in text.split("#/components/schemas/").skip(1) {
        let name = reference.split('"').next().unwrap();
        assert!(components.contains_key(name), "{name} in {text}");
    }
}
