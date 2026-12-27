#![allow(clippy::expect_used, clippy::unwrap_used)]

use account_management_sdk::UserGroup;
use serde_json::{Map, Value, json};
use time::macros::datetime;
use uuid::Uuid;

use super::{KeyedOperation, RequestIdentity, StoredAnswer, name_the_key};
use crate::domain::error::{DomainError, UnfinishedChange};
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::deletion::model::DeletionResult;

const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0x1);
const USER: Uuid = Uuid::from_u128(0x2);

fn caller() -> AuditActor {
    AuditActor {
        subject_id: Uuid::from_u128(0xCAFE),
        subject_type: None,
        subject_tenant_id: TENANT,
    }
}

fn hash(operation: KeyedOperation, body: &Value, version: Option<i64>) -> [u8; 32] {
    RequestIdentity::new(caller(), operation, "key".to_owned(), body, version)
        .expect("a valid key")
        .payload_hash
}

// ---- Digest ---------------------------------------------------------------

#[test]
fn the_digest_does_not_depend_on_the_order_of_the_fields() {
    let object = |names: [&str; 3]| {
        let fields = names.map(|name| (name.to_owned(), json!({ "of": name })));
        Value::Object(fields.into_iter().collect::<Map<_, _>>())
    };
    let nested = |names| json!([{ "outer": object(names) }]);
    let of = |names| hash(KeyedOperation::RenameGroup(GROUP), &nested(names), None);

    assert_eq!(of(["a", "b", "c"]), of(["c", "a", "b"]));
}

