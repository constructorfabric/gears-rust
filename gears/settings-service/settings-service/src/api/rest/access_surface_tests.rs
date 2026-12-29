//! The tenant-access surface driven as a client drives it.
//!
//! What a tenant may do with a setting is a sparse decision on a
//! `(setting, tenant)` pair, and every rule around it is a status code: only a
//! strict ancestor may record one, `overridable` is the absence of a row
//! rather than a value to store, the effective access is the strictest on the
//! chain, and a `hidden` setting is reported absent here exactly as it is
//! everywhere else.

use serde_json::{Value, json};
use uuid::Uuid;

use crate::domain::resolution::MASK_TOKEN;
use crate::test_support::RestHarness;

/// The permissions surface for one setting.
fn permissions(h: &RestHarness, name: &str) -> String {
    let key = h
        .inner
        .key(name)
        .to_string()
        .replace('~', "%7E")
        .replace('!', "%21");
    format!("/settings-service/v1/settings/{key}/permissions")
}

/// Read a pair and answer with the body and its state tag.
async fn read(h: &RestHarness, name: &str, tenant: Uuid, caller: Uuid) -> (Value, String) {
    let uri = format!("{}?tenant={tenant}", permissions(h, name));
    let answer = h.send("GET", &uri, None, None, caller).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let tag = answer.etag.expect("a state tag on the readout");
    (answer.body, tag)
}

/// Record a restriction the way an ancestor's administrator would, and answer
/// with the status.
async fn restrict(
    h: &RestHarness,
    name: &str,
    tenant: Uuid,
    access: &str,
    tag: &str,
    caller: Uuid,
) -> axum::http::StatusCode {
    let uri = format!("{}?tenant={tenant}", permissions(h, name));
    h.send(
        "PUT",
        &uri,
        Some(json!({ "access": access })),
        Some(tag),
        caller,
    )
    .await
    .status
}

// ── The default, and that reading does not materialise it ────────────────────

#[tokio::test]
async fn a_pair_with_no_row_reads_overridable_and_carries_a_tag_a_write_can_present() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;

    let (body, tag) = read(&h, "proxy", h.inner.tree.a, h.inner.tree.root).await;
    assert_eq!(body["effective"]["access"], json!("overridable"));
    assert!(
        body["effective"].get("supplied_by").is_none(),
        "nothing supplies the default: {body}"
    );
    assert!(
        body.get("stored").is_none(),
        "and reading created no row: {body}"
    );
    assert_eq!(tag, "\"absent\"", "the absent-state tag, as an entity tag");
    assert_eq!(body["etag"], json!("absent"), "and bare in the body");

    // That tag is what a first write presents, and it is accepted.
    assert_eq!(
        restrict(
            &h,
            "proxy",
            h.inner.tree.a,
            "read_only",
            &tag,
            h.inner.tree.root
        )
        .await,
        200
    );
}

// ── Who may record one ───────────────────────────────────────────────────────

#[tokio::test]
async fn only_a_strict_ancestor_may_restrict_a_tenant() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let a = h.inner.tree.a;

    // `a` targeting itself: a tenant never changes its own row.
    assert_eq!(
        restrict(&h, "proxy", a, "read_only", "absent", a).await,
        403,
        "its own row"
    );
    // `a` targeting its ancestor, and its sibling.
    for target in [h.inner.tree.root, h.inner.tree.c] {
        assert_eq!(
            restrict(&h, "proxy", target, "read_only", "absent", a).await,
            403,
            "{target}"
        );
    }
    // `a` targeting a standalone descendant.
    assert_eq!(
        restrict(&h, "proxy", h.inner.tree.s, "read_only", "absent", a).await,
        403,
        "a standalone descendant is opaque from above"
    );
    // `a` targeting its own strict descendant: allowed.
    assert_eq!(
        restrict(&h, "proxy", h.inner.tree.b, "read_only", "absent", a).await,
        200
    );
}

#[tokio::test]
async fn overridable_is_not_a_value_to_store() {
    // It is the absence of a row, and is expressed by clearing rather than by
    // writing it.
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    assert_eq!(
        restrict(
            &h,
            "proxy",
            h.inner.tree.a,
            "overridable",
            "absent",
            h.inner.tree.root
        )
        .await,
        400
    );
}

// ── The precondition ─────────────────────────────────────────────────────────

