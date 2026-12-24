//! Rendering rules: masking, recency, the review pair and the state tag.

use serde_json::json;
use settings_service_sdk::EffectiveSource;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ABSENT_STATE_TAG, Reader, mask, render};
use crate::domain::metric_labels::ScopeClass;
use crate::domain::resolution::cache::tests_entry;
use crate::domain::resolution::{EffectiveValue, MASK_TOKEN, OwnRow, TrailEntry};

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(seconds).expect("in range")
}

fn effective(classification: &str) -> EffectiveValue {
    EffectiveValue {
        value: json!("hello"),
        source: EffectiveSource::Inherited,
        source_scope: Some("/".to_owned()),
        fallback: json!("hello"),
        fallback_source: EffectiveSource::Inherited,
        fallback_scope: Some("/".to_owned()),
        trail: vec![TrailEntry {
            tenant_id: Uuid::nil(),
            scope: "/".to_owned(),
            has_override: true,
            provided_value: true,
            needs_review: false,
            set_by: Some("root-admin".to_owned()),
            set_by_tenant: None,
            last_change_at: Some(at(200)),
        }],
        scope_class: ScopeClass::Cascading,
        data_classification: classification.to_owned(),
        declaration_last_change_at: at(100),
        resolved_row_last_change_at: Some(at(200)),
        ..tests_entry("k", Uuid::new_v4())
    }
}

#[test]
fn secret_is_always_masked_pii_only_without_the_entitlement_public_never() {
    assert_eq!(mask(&json!("x"), "secret", true), (json!(MASK_TOKEN), true));
    assert_eq!(mask(&json!("x"), "pii", false), (json!(MASK_TOKEN), true));
    assert_eq!(mask(&json!("x"), "pii", true), (json!("x"), false));
    assert_eq!(mask(&json!("x"), "public", false), (json!("x"), false));
}

#[test]
fn the_fallback_is_masked_by_the_one_decision_made_for_the_value() {
    // A row with its own override: the value is its own, the fallback the
    // parent's. Whatever the rule says for the value, it says for both.
    let with_own = |classification: &str| {
        let mut e = effective(classification);
        e.value = json!("own");
        e.source = EffectiveSource::OwnOverride;
        e.fallback = json!("parent");
        e
    };
    let secret = render(&with_own("secret"), true, Reader::Platform, &[]);
    assert_eq!(
        (secret.value, secret.fallback),
        (json!(MASK_TOKEN), json!(MASK_TOKEN))
    );
    assert!(secret.masked);

    let pii_hidden = render(&with_own("pii"), false, Reader::Platform, &[]);
    assert_eq!(
        (pii_hidden.value, pii_hidden.fallback),
        (json!(MASK_TOKEN), json!(MASK_TOKEN))
    );
    assert!(pii_hidden.masked);

    let pii_shown = render(&with_own("pii"), true, Reader::Platform, &[]);
    assert_eq!(
        (pii_shown.value, pii_shown.fallback),
        (json!("own"), json!("parent"))
    );
    assert!(!pii_shown.masked);

    let public = render(&with_own("public"), false, Reader::Platform, &[]);
    assert_eq!(
        (public.value, public.fallback),
        (json!("own"), json!("parent"))
    );
    assert_eq!(public.fallback_source, "inherited");
    assert_eq!(public.fallback_scope.as_deref(), Some("/"));
    assert!(!public.masked);
}

#[test]
fn recency_is_the_later_of_the_declaration_and_the_resolved_row() {
    let dto = render(&effective("public"), false, Reader::Platform, &[]);
    assert_eq!(dto.last_change_at, "1970-01-01T00:03:20Z");

    let mut older_row = effective("public");
    older_row.resolved_row_last_change_at = Some(at(50));
    assert_eq!(
        render(&older_row, false, Reader::Platform, &[]).last_change_at,
        "1970-01-01T00:01:40Z"
    );

    let mut default = effective("public");
    default.resolved_row_last_change_at = None;
    assert_eq!(
        render(&default, false, Reader::Platform, &[]).last_change_at,
        "1970-01-01T00:01:40Z"
    );
}