/// `serde_json` keeps the order of the fields when any crate of the build
/// turns `preserve_order` on, so the digest must not rely on the default.
#[test]
fn the_canonical_form_is_sorted_at_every_level() {
    let body: Value = serde_json::from_str(r#"{"b":[{"d":1,"c":null}],"a":"x"}"#).expect("JSON");

    let text = super::canonical(&body).to_string();

    assert_eq!(text, r#"{"a":"x","b":[{"c":null,"d":1}]}"#);
}

#[test]
fn the_digest_differs_for_each_part_of_the_request() {
    let rename = KeyedOperation::RenameGroup(GROUP);
    let body = json!({ "name": "Admins" });
    let base = hash(rename, &body, Some(1));

    let others = [
        (
            "operation",
            hash(KeyedOperation::DeleteGroup(GROUP), &body, Some(1)),
        ),
        (
            "group",
            hash(KeyedOperation::RenameGroup(USER), &body, Some(1)),
        ),
        ("body", hash(rename, &json!({ "name": "admins" }), Some(1))),
        ("version", hash(rename, &body, Some(2))),
        ("no version", hash(rename, &body, None)),
    ];

    assert_eq!(hash(rename, &body, Some(1)), base);
    for (part, other) in others {
        assert_ne!(other, base, "{part}");
    }
}

// ---- Key and operation ----------------------------------------------------

#[test]
fn a_key_has_1_to_255_visible_ascii_characters() {
    let check = |key: &str| {
        let create = KeyedOperation::CreateGroup;
        RequestIdentity::new(caller(), create, key.to_owned(), &json!({}), None)
    };

    for good in ["k", "!~", "0b5c9f3e-8a37-4c0e", &"k".repeat(255)] {
        assert_eq!(check(good).expect(good).key, good);
    }
    for bad in [
        "",
        " ",
        "a b",
        "a\tb",
        "a\n",
        "a\u{7f}",
        "schl\u{fc}ssel",
        &"k".repeat(256),
    ] {
        let err = check(bad).expect_err(bad);
        assert!(
            matches!(err, DomainError::Validation { .. }),
            "{bad:?}: {err:?}"
        );
    }
}

/// Both are stored, and two replicas must agree on them.
#[test]
fn an_operation_is_stored_with_a_fixed_name_and_the_ids_of_its_request() {
    let (group_id, user_id) = (GROUP, USER);
    let member = format!("{GROUP}/{USER}");
    for (operation, name, target) in [
        (KeyedOperation::CreateGroup, "user_group_create", ""),
        (
            KeyedOperation::RenameGroup(GROUP),
            "user_group_update",
            &GROUP.to_string(),
        ),
        (
            KeyedOperation::DeleteGroup(GROUP),
            "user_group_delete",
            &GROUP.to_string(),
        ),
        (
            KeyedOperation::AddMember { group_id, user_id },
            "member_added",
            &member,
        ),
        (
            KeyedOperation::RemoveMember { group_id, user_id },
            "member_removed",
            &member,
        ),
    ] {
        assert_eq!((operation.name(), &*operation.target()), (name, target));
    }
}

// ---- Answer ---------------------------------------------------------------

fn group() -> UserGroup {
    UserGroup::new(GROUP, TENANT, "Admins")
        .with_version(3)
        .with_created_at(datetime!(2026-12-25 10:00:00.123456 UTC))
        .with_updated_at(datetime!(2026-12-25 11:00:00 UTC))
}

/// The format of the stored answers. They say nothing about REST: no status, no
/// header and no address.
#[test]
fn an_answer_is_stored_in_a_fixed_format() {
    let operation_id = Uuid::from_u128(0x3);
    let changed = json!({
        "group": {
            "id": GROUP,
            "tenant_id": TENANT,
            "name": "Admins",
            "state": "active",
            "version": 3,
            "created_at": "2026-12-25T10:00:00.123456Z",
            "updated_at": "2026-12-25T11:00:00Z",
        },
    });
    let deletion = |state: &str| json!({ "deletion": { state: { "operation_id": operation_id } } });

    for (answer, stored) in [
        (StoredAnswer::Group(group()), changed),
        (StoredAnswer::Member, json!("member")),
        (
            StoredAnswer::Deletion(DeletionResult::Unfinished { operation_id }),
            deletion("unfinished"),
        ),
        (
            StoredAnswer::Deletion(DeletionResult::Deleted { operation_id }),
            deletion("deleted"),
        ),
    ] {
        assert_eq!(serde_json::to_value(&answer).expect("JSON"), stored);
        let read: StoredAnswer = serde_json::from_value(stored).expect("an answer");
        assert_eq!(read, answer);
    }
}

/// Whoever looks for the defect learns what is stored, and not the name of the group.
#[test]
fn the_answer_to_another_request_is_an_internal_error_that_says_what_it_is() {
    let deletion = StoredAnswer::Deletion(DeletionResult::Deleted {
        operation_id: Uuid::from_u128(0x3),
    });
    for (refused, expected, found) in [
        (
            StoredAnswer::Member.into_group().map(drop),
            "a group",
            "a member",
        ),
        (
            deletion.into_member(),
            "a member",
            "the deletion of a group",
        ),
        (
            StoredAnswer::Group(group()).into_deletion().map(drop),
            "the deletion of a group",
            "a group",
        ),
    ] {
        let Err(DomainError::Internal { diagnostic, .. }) = refused else {
            panic!("{found}: {refused:?}");
        };
        assert_eq!(
            diagnostic,
            format!("the stored answer to a request about {expected} is about {found}")
        );
    }
}

// ── A lost answer ────────────────────────────────────────────────────

#[test]
fn only_an_unknown_outcome_names_the_key() {
    let unknown = name_the_key(DomainError::outcome_unknown());
    assert!(
        unknown.to_string().contains("`Idempotency-Key`"),
        "{unknown}"
    );
    assert_eq!(
        unknown.unfinished_change(),
        Some(UnfinishedChange::OutcomeUnknown)
    );

    let down = name_the_key(DomainError::service_unavailable("the store is down"));
    assert_eq!(
        down.to_string(),
        DomainError::service_unavailable("the store is down").to_string()
    );
}