#[tokio::test]
async fn recording_and_clearing_are_both_conditional() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let uri = format!("{}?tenant={}", permissions(&h, "proxy"), h.inner.tree.a);
    let body = Some(json!({ "access": "read_only" }));

    let answer = h
        .send("PUT", &uri, body.clone(), None, h.inner.tree.root)
        .await;
    assert_eq!(answer.status, 428, "no tag: {}", answer.body);

    let answer = h
        .send(
            "PUT",
            &uri,
            body.clone(),
            Some("a tag from another time"),
            h.inner.tree.root,
        )
        .await;
    assert_eq!(answer.status, 412, "a stale tag: {}", answer.body);

    let answer = h
        .send("PUT", &uri, body, Some("absent"), h.inner.tree.root)
        .await;
    assert_eq!(answer.status, 200);
    let stored_tag = answer.etag.expect("the stored row's tag");
    assert_ne!(stored_tag, "absent", "a row exists now, so the tag moved");

    // The clear is conditional on the same tag.
    let answer = h.send("DELETE", &uri, None, None, h.inner.tree.root).await;
    assert_eq!(answer.status, 428);
    let answer = h
        .send("DELETE", &uri, None, Some("absent"), h.inner.tree.root)
        .await;
    assert_eq!(answer.status, 412, "the absent-state tag is stale now");
    let answer = h
        .send("DELETE", &uri, None, Some(&stored_tag), h.inner.tree.root)
        .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(
        answer.body["effective"]["access"],
        json!("overridable"),
        "and the pair is back to the default"
    );
}

#[tokio::test]
async fn a_set_and_a_clear_over_the_routes_each_evict_the_descendants_cached_value() {
    // The eviction is the handler's own step after its transaction: a route
    // that stored the change and skipped it would answer the same.
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let (a, b, root) = (h.inner.tree.a, h.inner.tree.b, h.inner.tree.root);
    let key = h.inner.key("proxy");
    let uri = format!("{}?tenant={a}", permissions(&h, "proxy"));
    let warm = || async {
        h.inner
            .resolve("proxy", crate::domain::resolution::ScopeTarget::Tenant(b))
            .await
            .expect("resolves");
        assert!(
            h.inner.cache.get(key.as_str(), b).is_some(),
            "the descendant's value is cached before the change"
        );
    };

    warm().await;
    let answer = h
        .send(
            "PUT",
            &uri,
            Some(json!({ "access": "read_only" })),
            Some("absent"),
            root,
        )
        .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(
        h.inner.cache.get(key.as_str(), b).is_none(),
        "the set evicted it"
    );
    let stored_tag = answer.etag.expect("the stored row's tag");

    // Cached again, so the clear has something of its own to evict.
    warm().await;
    let answer = h.send("DELETE", &uri, None, Some(&stored_tag), root).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(
        h.inner.cache.get(key.as_str(), b).is_none(),
        "the clear evicted it"
    );
}

// ── The strictest value on the chain ─────────────────────────────────────────

#[tokio::test]
async fn the_effective_access_is_the_strictest_on_the_chain_and_names_who_supplies_it() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let (root, a, b, c) = (
        h.inner.tree.root,
        h.inner.tree.a,
        h.inner.tree.b,
        h.inner.tree.c,
    );

    assert_eq!(
        restrict(&h, "proxy", a, "hidden", "absent", root).await,
        200
    );
    assert_eq!(
        restrict(&h, "proxy", b, "read_only", "absent", root).await,
        200,
        "a narrower exception is recorded even under a stricter ancestor"
    );

    let (body, _) = read(&h, "proxy", b, root).await;
    assert_eq!(
        body["effective"]["access"],
        json!("hidden"),
        "a descendant cannot widen what an ancestor narrowed"
    );
    assert_eq!(
        body["effective"]["supplied_by"],
        json!(a.to_string()),
        "and the readout names the tenant whose row supplied it"
    );
    assert_eq!(
        body["stored"]["access"],
        json!("read_only"),
        "while the pair's own row is reported as it stands"
    );

    // A sibling outside the restricted branch is untouched.
    let (sibling, _) = read(&h, "proxy", c, root).await;
    assert_eq!(sibling["effective"]["access"], json!("overridable"));
}

