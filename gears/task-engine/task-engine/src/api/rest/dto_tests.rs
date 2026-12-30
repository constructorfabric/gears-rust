use serde_json::json;
use task_engine_sdk::{
    CancelMode, Page, Reason, SearchOrder, TaskResultCode, Urgency, WaitMode, WaitSpec,
};
use toolkit_odata::{ODataOrderBy, ODataQuery, OrderKey, SortDir};
use uuid::Uuid;

use super::{
    CancelReq, CompleteReq, CreateTaskReq, HeartbeatReq, SearchParams, SearchRequest, SetWaitReq,
    page_of,
};

const TYPE: &str = "gts.cf.core.tasks.task_type.v1~acme.app.tasks.export.v1";

#[test]
fn a_create_request_maps_to_the_sdk_model() {
    let request: CreateTaskReq = serde_json::from_value(json!({
        "type": TYPE,
        "input": {"report_id": "r-1"},
        "urgency": "critical",
        "priority": 7,
        "run_after": "2030-01-02T03:04:05Z",
        "retry_policy": {
            "max_retries": 3, "backoff": "exponential",
            "base_delay_secs": 2, "max_delay_secs": 60
        },
        "timeouts": {"execution_secs": 30},
    }))
    .expect("a request");
    let task = request
        .into_new_task(Some("key-1".to_owned()))
        .expect("a task");
    assert_eq!(task.task_type, TYPE);
    assert_eq!(task.idempotency_key.as_deref(), Some("key-1"));
    assert_eq!(task.urgency, Urgency::Critical);
    assert_eq!(task.priority, Some(7));
    assert!(task.cancellable && task.propagate_cancel);
    assert_eq!(task.run_after.expect("a time").year(), 2030);
    let policy = task.retry_policy.expect("a policy");
    assert_eq!((policy.max_retries, policy.base_delay.as_secs()), (3, 2));
    assert_eq!(task.timeouts.execution.expect("a limit").as_secs(), 30);
    assert!(task.timeouts.queue.is_none());
}

#[test]
fn a_field_the_engine_does_not_know_is_refused() {
    // A field of a later phase must not be accepted and then ignored.
    for body in [
        json!({"type": TYPE, "tags": {"a": "b"}}),
        json!({"type": TYPE, "timeouts": {"wall_secs": 3}}),
        json!({"type": TYPE, "retry_policy": {"max_retries": 1, "backoff": "fixed",
            "base_delay_secs": 1, "max_delay_secs": 1, "on": "x"}}),
    ] {
        assert!(
            serde_json::from_value::<CreateTaskReq>(body.clone()).is_err(),
            "{body}"
        );
    }
    assert!(serde_json::from_value::<CancelReq>(json!({"force": true})).is_err());
}

#[test]
fn a_name_the_engine_does_not_know_is_an_invalid_argument() {
    let request: CreateTaskReq =
        serde_json::from_value(json!({"type": TYPE, "urgency": "asap"})).expect("a request");
    let error = request.into_new_task(None).expect_err("an unknown urgency");
    assert_eq!(error.status_code(), 400);

    let cancel: CancelReq = serde_json::from_value(json!({"mode": "now"})).expect("a request");
    assert_eq!(cancel.into_model().expect_err("unknown").status_code(), 400);
    let cancel: CancelReq = serde_json::from_value(json!({})).expect("a request");
    assert_eq!(
        cancel.into_model().expect("a model").mode,
        CancelMode::Requested
    );

    let complete: CompleteReq = serde_json::from_value(json!({
        "lease_token": Uuid::new_v4(), "result": {"code": "done"}
    }))
    .expect("a request");
    assert_eq!(
        complete
            .into_parts(Uuid::now_v7())
            .expect_err("unknown")
            .status_code(),
        400
    );

    let half: CreateTaskReq =
        serde_json::from_value(json!({"type": TYPE, "parent_task_id": Uuid::now_v7()}))
            .expect("a request");
    assert_eq!(
        half.into_new_task(None).expect_err("half").status_code(),
        400
    );
}

