use uuid::Uuid;

use super::*;
use crate::error::{INVALID_CURSOR, INVALID_LIMIT};
use crate::models::TenantStatus;

fn tid(n: u128) -> TenantId {
    TenantId(Uuid::from_u128(n))
}

fn node(id: u128, parent: u128) -> TenantRef {
    TenantRef::new(tid(id), TenantStatus::Active).with_parent_id(tid(parent))
}

fn root() -> TenantRef {
    TenantRef::new(tid(1), TenantStatus::Active)
}

/// 1 ─ 10 ─ 11
///   └ 20 ─ 21
///        └ 22
///   └ 30
fn tree() -> Vec<TenantRef> {
    vec![
        node(30, 1),
        node(20, 1),
        node(22, 20),
        node(21, 20),
        node(10, 1),
        node(11, 10),
    ]
}

fn ids(page: &GetDescendantsPage) -> Vec<u128> {
    page.items.iter().map(|t| t.id.0.as_u128()).collect()
}

fn reason(err: &CanonicalError) -> String {
    format!("{err:?}")
}

#[test]
fn one_page_in_pre_order_with_siblings_by_id() {
    let page = paginate(root(), tree(), &GetDescendantsOptions::new()).unwrap();
    assert_eq!(ids(&page), [10, 11, 20, 21, 22, 30]);
    assert_eq!(page.tenant, root());
    assert!(page.page_info.next_cursor.is_none());
}

#[test]
fn pages_of_one_cover_the_walk_and_the_last_has_no_cursor() {
    let mut options = GetDescendantsOptions::new().with_limit(1);
    let mut seen = Vec::new();
    loop {
        let page = paginate(root(), tree(), &options).unwrap();
        assert_eq!(page.items.len(), 1);
        seen.extend(ids(&page));
        match page.page_info.next_cursor {
            Some(cursor) => options = options.with_cursor(cursor),
            None => break,
        }
    }
    assert_eq!(seen, [10, 11, 20, 21, 22, 30]);
}

#[test]
fn a_page_that_ends_exactly_at_the_last_tenant_has_no_cursor() {
    let page = paginate(root(), tree(), &GetDescendantsOptions::new().with_limit(6)).unwrap();
    assert_eq!(page.items.len(), 6);
    assert!(page.page_info.next_cursor.is_none());
    let page = paginate(root(), tree(), &GetDescendantsOptions::new().with_limit(5)).unwrap();
    assert!(page.page_info.next_cursor.is_some());
}

#[test]
fn a_tenant_moved_past_the_cursor_can_appear_again() {
    let first = paginate(root(), tree(), &GetDescendantsOptions::new().with_limit(2)).unwrap();
    assert_eq!(ids(&first), [10, 11]);
    let mut moved = tree();
    let child = moved.iter_mut().find(|t| t.id == tid(11)).unwrap();
    child.parent_id = Some(tid(20));
    let options = GetDescendantsOptions::new().with_cursor(first.page_info.next_cursor.unwrap());
    let next = paginate(root(), moved, &options).unwrap();
    assert_eq!(ids(&next), [20, 11, 21, 22, 30]);
}

#[test]
fn resumes_after_a_deleted_last_tenant() {
    let first = paginate(root(), tree(), &GetDescendantsOptions::new().with_limit(3)).unwrap();
    assert_eq!(ids(&first), [10, 11, 20]);
    // 20 and its subtree are deleted between the pages.
    let shrunk: Vec<TenantRef> = tree()
        .into_iter()
        .filter(|t| ![20, 21, 22].contains(&t.id.0.as_u128()))
        .collect();
    let options = GetDescendantsOptions::new()
        .with_limit(3)
        .with_cursor(first.page_info.next_cursor.unwrap());
    let next = paginate(root(), shrunk, &options).unwrap();
    assert_eq!(ids(&next), [30]);
}