#[test]
fn the_review_pair_appears_only_when_the_own_row_is_flagged_and_the_tag_follows_the_row() {
    let plain = render(&effective("public"), false, Reader::Platform, &[]);
    assert_eq!(
        (plain.needs_review, plain.needs_review_detail),
        (None, None)
    );
    assert_eq!(
        plain.etag, ABSENT_STATE_TAG,
        "no own row: the absent-state tag"
    );

    let mut flagged = effective("public");
    flagged.own_row = Some(OwnRow {
        needs_review: true,
        needs_review_detail: Some("no longer a boolean".to_owned()),
        last_change_at: at(300),
        updated_at: at(300),
    });
    let dto = render(&flagged, false, Reader::Platform, &[]);
    assert_eq!(dto.needs_review, Some(true));
    assert_eq!(
        dto.needs_review_detail.as_deref(),
        Some("no longer a boolean")
    );
    assert_eq!(dto.etag, at(300).unix_timestamp_nanos().to_string());
    assert_eq!(
        dto.value,
        json!("hello"),
        "the fallthrough value is served beside the flag"
    );
}

#[test]
fn the_administrative_trail_keeps_setter_identity_and_time() {
    let dto = render(&effective("public"), true, Reader::Platform, &[]);
    assert_eq!(
        dto.inheritance_trail[0].set_by.as_deref(),
        Some("root-admin")
    );
    // Without the entitlement the entry stays, but not who set it.
    let masked = render(&effective("public"), false, Reader::Platform, &[]);
    assert_eq!(
        masked.inheritance_trail[0].set_by.as_deref(),
        Some(MASK_TOKEN)
    );
    assert_eq!(
        dto.inheritance_trail[0].last_change_at.as_deref(),
        Some("1970-01-01T00:03:20Z")
    );
    assert_eq!(dto.source, "inherited");
}

mod history {
    use serde_json::json;
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::api::rest::setting_dto::{AuditRecordDto, Reader, render_record};
    use crate::audit::{
        ActorClassification, AuditOperation, AuditOutcome, AuditValue, StoredAuditRecord,
    };
    use crate::domain::resolution::MASK_TOKEN;
    use crate::infra::actor_names::ActorName;

    fn record(actor: ActorClassification) -> StoredAuditRecord {
        StoredAuditRecord {
            id: Uuid::nil(),
            declaration_key: "k".to_owned(),
            tenant_id: Some(Uuid::nil()),
            operation: AuditOperation::Change,
            actor: "admin@acme".to_owned(),
            actor_classification: actor,
            actor_tenant_id: None,
            pre_image: Some(AuditValue::Clear(json!("old"))),
            post_image: Some(AuditValue::Masked),
            outcome: AuditOutcome::Success,
            request_id: "r".to_owned(),
            change_set_id: None,
            occurred_at: OffsetDateTime::UNIX_EPOCH,
            retain_until: None,
            change_ref: None,
            detail: None,
            instance_id: None,
            instance_label: None,
        }
    }