#[test]
fn a_worker_request_carries_the_lease_of_the_task_in_the_path() {
    let task_id = Uuid::now_v7();
    let token = Uuid::new_v4();
    let complete: CompleteReq = serde_json::from_value(json!({
        "lease_token": token,
        "result": {"code": "success", "output": {"pages": 3}}
    }))
    .expect("a request");
    let (lease, result) = complete.into_parts(task_id).expect("parts");
    assert_eq!((lease.task_id, lease.lease_token), (task_id, token));
    assert_eq!(lease.domain.as_str(), "default");
    assert_eq!(result.code, TaskResultCode::Success);

    let beat: HeartbeatReq = serde_json::from_value(json!({
        "session_id": Uuid::new_v4(),
        "leases": [{"task_id": task_id, "lease_token": token}]
    }))
    .expect("a request");
    let (domain, _, leases) = beat.into_parts();
    assert_eq!(domain.as_str(), "default");
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].lease_token, token);
}

#[test]
fn a_wait_request_maps_its_conditions() {
    let wait: SetWaitReq = serde_json::from_value(json!({
        "lease_token": Uuid::new_v4(),
        "mode": "any",
        "conditions": [{"kind": "timer", "resume_at": "2030-01-02T03:04:05Z", "key": "later"}],
    }))
    .expect("a request");
    let group = wait.into_group().expect("a group");
    assert_eq!(group.mode, WaitMode::Any);
    assert!(matches!(group.conditions[0].spec, WaitSpec::Timer { .. }));
    assert_eq!(group.conditions[0].key.as_deref(), Some("later"));

    for conditions in [json!([{"kind": "timer"}]), json!([{"kind": "moon"}])] {
        let wait: SetWaitReq = serde_json::from_value(json!({
            "lease_token": Uuid::new_v4(), "conditions": conditions,
        }))
        .expect("a request");
        assert_eq!(wait.into_group().expect_err("refused").status_code(), 400);
    }
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

/// What the extractor of the platform read from a query string.
fn odata(order: &[(&str, SortDir)], limit: Option<u64>, select: bool) -> ODataQuery {
    let mut query = ODataQuery::default().with_order(ODataOrderBy(
        order
            .iter()
            .map(|(field, dir)| OrderKey {
                field: (*field).to_owned(),
                dir: *dir,
            })
            .collect(),
    ));
    if let Some(limit) = limit {
        query = query.with_limit(limit);
    }
    if select {
        query = query.with_select(vec!["id".to_owned()]);
    }
    query
}

#[test]
fn search_parameters_map_to_the_query() {
    let params = SearchParams::read(vec![
        pair("$filter", "state eq 'queued'"),
        pair("$orderby", "terminal_at desc"),
        pair("view", "tiny"),
        pair("limit", "10"),
        pair("from", "2030-01-02T03:04:05Z"),
    ])
    .expect("parameters");
    let query = params
        .into_query(&odata(&[("terminal_at", SortDir::Desc)], Some(10), false))
        .expect("a query");
    assert_eq!(query.filter.as_deref(), Some("state eq 'queued'"));
    assert_eq!(query.order, SearchOrder::FinishedDesc);
    assert_eq!(query.detail.as_str(), "tiny");
    assert_eq!(query.page.limit, Some(10));
    assert_eq!(query.from.expect("a time").year(), 2030);

    let unknown = SearchParams::read(vec![pair("view", "huge")]).expect("parameters");
    assert_eq!(
        unknown
            .into_query(&odata(&[], None, false))
            .expect_err("unknown")
            .status_code(),
        400
    );
    // `order` was the parameter before `$orderby`: a request that still
    // sends it is told so, and is not answered in the default order.
    for (name, value) in [
        ("sort", "name"),
        ("order", "finished_desc"),
        ("to", "tomorrow"),
    ] {
        let error = SearchParams::read(vec![pair(name, value)]).expect_err("refused");
        assert_eq!(error.status_code(), 400, "{name}");
    }
}

#[test]
fn a_search_has_two_orders_and_both_are_newest_first() {
    let order = |keys: &[(&str, SortDir)]| {
        SearchParams::default()
            .into_query(&odata(keys, None, false))
            .map(|query| query.order)
    };
    assert_eq!(order(&[]).expect("the default"), SearchOrder::CreatedDesc);
    assert_eq!(
        order(&[("created_at", SortDir::Desc)]).expect("by creation"),
        SearchOrder::CreatedDesc
    );
    assert_eq!(
        order(&[("terminal_at", SortDir::Desc)]).expect("by end"),
        SearchOrder::FinishedDesc
    );
    // The engine adds the id to every order; a caller may name it too.
    assert_eq!(
        order(&[("terminal_at", SortDir::Desc), ("id", SortDir::Desc)]).expect("with the id"),
        SearchOrder::FinishedDesc
    );

    // Built later: the answer says so, with a reason a client can read.
    for keys in [
        &[("created_at", SortDir::Asc)][..],
        &[("terminal_at", SortDir::Asc)][..],
    ] {
        let error = order(keys).expect_err("not built");
        assert_eq!(error.status_code(), 400);
        assert_eq!(
            Reason::of(&error),
            Some(Reason::FeatureNotAvailable),
            "{keys:?}"
        );
    }
    // Never an order of a search.
    for keys in [
        &[("priority", SortDir::Desc)][..],
        &[("id", SortDir::Desc)][..],
        &[("created_at", SortDir::Desc), ("priority", SortDir::Desc)][..],
        &[("created_at", SortDir::Desc), ("id", SortDir::Asc)][..],
        &[
            ("created_at", SortDir::Desc),
            ("id", SortDir::Desc),
            ("id", SortDir::Desc),
        ][..],
    ] {
        let error = order(keys).expect_err("no order of a search");
        assert_eq!(error.status_code(), 400, "{keys:?}");
        assert_ne!(
            Reason::of(&error),
            Some(Reason::FeatureNotAvailable),
            "{keys:?}"
        );
    }
}

#[test]
fn a_selection_of_fields_is_refused_as_not_built_yet() {
    let error = SearchParams::default()
        .into_query(&odata(&[], None, true))
        .expect_err("not built");
    assert_eq!(error.status_code(), 400);
    assert_eq!(Reason::of(&error), Some(Reason::FeatureNotAvailable));
}

#[test]
fn a_cursor_is_passed_on_under_both_of_its_names() {
    let text = crate::domain::search::Cursor::Created(Uuid::now_v7())
        .encode(None)
        .expect("written");
    for name in ["cursor", "$skiptoken"] {
        let query = SearchParams::read(vec![pair(name, &text)])
            .expect("parameters")
            .into_query(&odata(&[], None, false))
            .expect("a query");
        assert_eq!(query.page.cursor.as_deref(), Some(text.as_str()), "{name}");
    }
}

#[test]
fn a_count_takes_the_filter_and_the_time_range_only() {
    let query = read("$filter=state eq 'queued'&from=2030-01-02T03:04:05Z&to=2030-02-02T03:04:05Z")
        .expect("a query")
        .params
        .into_count()
        .expect("a count");
    assert_eq!(query.filter.as_deref(), Some("state eq 'queued'"));
    assert_eq!(query.from.expect("a time").year(), 2030);
    assert_eq!(query.to.expect("a time").month(), time::Month::February);

    let cursor = crate::domain::search::Cursor::Created(Uuid::now_v7())
        .encode(None)
        .expect("written");
    // Under the name the request gave, and with a value or without one.
    for (query, name) in [
        ("$orderby=created_at desc".to_owned(), "$orderby"),
        ("$orderby=".to_owned(), "$orderby"),
        ("$select=id".to_owned(), "$select"),
        ("$top=5".to_owned(), "$top"),
        ("limit=5".to_owned(), "limit"),
        (format!("cursor={cursor}"), "cursor"),
        (format!("$skiptoken={cursor}"), "$skiptoken"),
        ("view=tiny".to_owned(), "view"),
        ("view=".to_owned(), "view"),
    ] {
        let error = read(&query)
            .expect("a query")
            .params
            .into_count()
            .expect_err("no parameter of a count");
        assert_eq!(error.status_code(), 400, "{query}");
        assert!(
            format!("{error:?}").contains(&format!("`{name}` is not a parameter of a count")),
            "{query}: {error:?}"
        );
    }
}

#[test]
fn a_query_string_is_read_to_the_search_it_asks_for() {
    let query = |text: &str| {
        let read = read(text).expect("a query");
        read.params.into_query(&read.odata)
    };
    let by_end = query("$filter=state eq 'cancelled'&$orderby=terminal_at desc&$top=7&view=long")
        .expect("a search");
    assert_eq!(by_end.filter.as_deref(), Some("state eq 'cancelled'"));
    assert_eq!(by_end.order, SearchOrder::FinishedDesc);
    assert_eq!(by_end.page.limit, Some(7));
    assert_eq!(by_end.detail.as_str(), "long");
    let plain = query("limit=3").expect("a search");
    assert_eq!(
        (plain.order, plain.page.limit),
        (SearchOrder::CreatedDesc, Some(3))
    );
    // A page size above what the engine counts with is cut later, by the
    // limit of the engine.
    let huge = query("$top=18446744073709551615").expect("a search");
    assert_eq!(huge.page.limit, Some(u32::MAX));

    // A selection is not built: it is refused and not ignored. One with
    // no field is refused by the reader of the platform before.
    let error = query("$select=id,state").expect_err("not built");
    assert_eq!(Reason::of(&error), Some(Reason::FeatureNotAvailable));
    assert_eq!(
        read("$select=").expect_err("no selection").status_code(),
        400
    );
}

#[test]
fn a_parameter_is_given_once() {
    for text in [
        "from=2030-01-02T03:04:05Z&from=2031-01-02T03:04:05Z",
        "to=2030-01-02T03:04:05Z&to=2031-01-02T03:04:05Z",
        "view=tiny&view=full",
        "$filter=priority eq 1&$filter=priority eq 2",
        "$orderby=created_at desc&$orderby=terminal_at desc",
        "limit=1&limit=2",
        "limit=1&$top=2",
        "$select=id&$select=state",
    ] {
        let error = read(text).expect_err("given twice");
        assert_eq!(error.status_code(), 400, "{text}");
    }
}

#[test]
fn a_page_is_the_page_of_the_platform() {
    let page = Page {
        items: vec![1_u8, 2],
        next_cursor: Some("next".to_owned()),
        limit: 2,
    };
    let wire = serde_json::to_value(page_of::<u8, u16>(page)).expect("json");
    assert_eq!(
        wire,
        json!({"items": [1, 2], "page_info": {"next_cursor": "next", "prev_cursor": null, "limit": 2}})
    );
    let last: Page<u8> = Page {
        items: Vec::new(),
        next_cursor: None,
        limit: 50,
    };
    let wire = serde_json::to_value(page_of::<u8, u16>(last)).expect("json");
    assert_eq!(
        wire,
        json!({"items": [], "page_info": {"next_cursor": null, "prev_cursor": null, "limit": 50}})
    );
}

/// The query of a request, read as the search route reads it.
fn read(query: &str) -> Result<SearchRequest, toolkit_canonical_errors::CanonicalError> {
    use axum::extract::FromRequestParts;
    let (mut parts, ()) = axum::http::Request::builder()
        .uri(format!("/tasks?{}", query.replace(' ', "%20")))
        .body(())
        .expect("a request")
        .into_parts();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime")
        .block_on(SearchRequest::from_request_parts(&mut parts, &()))
}

#[test]
fn a_filter_that_nests_too_deep_never_reaches_the_parser_of_the_platform() {
    // The reader of a query of the platform parses the filter, and its
    // parser calls itself once per bracket and once per `not`. On the
    // small stack of this thread it would overflow with these texts, so
    // the check of the engine must come first.
    let deep_brackets = format!("{}priority eq 1{}", "(".repeat(4_000), ")".repeat(4_000));
    let deep_nots = format!("{}priority eq 1", "not ".repeat(2_000));
    let on_a_small_stack = std::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(move || {
            // The stack is large enough for a request as it should be.
            let read_fine = read("$filter=(priority eq 1) and not (state eq 'queued')&$top=5")
                .expect("a query");
            assert_eq!(read_fine.odata.limit, Some(5));
            assert!(read_fine.odata.filter().is_some());
            assert_eq!(
                read_fine.params.filter.as_deref(),
                Some("(priority eq 1) and not (state eq 'queued')")
            );
            // The parser needs no space after `not`.
            let nots_in_one_word = format!("{}priority eq 1", "not".repeat(1_990));
            let nots_before_a_bracket = format!("{}(priority eq 1)", "not".repeat(2_000));
            for filter in [
                deep_brackets,
                deep_nots,
                nots_in_one_word,
                nots_before_a_bracket,
            ] {
                let error = read(&format!("$filter={filter}")).expect_err("refused");
                assert_eq!(error.status_code(), 400);
                assert!(format!("{error:?}").contains("nested"), "{error:?}");
            }
        })
        .expect("a thread");
    on_a_small_stack.join().expect("no overflow, no panic");
}