#[tokio::test]
async fn clearing_an_ancestor_lets_the_row_below_it_take_effect() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let (root, a, b) = (h.inner.tree.root, h.inner.tree.a, h.inner.tree.b);
    restrict(&h, "proxy", a, "hidden", "absent", root).await;
    restrict(&h, "proxy", b, "read_only", "absent", root).await;

    let (_, a_tag) = read(&h, "proxy", a, root).await;
    let cleared = h
        .send(
            "DELETE",
            &format!("{}?tenant={a}", permissions(&h, "proxy")),
            None,
            Some(&a_tag),
            root,
        )
        .await;
    assert_eq!(cleared.status, 200);

    let (body, _) = read(&h, "proxy", b, root).await;
    assert_eq!(
        body["effective"]["access"],
        json!("read_only"),
        "the row that was waiting is now the strictest on the chain"
    );
    assert_eq!(body["effective"]["supplied_by"], json!(b.to_string()));
}

// ── The listing ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_listing_refuses_a_subtree_past_the_budget_rather_than_answering_short() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let root = h.inner.tree.root;
    restrict(&h, "proxy", h.inner.tree.a, "hidden", "absent", root).await;
    h.inner
        .hierarchy
        .truncate_subtrees
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let (status, body) = h
        .get(&format!("{}/all", permissions(&h, "proxy")), root)
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["context"]["field_violations"][0]["reason"],
        json!("subtree_too_large"),
        "{body}"
    );
}