#[test]
fn a_new_tenant_after_the_cursor_is_emitted_and_none_twice() {
    let first = paginate(root(), tree(), &GetDescendantsOptions::new().with_limit(2)).unwrap();
    assert_eq!(ids(&first), [10, 11]);
    let mut grown = tree();
    grown.push(node(5, 10)); // before the cursor: missed
    grown.push(node(23, 20)); // after the cursor: emitted
    let options = GetDescendantsOptions::new().with_cursor(first.page_info.next_cursor.unwrap());
    let next = paginate(root(), grown, &options).unwrap();
    assert_eq!(ids(&next), [20, 21, 22, 23, 30]);
}

#[test]
fn barriers_prune_under_respect_only() {
    let mut nodes = tree();
    nodes.retain(|t| t.id != tid(20));
    nodes.push(node(20, 1).with_self_managed(true));
    let respect = paginate(root(), nodes.clone(), &GetDescendantsOptions::new()).unwrap();
    assert_eq!(ids(&respect), [10, 11, 30]);
    let ignore = paginate(
        root(),
        nodes,
        &GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
    )
    .unwrap();
    assert_eq!(ids(&ignore), [10, 11, 20, 21, 22, 30]);
}

#[test]
fn the_status_filter_selects_emission_not_the_walk() {
    let mut nodes = tree();
    nodes.retain(|t| t.id != tid(20));
    nodes.push(TenantRef::new(tid(20), TenantStatus::Suspended).with_parent_id(tid(1)));
    let page = paginate(
        root(),
        nodes,
        &GetDescendantsOptions::new().with_status([TenantStatus::Active]),
    )
    .unwrap();
    assert_eq!(ids(&page), [10, 11, 21, 22, 30]);
}

#[test]
fn max_depth_bounds_the_walk() {
    let page = paginate(
        root(),
        tree(),
        &GetDescendantsOptions::new().with_max_depth(1),
    )
    .unwrap();
    assert_eq!(ids(&page), [10, 20, 30]);
    let page = paginate(
        root(),
        tree(),
        &GetDescendantsOptions::new().with_max_depth(0),
    )
    .unwrap();
    assert!(page.items.is_empty());
}

#[test]
fn unreachable_and_repeated_tenants_are_ignored() {
    let mut nodes = tree();
    nodes.push(node(99, 98)); // parent not in the subtree
    nodes.push(node(10, 1)); // repeated
    nodes.push(root()); // the starting tenant itself
    let page = paginate(root(), nodes, &GetDescendantsOptions::new()).unwrap();
    assert_eq!(ids(&page), [10, 11, 20, 21, 22, 30]);
}

#[test]
fn limit_bounds() {
    for limit in [0, MAX_DESCENDANTS_LIMIT + 1] {
        let err = paginate(
            root(),
            tree(),
            &GetDescendantsOptions::new().with_limit(limit),
        )
        .unwrap_err();
        assert!(reason(&err).contains(INVALID_LIMIT), "{limit}: {err:?}");
        assert!(
            validate_descendants_options(tid(1), &GetDescendantsOptions::new().with_limit(limit))
                .is_err()
        );
    }
    for limit in [1, MAX_DESCENDANTS_LIMIT] {
        assert!(
            paginate(
                root(),
                tree(),
                &GetDescendantsOptions::new().with_limit(limit)
            )
            .is_ok()
        );
    }
}

fn first_cursor(options: &GetDescendantsOptions) -> DescendantsCursor {
    paginate(root(), tree(), &options.clone().with_limit(1))
        .unwrap()
        .page_info
        .next_cursor
        .unwrap()
}

