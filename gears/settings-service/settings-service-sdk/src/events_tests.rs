#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::json;
use uuid::Uuid;

use super::{DeclarationChanged, SecretUsed, ValueChangeFailed, ValueChanged};

const CHANGE_SET: Uuid = Uuid::from_u128(0xc5);

#[test]
fn value_changed_has_the_wire_names_and_no_value() {
    let body = ValueChanged {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        actor: Some("a".to_owned()),
        actor_withheld: false,
        change_set_id: CHANGE_SET,
    };
    assert_eq!(
        serde_json::to_value(&body).unwrap(),
        json!({ "key": "k", "tenant": "t", "actor": "a", "change_set_id": CHANGE_SET }),
    );
}

#[test]
fn value_change_failed_has_the_wire_names() {
    let body = ValueChangeFailed {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        actor: Some("a".to_owned()),
        actor_withheld: false,
        reason: "r".to_owned(),
        change_set_id: CHANGE_SET,
    };
    assert_eq!(
        serde_json::to_value(&body).unwrap(),
        json!({
            "key": "k", "tenant": "t", "actor": "a", "reason": "r",
            "change_set_id": CHANGE_SET,
        }),
    );
}

#[test]
fn a_withheld_actor_is_absent_and_flagged_on_both_value_events() {
    let changed = ValueChanged {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        actor: None,
        actor_withheld: true,
        change_set_id: CHANGE_SET,
    };
    let wire = json!({
        "key": "k", "tenant": "t", "actor_withheld": true, "change_set_id": CHANGE_SET,
    });
    assert_eq!(serde_json::to_value(&changed).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<ValueChanged>(wire).unwrap(),
        changed
    );

    let failed = ValueChangeFailed {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        actor: None,
        actor_withheld: true,
        reason: "r".to_owned(),
        change_set_id: CHANGE_SET,
    };
    let wire = json!({
        "key": "k", "tenant": "t", "actor_withheld": true, "reason": "r",
        "change_set_id": CHANGE_SET,
    });
    assert_eq!(serde_json::to_value(&failed).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<ValueChangeFailed>(wire).unwrap(),
        failed
    );
}

#[test]
fn declaration_changed_and_secret_used_have_the_wire_names() {
    let declaration = DeclarationChanged {
        key: "k".to_owned(),
        actor: "m".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(&declaration).unwrap(),
        json!({ "key": "k", "actor": "m" }),
    );
    let secret = SecretUsed {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        resolving_service: "s".to_owned(),
        request_id: "r".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(&secret).unwrap(),
        json!({ "key": "k", "tenant": "t", "resolving_service": "s", "request_id": "r" }),
    );
}

#[test]
fn an_unknown_attribute_is_ignored_on_receipt() {
    let body: DeclarationChanged =
        serde_json::from_value(json!({ "key": "k", "actor": "m", "later": 1 })).unwrap();
    assert_eq!(body.key, "k");
}