#[tokio::test]
async fn the_listing_carries_the_rows_recorded_for_the_setting() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let root = h.inner.tree.root;
    restrict(&h, "proxy", h.inner.tree.a, "hidden", "absent", root).await;
    restrict(&h, "proxy", h.inner.tree.c, "read_only", "absent", root).await;

    let (status, body) = h
        .get(&format!("{}/all", permissions(&h, "proxy")), root)
        .await;
    assert_eq!(status, 200, "{body}");
    let mut rows: Vec<(String, String)> = body["items"]
        .as_array()
        .expect("a page")
        .iter()
        .map(|r| {
            (
                r["tenant_id"].as_str().unwrap_or_default().to_owned(),
                r["access"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    rows.sort();
    let mut expected = vec![
        (h.inner.tree.a.to_string(), "hidden".to_owned()),
        (h.inner.tree.c.to_string(), "read_only".to_owned()),
    ];
    expected.sort();
    assert_eq!(rows, expected);
    // One whole page, by design: nothing to continue from, and the envelope
    // says so rather than hinting at a page that never comes.
    assert!(
        body["page_info"]["next_cursor"].is_null(),
        "the listing is not paginated: {body}"
    );
    assert_eq!(body["page_info"]["limit"], json!(2), "{body}");
    assert_eq!(
        body["page_info"]["total_count"],
        json!(2),
        "the whole list, so the total is its length: {body}"
    );
}

// ── What the surface refuses ─────────────────────────────────────────────────

#[tokio::test]
async fn the_target_tenant_is_required_here() {
    // On the value surface an absent `tenant` means "my own scope". A
    // restriction is always about another tenant, so defaulting it would
    // restrict the caller instead of the tenant they meant.
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let answer = h
        .send(
            "GET",
            &permissions(&h, "proxy"),
            None,
            None,
            h.inner.tree.root,
        )
        .await;
    assert_eq!(answer.status, 400, "{}", answer.body);
}

#[tokio::test]
async fn a_setting_that_does_not_exist_is_reported_absent_here_too() {
    let h = RestHarness::new().await;
    let uri = format!(
        "{}?tenant={}",
        permissions(&h, "never_declared"),
        h.inner.tree.a
    );
    let answer = h.send("GET", &uri, None, None, h.inner.tree.root).await;
    assert_eq!(answer.status, 404);
}

#[tokio::test]
async fn a_hidden_setting_is_absent_from_the_permissions_surface_as_well() {
    // 404 rather than 403, exactly as on every other administrative read: a
    // distinct denial would confirm the setting exists.
    let h = RestHarness::new().await;
    h.inner.declare("concealed", "cascading", json!(true)).await;
    let (root, a, b) = (h.inner.tree.root, h.inner.tree.a, h.inner.tree.b);
    restrict(&h, "concealed", a, "hidden", "absent", root).await;

    let uri = format!("{}?tenant={b}", permissions(&h, "concealed"));
    let answer = h.send("GET", &uri, None, None, a).await;
    assert_eq!(
        answer.status, 404,
        "hidden from `a`, so absent on its permissions reads: {}",
        answer.body
    );

    // The administrator above still sees what it restricted.
    let answer = h.send("GET", &uri, None, None, root).await;
    assert_eq!(answer.status, 200);
}

#[tokio::test]
async fn a_malformed_key_or_tenant_is_refused_400() {
    let h = RestHarness::new().await;
    let answer = h
        .send(
            "GET",
            "/settings-service/v1/settings/not-a-key/permissions?tenant=00000000-0000-0000-0000-000000000001",
            None,
            None,
            h.inner.tree.root,
        )
        .await;
    assert_eq!(answer.status, 400);

    let uri = format!("{}?tenant=not-a-uuid", permissions(&h, "proxy"));
    let answer = h.send("GET", &uri, None, None, h.inner.tree.root).await;
    assert_eq!(answer.status, 400);
}

#[tokio::test]
async fn a_denied_caller_reaches_no_permissions_operation() {
    let h = RestHarness::denying().await;
    let uri = format!("{}?tenant={}", permissions(&h, "proxy"), h.inner.tree.a);

    for (method, uri, body) in [
        ("GET", uri.clone(), None),
        ("PUT", uri.clone(), Some(json!({ "access": "read_only" }))),
        ("DELETE", uri, None),
        ("GET", format!("{}/all", permissions(&h, "proxy")), None),
    ] {
        let answer = h
            .send(method, &uri, body, Some("absent"), h.inner.tree.root)
            .await;
        assert_eq!(answer.status, 403, "{method} {uri}");
    }
}

// ── What a restriction does and does not touch ───────────────────────────────

#[tokio::test]
async fn a_restriction_gates_the_caller_and_not_the_stored_value() {
    // An override set before the tenant became `read_only` still resolves and
    // is still inherited: access gates who may act, not what is stored.
    let h = RestHarness::new().await;
    let id = h
        .inner
        .declare("proxy", "cascading", json!("default"))
        .await;
    let (root, a, b) = (h.inner.tree.root, h.inner.tree.a, h.inner.tree.b);
    h.inner
        .set(id, a, json!("set before the restriction"))
        .await;
    restrict(&h, "proxy", a, "read_only", "absent", root).await;

    let key = h.inner.key("proxy").to_string().replace('~', "%7E");
    let (status, body) = h
        .get(
            &format!("/settings-service/v1/settings/{key}?tenant={b}"),
            root,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["value"],
        json!("set before the restriction"),
        "the value still resolves and is still inherited"
    );
}

#[tokio::test]
async fn a_restriction_survives_the_declaration_being_retired_and_revived() {
    let h = RestHarness::new().await;
    let id = h.inner.declare("proxy", "cascading", json!(true)).await;
    let (root, a) = (h.inner.tree.root, h.inner.tree.a);
    restrict(&h, "proxy", a, "read_only", "absent", root).await;

    h.inner.retire(id).await;
    let (body, _) = read(&h, "proxy", a, root).await;
    assert_eq!(
        body["stored"]["access"],
        json!("read_only"),
        "the row is retained across a retire: {body}"
    );
}

// ── Who recorded it, and who may learn that ─────────────────────────────────

#[tokio::test]
async fn a_restrictions_setter_is_masked_for_a_reader_without_the_pii_entitlement() {
    // The setter is an ancestor's administrator — an identity, so PII — and
    // it reaches the caller four ways: the write's answer, the read, the
    // listing, and the history's image of the row. Each shows it to a caller
    // who may read unmasked and masks it for one who may not, as the trail
    // and the audit actor do.
    for (h, entitled) in [
        (RestHarness::new().await, true),
        (RestHarness::without_pii_entitlement().await, false),
    ] {
        h.inner.declare("proxy", "cascading", json!(true)).await;
        let (root, a) = (h.inner.tree.root, h.inner.tree.a);
        let uri = format!("{}?tenant={a}", permissions(&h, "proxy"));
        let set = h
            .send(
                "PUT",
                &uri,
                Some(json!({ "access": "read_only" })),
                Some("absent"),
                root,
            )
            .await;
        assert_eq!(set.status, 200, "{}", set.body);
        let (read, _) = read(&h, "proxy", a, root).await;
        let listed = h
            .items(&format!("{}/all", permissions(&h, "proxy")), root)
            .await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        for (surface, set_by) in [
            ("the write's answer", &set.body["stored"]["set_by"]),
            ("the read", &read["stored"]["set_by"]),
            ("the listing", &listed[0]["set_by"]),
        ] {
            let shown = set_by.as_str().expect("a setter");
            if entitled {
                assert!(
                    !shown.is_empty() && shown != MASK_TOKEN,
                    "{surface} shows who set it: {shown}"
                );
            } else {
                assert_eq!(shown, MASK_TOKEN, "{surface} masks who set it");
            }
        }

        // The history carries the change with its actor, masked as every
        // actor is; the image of the row does not repeat the setter, where
        // it would sit beside the mask in the clear.
        let setting = permissions(&h, "proxy").replace("/permissions", "");
        let history = h
            .items(&format!("{setting}/history?tenant={a}"), root)
            .await;
        let record = history
            .iter()
            .find(|r| r["operation"] == json!("create"))
            .expect("the restriction's record");
        assert_eq!(
            record["post_value"]["access"],
            json!("read_only"),
            "{record}"
        );
        assert!(
            record["post_value"].get("set_by").is_none(),
            "the image does not repeat the setter: {record}"
        );
        assert_eq!(
            record["actor"] == json!(MASK_TOKEN),
            !entitled,
            "the actor is masked only without the entitlement: {record}"
        );
    }
}

#[tokio::test]
async fn a_retired_setting_refuses_a_restriction_change_with_410_and_keeps_its_rows_readable() {
    let h = RestHarness::new().await;
    let id = h.inner.declare("proxy", "cascading", json!(true)).await;
    let (root, a) = (h.inner.tree.root, h.inner.tree.a);
    assert_eq!(
        restrict(&h, "proxy", a, "read_only", "absent", root).await,
        200
    );
    let (_, tag) = read(&h, "proxy", a, root).await;
    h.inner.retire(id).await;

    assert_eq!(
        restrict(&h, "proxy", a, "hidden", &tag, root).await,
        410,
        "a set on a retired setting"
    );
    let uri = format!("{}?tenant={a}", permissions(&h, "proxy"));
    assert_eq!(
        h.send("DELETE", &uri, None, Some(&tag), root).await.status,
        410,
        "a clear on a retired setting"
    );
    let (body, _) = read(&h, "proxy", a, root).await;
    assert_eq!(body["stored"]["access"], json!("read_only"), "{body}");
}

/// A failed cross-gear lookup must abort before any restriction is changed.
/// Both caller and target chains are needed even for a non-root administrator.
#[tokio::test]
async fn hierarchy_failure_leaves_set_and_clear_unchanged() {
    let h = RestHarness::new().await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let caller = h.inner.tree.a;
    let target = h.inner.tree.b;
    let uri = format!("{}?tenant={target}", permissions(&h, "proxy"));

    h.inner.hierarchy.fail_next_chains(1);
    let failed = h
        .send(
            "PUT",
            &uri,
            Some(json!({"access": "read_only"})),
            Some("absent"),
            caller,
        )
        .await;
    assert_eq!(failed.status, 503, "{}", failed.body);
    let (body, tag) = read(&h, "proxy", target, caller).await;
    assert!(body.get("stored").is_none(), "{body}");
    assert_eq!(tag, "\"absent\"");

    let set = h
        .send(
            "PUT",
            &uri,
            Some(json!({"access": "read_only"})),
            Some(&tag),
            caller,
        )
        .await;
    assert_eq!(set.status, 200, "{}", set.body);
    let stored_tag = set.etag.expect("stored tag");
    h.inner.hierarchy.fail_next_chains(1);
    let failed = h
        .send("DELETE", &uri, None, Some(&stored_tag), caller)
        .await;
    assert_eq!(failed.status, 503, "{}", failed.body);
    let (body, unchanged_tag) = read(&h, "proxy", target, caller).await;
    assert_eq!(unchanged_tag, stored_tag);
    assert_eq!(body["effective"]["access"], "read_only");

    let cleared = h
        .send("DELETE", &uri, None, Some(&stored_tag), caller)
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.body);
    assert_eq!(cleared.body["effective"]["access"], "overridable");
    assert!(cleared.body.get("stored").is_none());
}

/// Clearing removes the only stored identity in this response, so it must not
/// consult the independent entitlement for disclosing that identity.
#[tokio::test]
async fn clearing_a_restriction_does_not_probe_pii_entitlement() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordingPdp {
        pii_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl authz_resolver_sdk::AuthZResolverApi for RecordingPdp {
        async fn evaluate(
            &self,
            _ctx: toolkit_security::PlatformSecurityContext,
            request: authz_resolver_sdk::models::EvaluationRequest,
        ) -> Result<
            authz_resolver_sdk::models::EvaluationResponse,
            toolkit::api::canonical_prelude::CanonicalError,
        > {
            if request.action.name == "read_unmasked" {
                self.pii_calls.fetch_add(1, Ordering::Relaxed);
            }
            Ok(authz_resolver_sdk::models::EvaluationResponse {
                decision: true,
                context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
            })
        }

        async fn evaluate_batch(
            &self,
            ctx: toolkit_security::PlatformSecurityContext,
            req: authz_resolver_sdk::EvaluationBatchRequest,
        ) -> Result<
            authz_resolver_sdk::EvaluationBatchResponse,
            toolkit::api::canonical_prelude::CanonicalError,
        > {
            authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
        }
    }

    let pdp = Arc::new(RecordingPdp {
        pii_calls: AtomicUsize::new(0),
    });
    let h = RestHarness::with_pdp(pdp.clone()).await;
    h.inner.declare("proxy", "cascading", json!(true)).await;
    let uri = format!("{}?tenant={}", permissions(&h, "proxy"), h.inner.tree.a);
    let set = h
        .send(
            "PUT",
            &uri,
            Some(json!({ "access": "read_only" })),
            Some("absent"),
            h.inner.tree.root,
        )
        .await;
    assert_eq!(set.status, 200, "{}", set.body);
    assert!(set.body.get("stored").is_some());
    assert_eq!(pdp.pii_calls.swap(0, Ordering::Relaxed), 1);

    let cleared = h
        .send("DELETE", &uri, None, set.etag.as_deref(), h.inner.tree.root)
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.body);
    assert_eq!(cleared.body["effective"]["access"], "overridable");
    assert_eq!(cleared.etag.as_deref(), Some("\"absent\""));
    assert!(cleared.body.get("stored").is_none(), "{}", cleared.body);
    assert_eq!(
        pdp.pii_calls.load(Ordering::Relaxed),
        0,
        "a cleared response has no stored setter to unmask"
    );

    let (read_back, tag) = read(&h, "proxy", h.inner.tree.a, h.inner.tree.root).await;
    assert!(read_back.get("stored").is_none(), "{read_back}");
    assert_eq!(tag, "\"absent\"");
}

// ── The key's mutation lock ──────────────────────────────────────────────────

#[tokio::test]
async fn a_restriction_change_takes_the_keys_lock_and_a_held_one_answers_503_with_nothing_stored() {
    let h = RestHarness::new().await;
    h.inner.declare("strict", "cascading", json!(false)).await;
    let (root, a) = (h.inner.tree.root, h.inner.tree.a);
    let key = h.inner.key("strict");
    let (_, tag) = read(&h, "strict", a, root).await;

    let owner = h.activation.locks.hold(key.as_str());
    assert_eq!(restrict(&h, "strict", a, "hidden", &tag, root).await, 503);
    let uri = format!("{}?tenant={a}", permissions(&h, "strict"));
    let cleared = h.send("DELETE", &uri, None, Some(&tag), root).await;
    assert_eq!(cleared.status, 503, "{}", cleared.body);
    let (body, still) = read(&h, "strict", a, root).await;
    assert!(
        body["stored"].is_null() || body.get("stored").is_none(),
        "{body}"
    );
    assert_eq!(still, tag, "nothing was stored");

    crate::domain::activation::HeldKey::release(Box::new(owner)).await;
    assert_eq!(restrict(&h, "strict", a, "hidden", &tag, root).await, 200);
    assert!(
        !h.activation.locks.is_held(key.as_str()),
        "released before the answer"
    );
    assert_eq!(h.activation.locks.asks_for(key.as_str()), 3);
}

#[tokio::test]
async fn a_refused_restriction_change_never_contends_for_the_lock() {
    let h = RestHarness::new().await;
    h.inner.declare("strict", "cascading", json!(false)).await;
    let (a, c) = (h.inner.tree.a, h.inner.tree.c);
    let key = h.inner.key("strict");
    let (_, tag) = read(&h, "strict", a, a).await;

    // `a` may not restrict a sibling branch.
    assert_eq!(restrict(&h, "strict", c, "hidden", &tag, a).await, 403);
    assert_eq!(h.activation.locks.asks_for(key.as_str()), 0);
}