#[test]
fn a_cursor_is_bound_to_its_query() {
    let base = GetDescendantsOptions::new().with_status([TenantStatus::Active]);
    let cursor = first_cursor(&base);
    assert!(
        validate_descendants_options(tid(1), &base.clone().with_cursor(cursor.clone())).is_ok()
    );

    // The status filter is a set: order and repetition do not change the query.
    let same = GetDescendantsOptions::new()
        .with_status([TenantStatus::Active, TenantStatus::Active])
        .with_cursor(cursor.clone());
    assert!(validate_descendants_options(tid(1), &same).is_ok());

    let others = [
        (tid(2), base.clone()),
        (tid(1), GetDescendantsOptions::new()),
        (tid(1), base.clone().with_barrier_mode(BarrierMode::Ignore)),
        (tid(1), base.with_max_depth(5)),
        (
            tid(1),
            GetDescendantsOptions::new().with_status([TenantStatus::Active, TenantStatus::Deleted]),
        ),
    ];
    for (id, options) in others {
        let err =
            validate_descendants_options(id, &options.with_cursor(cursor.clone())).unwrap_err();
        assert!(reason(&err).contains(INVALID_CURSOR), "{err:?}");
    }
}

#[test]
fn the_page_size_is_not_part_of_the_query() {
    let cursor = first_cursor(&GetDescendantsOptions::new());
    let page = paginate(
        root(),
        tree(),
        &GetDescendantsOptions::new()
            .with_limit(100)
            .with_cursor(cursor),
    )
    .unwrap();
    assert_eq!(ids(&page), [11, 20, 21, 22, 30]);
}

#[test]
fn garbage_and_oversize_cursors_are_refused() {
    let binding = binding(tid(1), &GetDescendantsOptions::new());
    let good = encode(&binding, &[tid(10)]).unwrap();
    let mut bytes = URL_SAFE_NO_PAD.decode(good.as_str()).unwrap();

    let mut wrong_version = bytes.clone();
    wrong_version[0] = 2;
    let empty_path = bytes[..HEADER_LEN].to_vec();
    let mut torn = bytes.clone();
    torn.pop();
    bytes.extend_from_slice(&[0u8; 16]);
    let two_ids = bytes;

    let cursors = [
        "garbage!".to_owned(),
        String::new(),
        URL_SAFE_NO_PAD.encode(wrong_version),
        URL_SAFE_NO_PAD.encode(empty_path),
        URL_SAFE_NO_PAD.encode(torn),
        "A".repeat(MAX_CURSOR_BYTES + 1),
    ];
    for token in cursors {
        let options =
            GetDescendantsOptions::new().with_cursor(DescendantsCursor::from_token(token.clone()));
        let err = validate_descendants_options(tid(1), &options).unwrap_err();
        assert!(reason(&err).contains(INVALID_CURSOR), "{token}: {err:?}");
    }
    let options = GetDescendantsOptions::new().with_cursor(DescendantsCursor::from_token(
        URL_SAFE_NO_PAD.encode(two_ids),
    ));
    assert!(validate_descendants_options(tid(1), &options).is_ok());
}

