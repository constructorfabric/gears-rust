#![allow(clippy::expect_used, clippy::unwrap_used)]

use account_management_sdk::{UserGroup, UserGroupDeletion, UserGroupState};
use serde_json::{Map, Value, json};
use time::macros::datetime;
use uuid::Uuid;

use super::{
    RequestIdentity, StoredAnswer, Written, collection_path, deletion_path, group_path, member_path,
};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::deletion::model::{DeletionOutcome, GroupDeletion};

const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0x1);

fn caller() -> AuditActor {
    AuditActor {
        subject_id: Uuid::from_u128(0xCAFE),
        subject_type: None,
        subject_tenant_id: TENANT,
    }
}

fn identity(body: &Value, expected_version: Option<i64>) -> RequestIdentity {
    RequestIdentity::new(
        caller(),
        "PATCH",
        group_path(TENANT, GROUP),
        "key".to_owned(),
        body,
        expected_version,
    )
    .expect("a valid key")
}

fn hash(method: &'static str, path: String, body: &Value, version: Option<i64>) -> [u8; 32] {
    RequestIdentity::new(caller(), method, path, "key".to_owned(), body, version)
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

    let one = identity(&nested(["a", "b", "c"]), None);
    let other = identity(&nested(["c", "a", "b"]), None);

    assert_eq!(one.payload_hash, other.payload_hash);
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
    let path = || group_path(TENANT, GROUP);
    let body = json!({ "name": "Admins" });
    let base = hash("PATCH", path(), &body, Some(1));

    let others = [
        ("method", hash("DELETE", path(), &body, Some(1))),
        (
            "path",
            hash("PATCH", collection_path(TENANT), &body, Some(1)),
        ),
        (
            "body",
            hash("PATCH", path(), &json!({ "name": "admins" }), Some(1)),
        ),
        ("version", hash("PATCH", path(), &body, Some(2))),
        ("no version", hash("PATCH", path(), &body, None)),
    ];

    assert_eq!(hash("PATCH", path(), &body, Some(1)), base);
    for (part, other) in others {
        assert_ne!(other, base, "{part}");
    }
}

// ---- Key and path ---------------------------------------------------------

#[test]
fn a_key_has_1_to_255_visible_ascii_characters() {
    let check = |key: &str| {
        RequestIdentity::new(
            caller(),
            "POST",
            collection_path(TENANT),
            key.to_owned(),
            &json!({}),
            None,
        )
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

#[test]
fn a_target_path_is_the_rest_path_of_the_collection_the_group_or_the_member() {
    let tenant = "00000000-0000-0000-0000-00000000000a";
    let group = "00000000-0000-0000-0000-000000000001";
    let collection = format!("/account-management/v1/tenants/{tenant}/user-groups");

    assert_eq!(collection_path(TENANT), collection);
    assert_eq!(group_path(TENANT, GROUP), format!("{collection}/{group}"));
    let user = Uuid::from_u128(0x2);
    assert_eq!(
        member_path(TENANT, GROUP, user),
        format!("{collection}/{group}/members/{user}")
    );
}

#[test]
fn a_deletion_has_its_own_path() {
    let operation = Uuid::from_u128(0x3);
    assert_eq!(
        deletion_path(TENANT, operation),
        format!("/account-management/v1/tenants/{TENANT}/user-group-deletions/{operation}")
    );
}

// ---- Answer ---------------------------------------------------------------

fn group() -> UserGroup {
    UserGroup::new(
        GROUP,
        TENANT,
        "Admins".to_owned(),
        UserGroupState::Active,
        3,
        datetime!(2026-12-25 10:00:00.123456 UTC),
        datetime!(2026-12-25 11:00:00 UTC),
    )
}

#[test]
fn an_answer_carries_what_rest_sends() {
    let created = StoredAnswer::created(&group()).expect("answer");
    let changed = StoredAnswer::changed(&group()).expect("answer");

    assert_eq!(created.status, 201);
    assert_eq!(
        created.location.as_deref(),
        Some(group_path(TENANT, GROUP).as_str())
    );
    assert_eq!((changed.status, &changed.location), (200, &None));
    for answer in [created, changed] {
        assert_eq!(answer.etag.as_deref(), Some("\"3\""));
        assert_eq!(
            answer.body,
            Some(json!({
                "id": GROUP,
                "tenant_id": TENANT,
                "name": "Admins",
                "state": "active",
                "created_at": "2026-12-25T10:00:00.123456Z",
                "updated_at": "2026-12-25T11:00:00Z",
            }))
        );
    }
}

#[test]
fn the_sdk_gets_the_same_group_from_a_fresh_and_a_stored_answer() {
    let stored = StoredAnswer::created(&group()).expect("answer");

    let fresh = Written::Fresh(group()).into_group().expect("fresh");
    let replayed = Written::Replayed(stored).into_group().expect("replayed");

    assert_eq!(fresh, group());
    assert_eq!(replayed, group());
}

#[test]
fn an_answer_that_holds_no_group_is_an_internal_error() {
    let answer = StoredAnswer {
        body: Some(json!({ "id": GROUP })),
        ..StoredAnswer::no_content()
    };

    let err = Written::Replayed(answer)
        .into_group()
        .expect_err("no group");

    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
}

fn deletion(outcome: Option<DeletionOutcome>) -> GroupDeletion {
    GroupDeletion {
        operation_id: Uuid::from_u128(0x3),
        tenant_id: TENANT,
        group_id: GROUP,
        actor: caller(),
        correlation_id: Some("req-42".to_owned()),
        outcome,
    }
}

/// The body is the one of the address in `Location`. It says nothing about who
/// has asked.
#[test]
fn an_answer_about_a_deletion_that_is_not_over_says_where_to_look_and_when() {
    let deletion = deletion(None);
    let operation = deletion.operation_id;

    let answer = StoredAnswer::deletion_accepted(&deletion).expect("answer");

    let expected = StoredAnswer {
        status: 202,
        etag: None,
        location: Some(deletion_path(TENANT, operation)),
        retry_after: Some(30),
        body: Some(json!({
            "operation_id": operation,
            "group_id": GROUP,
            "outcome": "pending",
        })),
        deletion: Some(operation),
    };
    assert_eq!(answer, expected);
}

#[test]
fn the_sdk_gets_the_same_deletion_from_a_fresh_and_a_stored_answer() {
    let (pending, deleted) = (deletion(None), deletion(Some(DeletionOutcome::Deleted)));
    let accepted = StoredAnswer::deletion_accepted(&pending).expect("answer");
    let gone = StoredAnswer::group_deleted(deleted.operation_id);
    assert_eq!((gone.status, &gone.body), (204, &None));

    for (fresh, stored) in [(pending, accepted), (deleted, gone)] {
        let expected = UserGroupDeletion::from(&fresh);
        let fresh = Written::Fresh(fresh).into_deletion(GROUP);
        let replayed = Written::Replayed(stored).into_deletion(GROUP);
        assert_eq!(fresh.expect("fresh"), expected);
        assert_eq!(replayed.expect("replayed"), expected);
    }
}

#[test]
fn an_answer_that_names_no_deletion_is_an_internal_error() {
    let created = StoredAnswer::created(&group()).expect("answer");
    for answer in [StoredAnswer::no_content(), created] {
        let answer: Written<GroupDeletion> = Written::Replayed(answer);
        let err = answer.into_deletion(GROUP).expect_err("no deletion");
        assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
    }
}