    #[test]
    fn a_pii_actor_is_masked_without_the_entitlement_and_shown_with_it() {
        let hidden = render_record(
            &record(ActorClassification::Pii),
            &[],
            false,
            false,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(
            (hidden.actor.as_str(), hidden.actor_masked),
            (MASK_TOKEN, true)
        );
        let shown = render_record(
            &record(ActorClassification::Pii),
            &[],
            false,
            true,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(
            (shown.actor.as_str(), shown.actor_masked),
            ("admin@acme", false)
        );
        let module = render_record(
            &record(ActorClassification::Public),
            &[],
            false,
            false,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(module.actor, "admin@acme");
    }

    #[test]
    fn an_attached_pii_report_actor_is_masked_without_the_entitlement_and_shown_with_it() {
        let mut report = record(ActorClassification::Pii);
        report.operation = AuditOperation::Activation;
        report.actor = "consumer@acme".to_owned();
        report.change_ref = Some(Uuid::nil());
        // The listed record's own actor is public, so only the attached
        // report's actor can ask for the entitlement.
        let listed = record(ActorClassification::Public);
        let hidden = render_record(
            &listed,
            std::slice::from_ref(&report),
            false,
            false,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(hidden.activations.len(), 1);
        assert_eq!(hidden.activations[0].actor, MASK_TOKEN);
        let shown = render_record(
            &listed,
            std::slice::from_ref(&report),
            false,
            true,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(shown.activations[0].actor, "consumer@acme");
    }

    #[test]
    fn recorded_values_follow_the_setting_classification_and_secrets_stay_masked() {
        let public = render_record(
            &record(ActorClassification::Public),
            &[],
            false,
            false,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(public.pre_value, Some(json!("old")));
        assert_eq!(
            public.post_value,
            Some(json!(MASK_TOKEN)),
            "recorded masked, shown masked"
        );
        assert!(!public.values_masked);

        let pii = render_record(
            &record(ActorClassification::Public),
            &[],
            true,
            false,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(pii.pre_value, Some(json!(MASK_TOKEN)));
        assert!(pii.values_masked);
        let entitled = render_record(
            &record(ActorClassification::Public),
            &[],
            true,
            true,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(entitled.pre_value, Some(json!("old")));
    }

    /// Every status the resolver can answer, with the name it carries.
    fn every_name() -> [(ActorName, &'static str, Option<&'static str>); 7] {
        [
            (
                ActorName::Resolved("Ann".to_owned()),
                "resolved",
                Some("Ann"),
            ),
            (ActorName::System, "system", Some("System")),
            (ActorName::Masked, "masked", None),
            (ActorName::Module, "module", None),
            (ActorName::NotRecorded, "not_recorded", None),
            (ActorName::Unavailable, "unavailable", None),
            (ActorName::Unknown, "unknown", None),
        ]
    }

    #[test]
    fn each_status_is_on_the_wire_and_the_name_key_only_with_a_name() {
        for (name, status, shown) in every_name() {
            let mut dto = render_record(
                &record(ActorClassification::Public),
                &[],
                false,
                true,
                true,
                Reader::Platform,
                &|_| true,
            );
            dto.name_actor(name);
            let wire = serde_json::to_value(&dto).expect("a record serializes");
            let object = wire.as_object().expect("an object");
            assert_eq!(object["actor_name_status"], json!(status));
            match shown {
                Some(shown) => assert_eq!(object["actor_name"], json!(shown), "{status}"),
                None => assert!(!object.contains_key("actor_name"), "{status}: {wire}"),
            }
        }
    }

    #[test]
    fn a_masked_record_reads_masked_before_and_after_any_answer() {
        // Masked for the entitlement, and withheld by the boundary.
        for (may_read_pii, actor_shown) in [(false, true), (true, false), (false, false)] {
            let rendered = render_record(
                &record(ActorClassification::Pii),
                &[],
                false,
                may_read_pii,
                actor_shown,
                Reader::Platform,
                &|_| true,
            );
            assert!(rendered.actor_masked);
            assert_eq!(rendered.actor_name_status, "masked");
            assert_eq!(rendered.actor_name, None);
            // Whatever a resolver answers, a masked record takes no name.
            for (name, _, _) in every_name() {
                let mut dto = rendered.clone();
                dto.name_actor(name);
                assert_eq!(dto.actor_name_status, "masked");
                assert_eq!(dto.actor_name, None);
                let wire = serde_json::to_value(&dto).expect("a record serializes");
                assert!(wire.get("actor_name").is_none(), "{wire}");
            }
        }
    }

    #[test]
    fn an_unmasked_record_without_an_answer_carries_no_name() {
        let dto = render_record(
            &record(ActorClassification::Public),
            &[],
            false,
            true,
            true,
            Reader::Platform,
            &|_| true,
        );
        assert_eq!(dto.actor_name_status, "unavailable");
        assert_eq!(dto.actor_name, None);
    }

    #[test]
    fn a_definition_record_has_no_tenant_key() {
        let mut definition = record(ActorClassification::Public);
        definition.tenant_id = None;
        let wire = serde_json::to_value(render_record(
            &definition,
            &[],
            false,
            true,
            true,
            Reader::Platform,
            &|_| true,
        ))
        .expect("a record serializes");
        assert!(wire.get("tenant_id").is_none(), "{wire}");
        let scoped = serde_json::to_value(render_record(
            &record(ActorClassification::Public),
            &[],
            false,
            true,
            true,
            Reader::Platform,
            &|_| true,
        ))
        .expect("a record serializes");
        assert_eq!(scoped["tenant_id"], json!(Uuid::nil().to_string()));
    }

    #[test]
    fn the_schema_spells_the_status_as_an_open_string_and_the_name_as_optional() {
        use utoipa::PartialSchema;
        let schema = serde_json::to_value(AuditRecordDto::schema()).expect("a schema serializes");
        let status = &schema["properties"]["actor_name_status"];
        assert_eq!(status["type"], json!("string"), "{status}");
        assert!(status.get("enum").is_none(), "an open string: {status}");
        // The doc comment's line breaks are not part of a value's spelling.
        let described = status["description"]
            .as_str()
            .expect("a description")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for (_, value, _) in every_name() {
            assert!(described.contains(&format!("`{value}`")), "{value}");
        }
        let required: Vec<&str> = schema["required"]
            .as_array()
            .expect("required fields")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"actor_name_status"), "{required:?}");
        assert!(!required.contains(&"actor_name"), "{required:?}");
        assert!(!required.contains(&"tenant_id"), "{required:?}");
    }
}

mod browse_entry {
    use serde_json::json;
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::api::rest::setting_dto::{ReviewItemDto, SettingItemDto, render_flagged};
    use crate::domain::error::DomainError;
    use crate::domain::resolution::MASK_TOKEN;
    use crate::domain::value::StoredValue;

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(seconds).expect("in range")
    }

    fn stored(classification: &str, tenant: Uuid) -> StoredValue {
        StoredValue {
            id: Uuid::nil(),
            declaration_id: Uuid::nil(),
            tenant_id: tenant,
            value: Some(json!("kept")),
            secret_ref: None,
            data_classification: classification.to_owned(),
            needs_review: true,
            needs_review_detail: Some("no longer a port".to_owned()),
            last_change_at: at(200),
            updated_at: at(300),
            set_by: "tenant-admin".to_owned(),
            set_by_tenant: None,
        }
    }

    #[test]
    fn a_key_that_could_not_be_resolved_carries_its_own_outcome() {
        // The browse page answers per key: one unreadable setting must not
        // fail the page, or a single retired declaration empties the screen.
        let cases = [
            (
                DomainError::NotFound {
                    resource: "declaration",
                },
                "not_found",
            ),
            (
                DomainError::Retired {
                    key: "k".to_owned(),
                },
                "retired",
            ),
            (
                DomainError::Unavailable {
                    detail: "registry down".to_owned(),
                },
                "unavailable",
            ),
            (
                DomainError::Conflict {
                    detail: "unexpected".to_owned(),
                },
                "error",
            ),
        ];

        for (err, expected) in cases {
            let item = SettingItemDto::failed("k", &err);
            assert_eq!(item.outcome, expected);
            assert_eq!(item.key, "k");
            assert!(item.effective.is_none());
            assert!(item.detail.is_some(), "the entry says why");
        }
    }

    #[test]
    fn an_internal_fault_in_a_browse_entry_says_so_and_nothing_more() {
        let err = DomainError::Internal {
            diagnostic: "postgres at 10.0.0.5:5432 refused the connection".to_owned(),
        };
        let item = SettingItemDto::failed("k", &err);
        assert_eq!(item.outcome, "error");
        assert_eq!(item.detail.as_deref(), Some("internal error"));
    }

    #[test]
    fn a_requested_key_with_no_declaration_reads_as_not_found() {
        let item = SettingItemDto::not_found("absent.v1~");
        assert_eq!(item.outcome, "not_found");
        assert_eq!(item.key, "absent.v1~");
    }

    #[test]
    fn mode_is_a_tag_added_to_an_entry_not_a_field_of_its_own_shape() {
        // Every page carries every setting; the client groups by this tag. An
        // entry that never got one omits it rather than guessing a default.
        let untagged = SettingItemDto::not_found("k");
        assert_eq!(untagged.mode, None);
        let wire = serde_json::to_value(&untagged).expect("serializes");
        assert!(wire.get("mode").is_none(), "{wire}");

        let tagged = SettingItemDto::not_found("k").with_mode("advanced");
        assert_eq!(tagged.mode.as_deref(), Some("advanced"));
        assert_eq!(tagged.outcome, "not_found", "the tag changes nothing else");
    }

    /// The wire shapes' source, read at compile time.
    const SOURCE: &str = include_str!("setting_dto.rs");

    #[test]
    fn a_setting_item_has_no_flagged_field_and_no_needs_review_outcome() {
        // The flagged-row item is retired: a flagged own override is reported
        // on the resolved item, through `needs_review` and its detail, and the
        // rows themselves are the review listing's. The wire shape of an item
        // carries neither the key nor the outcome that belonged to it.
        let wire = serde_json::to_value(SettingItemDto::not_found("k")).expect("serializes");
        assert!(wire.get("flagged").is_none(), "{wire}");
        assert_ne!(wire["outcome"], json!("needs_review"), "{wire}");

        // The type itself is the other half: nothing here can construct one.
        for retired in [
            "pub flagged:",
            "pub fn flagged(",
            "\"needs_review\".to_owned()",
        ] {
            assert!(
                !SOURCE.contains(retired),
                "`{retired}` belongs to the retired outcome"
            );
        }
    }

    #[test]
    fn a_review_item_serializes_the_row_and_omits_a_display_name_it_has_not_got() {
        let tenant = Uuid::from_u128(4);
        let item = ReviewItemDto {
            key: "k".to_owned(),
            display_name: None,
            mode: "standard".to_owned(),
            tenant_id: tenant,
            scope: format!("/tenants/{tenant}"),
            value: json!("kept"),
            masked: false,
            needs_review_detail: Some("no longer a port".to_owned()),
            last_change_at: "1970-01-01T00:03:20Z".to_owned(),
            set_by: "tenant-admin".to_owned(),
            set_by_withheld: false,
            etag: "200000000000".to_owned(),
        };

        let wire = serde_json::to_value(&item).expect("serializes");
        assert_eq!(
            wire,
            json!({
                "key": "k",
                "mode": "standard",
                "tenant_id": tenant.to_string(),
                "scope": format!("/tenants/{tenant}"),
                "value": "kept",
                "masked": false,
                "needs_review_detail": "no longer a port",
                "last_change_at": "1970-01-01T00:03:20Z",
                "set_by": "tenant-admin",
                "etag": "200000000000",
            }),
            "exactly the row's fields, and no `display_name` while it is unset"
        );

        let labelled = ReviewItemDto {
            display_name: Some("Minimum TLS version".to_owned()),
            ..item
        };
        let wire = serde_json::to_value(&labelled).expect("serializes");
        assert_eq!(wire["display_name"], json!("Minimum TLS version"), "{wire}");
    }

    #[test]
    fn a_flagged_override_is_masked_and_keeps_why_it_was_flagged() {
        let tenant = Uuid::from_u128(4);
        let root = Uuid::from_u128(1);

        let shown = render_flagged("k", "standard", &stored("public", tenant), root, true, true);
        assert_eq!(shown.value, json!("kept"));
        assert!(!shown.masked);
        assert_eq!(
            render_flagged(
                "k",
                "standard",
                &stored("public", tenant),
                root,
                false,
                true
            )
            .set_by,
            MASK_TOKEN,
            "the setter is masked without the entitlement"
        );
        assert_eq!(
            shown.needs_review_detail.as_deref(),
            Some("no longer a port")
        );
        assert_eq!(shown.set_by, "tenant-admin");
        assert_eq!(shown.last_change_at, "1970-01-01T00:03:20Z");
        // The value state tag (`last_change_at`), not `updated_at`: a flag moves
        // the latter alone, and a correction must pass the write's check.
        assert_eq!(shown.etag, at(200).unix_timestamp_nanos().to_string());

        // A flagged secret is still a secret: the review listing shows that
        // one exists and needs attention, never what it holds.
        let secret = render_flagged("k", "standard", &stored("secret", tenant), root, true, true);
        assert_eq!(secret.value, json!(MASK_TOKEN));
        assert!(secret.masked);
        assert_eq!(
            secret.needs_review_detail.as_deref(),
            Some("no longer a port")
        );
    }

    #[test]
    fn a_secret_row_holds_no_inline_value_and_still_renders_masked() {
        // A `secret` row keeps its plaintext in the Credential Store, so the
        // inline column is empty. Rendering must not produce a null value a
        // client would show as "unset".
        let tenant = Uuid::from_u128(4);
        let mut row = stored("secret", tenant);
        row.value = None;
        row.secret_ref = Some("settings/abc/def".to_owned());

        let dto = render_flagged("k", "standard", &row, Uuid::from_u128(1), true, true);
        assert_eq!(dto.value, json!(MASK_TOKEN));
        assert!(dto.masked);
        let wire = serde_json::to_string(&dto).expect("serializes");
        assert!(!wire.contains("settings/abc/def"), "{wire}");
    }
}

#[test]
fn a_reader_the_target_chain_does_not_hold_is_shown_nothing_above_the_target() {
    // Fail closed: the reader tenant is on neither the chain nor the trail, so
    // every entry but the target's collapses and no identity is on a path,
    // whatever the setter's recorded tenant.
    let root = Uuid::from_u128(1);
    let a = Uuid::from_u128(2);
    let b = Uuid::from_u128(3);
    let stranger = Uuid::from_u128(9);
    let mut value = effective("public");
    value.tenant_id = b;
    value.scope = format!("/tenants/{b}");
    value.source_scope = Some("/".to_owned());
    value.fallback_scope = Some("/".to_owned());
    let entry = |tenant: Uuid, scope: &str| TrailEntry {
        tenant_id: tenant,
        scope: scope.to_owned(),
        has_override: true,
        provided_value: true,
        needs_review: false,
        set_by: Some("someone".to_owned()),
        set_by_tenant: Some(tenant),
        last_change_at: Some(at(200)),
    };
    value.trail = vec![entry(root, "/"), entry(b, &format!("/tenants/{b}"))];

    let dto = render(&value, true, Reader::Tenant(stranger), &[root, a, b]);
    assert_eq!(dto.inheritance_trail.len(), 2, "{dto:?}");
    let first = &dto.inheritance_trail[0];
    assert!(first.above && first.scope.is_none() && first.tenant_id.is_none());
    assert!(first.set_by.is_none() && first.last_change_at.is_none());
    let target = &dto.inheritance_trail[1];
    assert_eq!(target.tenant_id, Some(b));
    assert_eq!(target.set_by.as_deref(), Some(MASK_TOKEN));
    assert!(
        target.set_by_withheld,
        "no identity is on a path: {target:?}"
    );
    assert_eq!(dto.source_scope, None);
    assert_eq!(dto.fallback_scope, None);
}

#[test]
fn a_trail_entry_off_the_fresh_chain_is_collapsed_as_stale() {
    // The cache holds the trail as it was resolved; `a` has since been moved
    // under `n`. `old` is on no chain of the target any more, so it is above
    // the reader as far as anyone can tell: collapsed, and nothing of it named.
    let (root, old, n, a) = (
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        Uuid::from_u128(3),
        Uuid::from_u128(4),
    );
    let mut value = effective("public");
    value.tenant_id = a;
    value.scope = format!("/tenants/{a}");
    value.source_scope = Some(format!("/tenants/{old}"));
    value.fallback_scope = Some(format!("/tenants/{old}"));
    let entry = |tenant: Uuid, scope: String| TrailEntry {
        tenant_id: tenant,
        scope,
        has_override: true,
        provided_value: tenant == old,
        needs_review: false,
        set_by: Some("someone".to_owned()),
        set_by_tenant: Some(tenant),
        last_change_at: Some(at(200)),
    };
    value.trail = vec![
        entry(root, "/".to_owned()),
        entry(old, format!("/tenants/{old}")),
        entry(a, format!("/tenants/{a}")),
    ];

    let dto = render(&value, true, Reader::Tenant(a), &[root, n, a]);
    assert_eq!(dto.inheritance_trail.len(), 2, "{dto:?}");
    let first = &dto.inheritance_trail[0];
    assert!(first.above && first.provided_value, "{first:?}");
    assert!(first.scope.is_none() && first.tenant_id.is_none() && first.set_by.is_none());
    assert_eq!(dto.inheritance_trail[1].tenant_id, Some(a));
    assert_eq!(dto.source_scope, None);
    assert_eq!(dto.fallback_scope, None);
    assert!(
        !format!("{dto:?}").contains(&old.to_string()),
        "nothing of `old` is named: {dto:?}"
    );
}

#[test]
fn above_the_reader_is_read_off_the_chain_and_fails_closed() {
    let (root, a, b, off) = (
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        Uuid::from_u128(3),
        Uuid::from_u128(9),
    );
    let chain = [root, a, b];
    // Nothing is above a caller of the root tenant, on the chain or off it.
    assert!(!Reader::Platform.is_above(root, &chain));
    assert!(!Reader::Platform.is_above(off, &chain));
    // Strictly above the reader tenant on the chain, not the reader itself.
    let reader = Reader::Tenant(a);
    assert!(reader.is_above(root, &chain));
    assert!(!reader.is_above(a, &chain));
    assert!(!reader.is_above(b, &chain));
    // A tenant off the chain is stale after a re-parent: above.
    assert!(reader.is_above(off, &chain));
    // A reader the chain does not hold sees everything but the target above.
    let stranger = Reader::Tenant(off);
    assert!(stranger.is_above(root, &chain));
    assert!(stranger.is_above(a, &chain));
    assert!(!stranger.is_above(b, &chain));
}

#[test]
fn the_collapsed_entry_carries_its_two_facts_and_nothing_else() {
    let entry = super::TrailEntryDto::above(true, false);
    assert!(entry.above && entry.has_override && !entry.provided_value);
    assert!(!entry.needs_review && !entry.set_by_withheld);
    assert!(entry.scope.is_none() && entry.tenant_id.is_none());
    assert!(entry.set_by.is_none() && entry.last_change_at.is_none());
}

#[test]
fn the_matched_field_is_the_searchs_wire_spelling_and_absent_when_nothing_matched() {
    use crate::domain::search::MatchedField;

    for (field, spelling) in [
        (MatchedField::Key, "key"),
        (MatchedField::DisplayName, "display_name"),
        (MatchedField::Description, "description"),
        (MatchedField::CategoryName, "category_name"),
        (MatchedField::DefaultValue, "default_value"),
        (MatchedField::Value, "value"),
    ] {
        let item = super::SettingItemDto::not_found("k").with_matched_field(Some(field));
        let wire = serde_json::to_value(&item).expect("serializes");
        assert_eq!(wire["matched_field"], json!(spelling));
    }
    for item in [
        super::SettingItemDto::not_found("k"),
        super::SettingItemDto::not_found("k").with_matched_field(None),
        super::SettingItemDto::resolved(render(&effective("public"), false, Reader::Platform, &[])),
    ] {
        let wire = serde_json::to_value(&item).expect("serializes");
        assert!(
            !wire
                .as_object()
                .expect("an object")
                .contains_key("matched_field"),
            "{wire}"
        );
    }
}