#[test]
fn a_cursor_of_the_deepest_path_fits_and_one_deeper_does_not() {
    let binding = binding(tid(1), &GetDescendantsOptions::new());
    let deepest: Vec<TenantId> = (0..MAX_CURSOR_DEPTH as u128)
        .map(|n| tid(1000 + n))
        .collect();
    let cursor = encode(&binding, &deepest).unwrap();
    assert_eq!(cursor.as_str().len(), MAX_CURSOR_BYTES);
    assert_eq!(decode(&cursor, &binding).unwrap(), deepest);

    // A client can supply a well-formed path deeper than our encoder permits.
    let mut bytes = URL_SAFE_NO_PAD.decode(cursor.as_str()).unwrap();
    bytes.extend_from_slice(tid(9).0.as_bytes());
    let oversized = DescendantsCursor::from_token(URL_SAFE_NO_PAD.encode(bytes));
    assert!(reason(&decode(&oversized, &binding).unwrap_err()).contains(INVALID_CURSOR));

    let mut deeper = deepest;
    deeper.push(tid(9));
    let err = encode(&binding, &deeper).unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[test]
fn a_plugin_reads_and_issues_the_cursors_of_paginate() {
    let query = GetDescendantsOptions::new().with_status([TenantStatus::Active]);
    assert_eq!(resume_path(tid(1), &query).unwrap(), None);

    // The walk is 10, 11, 20, 21, 22, 30: a page of four ends at 21, below 20.
    let page = paginate(root(), tree(), &query.clone().with_limit(4)).unwrap();
    let cursor = page.page_info.next_cursor.unwrap();
    let path = vec![tid(20), tid(21)];
    assert_eq!(cursor_after(tid(1), &query, &path).unwrap(), cursor);
    let next = query.with_cursor(cursor.clone());
    assert_eq!(resume_path(tid(1), &next).unwrap(), Some(path));

    // Read for another query, it is the caller's bad cursor.
    let other = GetDescendantsOptions::new().with_cursor(cursor);
    let err = resume_path(tid(1), &other).unwrap_err();
    assert!(reason(&err).contains(INVALID_CURSOR), "{err:?}");
    let err = resume_path(tid(2), &next).unwrap_err();
    assert!(reason(&err).contains(INVALID_CURSOR), "{err:?}");
}

#[test]
fn a_plugin_s_cursor_needs_a_path_within_the_depth() {
    let query = GetDescendantsOptions::new();
    let err = cursor_after(tid(1), &query, &[]).unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");

    let mut path: Vec<TenantId> = (0..MAX_CURSOR_DEPTH as u128)
        .map(|n| tid(1000 + n))
        .collect();
    cursor_after(tid(1), &query, &path).unwrap();
    path.push(tid(9));
    let err = cursor_after(tid(1), &query, &path).unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[test]
fn a_page_ending_below_the_cursor_depth_fails_internal() {
    // A chain 1 → 2 → … deeper than MAX_CURSOR_DEPTH, paged one at a time.
    let depth = MAX_CURSOR_DEPTH as u128 + 2;
    let chain: Vec<TenantRef> = (2..=depth + 1).map(|n| node(n, n - 1)).collect();
    let options =
        GetDescendantsOptions::new().with_limit(u32::try_from(MAX_CURSOR_DEPTH).unwrap() + 1);
    let err = paginate(root(), chain.clone(), &options).unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    // The same walk in one page needs no cursor.
    let options = GetDescendantsOptions::new().with_limit(MAX_DESCENDANTS_LIMIT);
    assert_eq!(
        paginate(root(), chain, &options).unwrap().items.len(),
        depth as usize
    );
}

#[test]
fn the_walk_progress_compares_paths_not_tokens_or_ids() {
    let query = GetDescendantsOptions::new();
    let token = |path: &[u128]| {
        let path: Vec<TenantId> = path.iter().map(|n| tid(*n)).collect();
        encode(&binding(tid(1), &query), &path).unwrap()
    };

    // 26 before 52, although their tokens sort the other way round.
    let (first, second) = (token(&[26]), token(&[52]));
    assert!(first.as_str() > second.as_str());
    let mut progress = WalkProgress::new(tid(1), &query);
    progress.advance(&first, tid(26)).unwrap();
    progress.advance(&second, tid(52)).unwrap();
    progress.advance(&first, tid(26)).unwrap_err();

    // Down to a child with a smaller id, then to the next sibling of its parent.
    let mut progress = WalkProgress::new(tid(1), &query);
    for path in [&[50][..], &[50, 10][..], &[50, 70][..], &[60][..]] {
        progress
            .advance(&token(path), tid(*path.last().unwrap()))
            .unwrap();
    }
    // Back to the subtree already read, although 70 is the largest id so far.
    progress.advance(&token(&[50, 70]), tid(70)).unwrap_err();
}

#[test]
fn the_walk_progress_follows_the_cursors_of_paginate() {
    let query = GetDescendantsOptions::new().with_status([TenantStatus::Active]);
    let mut progress = WalkProgress::new(tid(1), &query);
    let mut options = query.with_limit(1);
    let mut cursors = 0;
    loop {
        let page = paginate(root(), tree(), &options).unwrap();
        let Some(cursor) = page.page_info.next_cursor else {
            break;
        };
        let last = page.items.last().unwrap().id;
        progress.advance(&cursor, last).unwrap();
        options = options.with_cursor(cursor);
        cursors += 1;
    }
    assert_eq!(cursors, tree().len() - 1);
}
