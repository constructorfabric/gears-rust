use serde_json::json;

use super::*;
use crate::{CursorV1, OrderKey, PageInfo, SortDir, parse_filter_string};

#[derive(Clone)]
struct Info {
    url: Option<String>,
}

struct Item {
    id: u64,
    note: Option<String>,
    info: Info,
}

crate::selectable_fields! {
    struct ItemFields of Item {
        id: u64 = "id" => id;
        note: Option<String> = "note" => note;
        url: Option<String> = "info.url" => info.url, none_when_omitted;
    }
}

/// What the derive emits, written by hand: this crate cannot use its own derive.
#[derive(Debug, PartialEq)]
struct View {
    id: u64,
    url: Option<String>,
}

impl Projection for View {
    type Fields = ItemFields;
    const SELECT: &'static [&'static str] = &[ItemFields::id().path(), ItemFields::url().path()];

    fn project(row: &Item) -> Self {
        Self {
            id: ItemFields::id().read(row),
            url: ItemFields::url().read(row),
        }
    }

    fn decode(item: &PartialItem) -> Result<Self, ProjectionError> {
        Ok(Self {
            id: ItemFields::id().decode(item)?,
            url: ItemFields::url().decode(item)?,
        })
    }
}

fn view(id: u64, url: Option<&str>) -> View {
    View {
        id,
        url: url.map(str::to_owned),
    }
}

#[test]
fn local_and_partial_items_give_the_same_view() {
    for url in [None, Some("https://a")] {
        let item = Item {
            id: 7,
            note: None,
            info: Info {
                url: url.map(str::to_owned),
            },
        };
        let mut info = json!({});
        if let Some(url) = url {
            info["url"] = json!(url);
        }
        let partial = json!({ "id": 7, "info": info, "not_selected": [1] });
        assert_eq!(View::project(&item), view(7, url));
        assert_eq!(View::decode(&partial), Ok(view(7, url)));
    }
}

#[test]
fn an_omitted_key_is_none_only_where_the_mapping_says_so() {
    let note = ItemFields::note();
    assert_eq!(
        note.decode(&json!({ "id": 1 })),
        Err(ProjectionError::Missing("note"))
    );
    assert_eq!(note.decode(&json!({ "note": null })), Ok(None));
    assert_eq!(
        note.decode(&json!({ "note": "x" })),
        Ok(Some("x".to_owned()))
    );

    let url = ItemFields::url();
    assert_eq!(url.decode(&json!({ "info": {} })), Ok(None));
    assert_eq!(url.decode(&json!({ "info": { "url": null } })), Ok(None));
}

#[test]
fn a_missing_or_malformed_parent_is_an_error() {
    let url = ItemFields::url();
    assert_eq!(
        url.decode(&json!({ "id": 1 })),
        Err(ProjectionError::Missing("info.url"))
    );
    for info in [json!(null), json!("text"), json!([])] {
        assert_eq!(
            url.decode(&json!({ "info": info })),
            Err(ProjectionError::Invalid("info.url"))
        );
    }
}

#[test]
fn a_value_of_another_type_is_an_error() {
    for id in [json!(null), json!("7"), json!(-1)] {
        assert_eq!(
            View::decode(&json!({ "id": id, "info": {} })),
            Err(ProjectionError::Invalid("id"))
        );
    }
}

#[test]
fn a_page_with_a_malformed_item_is_refused_and_a_good_one_keeps_its_info() {
    let page_info = PageInfo {
        next_cursor: Some("next".to_owned()),
        prev_cursor: None,
        limit: 2,
    };
    let page = |items| Page {
        items,
        page_info: page_info.clone(),
    };
    let good = decode_page::<View>(page(vec![json!({ "id": 1, "info": {} })])).unwrap();
    assert_eq!(good, page_of(vec![view(1, None)], &page_info));

    let bad = page(vec![json!({ "id": 1, "info": {} }), json!({ "id": 2 })]);
    let error = decode_page::<View>(bad).unwrap_err();
    assert_eq!(error.status_code(), 500);
}

fn page_of(items: Vec<View>, page_info: &PageInfo) -> Page<View> {
    Page {
        items,
        page_info: page_info.clone(),
    }
}

#[test]
fn the_remote_query_adds_the_selection_and_the_local_one_binds_the_filter() {
    let filter = parse_filter_string("id eq 1").unwrap().into_expr();
    let query = ODataQuery::new().with_filter(filter).with_limit(5);

    let remote = remote_query::<View>(&query).unwrap();
    assert_eq!(remote.selected_fields().unwrap(), ["id", "info.url"]);
    assert_eq!(remote.limit, Some(5));

    let local = local_query(&query).unwrap();
    assert_eq!(local.filter_hash, short_filter_hash(query.filter()));
    assert!(local.filter_hash.is_some() && !local.has_select());
}

#[test]
fn the_local_query_takes_the_order_from_the_cursor_like_the_wire() {
    let cursor = CursorV1 {
        k: vec!["1".to_owned()],
        o: SortDir::Asc,
        s: "+id".to_owned(),
        f: None,
        d: "fwd".to_owned(),
    };
    let order = ODataOrderBy(vec![OrderKey {
        field: "id".to_owned(),
        dir: SortDir::Asc,
    }]);
    let query = ODataQuery::new().with_order(order);
    assert!(!local_query(&query).unwrap().order.is_empty());
    let next = query.with_cursor(cursor);
    assert!(local_query(&next).unwrap().order.is_empty());
}

/// Pagination would raise it to one, and the extractor of a remote provider
/// refuses it.
#[test]
fn the_local_query_refuses_a_limit_of_zero_like_the_wire() {
    let error = local_query(&ODataQuery::new().with_limit(0)).unwrap_err();
    let wire = CanonicalError::from(crate::Error::InvalidLimit);
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.to_string(), wire.to_string());
    assert_eq!(
        local_query(&ODataQuery::new().with_limit(1)).unwrap().limit,
        Some(1)
    );
}

#[test]
fn a_selection_beside_the_result_type_is_refused() {
    let query = ODataQuery::new().with_select(vec!["id".to_owned()]);
    for error in [
        local_query(&query).unwrap_err(),
        remote_query::<View>(&query).unwrap_err(),
    ] {
        assert_eq!(error.status_code(), 400);
    }
}
