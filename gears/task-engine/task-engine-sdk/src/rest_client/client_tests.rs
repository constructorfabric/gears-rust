//! What the client sends to an engine.

use time::OffsetDateTime;

use super::search_query;
use crate::enums::{DetailLevel, SearchOrder};
use crate::models::{PageRequest, SearchQuery};

/// The pairs of a query string, decoded.
fn pairs(query: &str) -> Vec<(String, String)> {
    let query = query.strip_prefix('?').unwrap_or(query);
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').expect("a name and a value");
            let decode = |text: &str| urlencoding::decode(text).expect("utf-8").into_owned();
            (decode(name), decode(value))
        })
        .collect()
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

#[test]
fn a_search_names_its_order_as_the_platform_does() {
    for (order, text) in [
        (SearchOrder::CreatedDesc, "created_at desc"),
        (SearchOrder::FinishedDesc, "terminal_at desc"),
    ] {
        let search = SearchQuery {
            filter: Some("state eq 'queued'".to_owned()),
            order,
            detail: DetailLevel::Tiny,
            page: PageRequest {
                cursor: None,
                limit: Some(7),
            },
            ..SearchQuery::default()
        };
        assert_eq!(
            pairs(&search_query(&search, true)),
            [
                pair("$filter", "state eq 'queued'"),
                pair("$orderby", text),
                pair("view", "tiny"),
                pair("limit", "7"),
            ]
        );
    }
}

#[test]
fn a_search_with_a_cursor_names_no_order() {
    // An engine refuses a request that names both: the cursor keeps the
    // order of its search.
    let search = SearchQuery {
        order: SearchOrder::FinishedDesc,
        page: PageRequest {
            cursor: Some("the-cursor".to_owned()),
            limit: None,
        },
        ..SearchQuery::default()
    };
    assert_eq!(
        pairs(&search_query(&search, true)),
        [pair("view", "short"), pair("cursor", "the-cursor")]
    );
}

#[test]
fn a_count_sends_the_filter_and_the_time_range_only() {
    // An engine refuses a count with an order, a view, a cursor or a
    // page size.
    let at = OffsetDateTime::from_unix_timestamp(1_900_000_000).expect("a time");
    let search = SearchQuery {
        filter: Some("priority gt 5".to_owned()),
        order: SearchOrder::FinishedDesc,
        from: Some(at),
        to: Some(at + time::Duration::days(1)),
        detail: DetailLevel::Full,
        page: PageRequest {
            cursor: Some("the-cursor".to_owned()),
            limit: Some(3),
        },
    };
    assert_eq!(
        pairs(&search_query(&search, false)),
        [
            pair("$filter", "priority gt 5"),
            pair("from", "2030-03-17T17:46:40Z"),
            pair("to", "2030-03-18T17:46:40Z"),
        ]
    );
}
