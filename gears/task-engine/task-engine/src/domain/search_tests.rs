use std::collections::HashMap;

use task_engine_sdk::{SearchOrder, TaskState};
use time::OffsetDateTime;
use toolkit_odata::{CursorV1, SortDir};
use uuid::Uuid;

use super::{
    Cursor, Field, Filter, MAX_CONDITIONS, MAX_FILTER_BYTES, MAX_FILTER_DEPTH, Op, Operand, Window,
};

fn parse(raw: &str) -> Result<Filter, crate::domain::error::DomainError> {
    Filter::parse(Some(raw))
}

#[test]
fn no_filter_finds_every_task() {
    assert_eq!(Filter::parse(None).expect("a filter"), Filter::All);
    assert_eq!(parse("  ").expect("a filter"), Filter::All);
}

#[test]
fn names_become_stored_values() {
    let running = TaskState::Running.code().map_or(0, i16::from);
    let filter = parse("state eq 'running' and priority le 5").expect("a filter");
    let Filter::And(left, right) = filter else {
        panic!("two conditions");
    };
    assert_eq!(
        *left,
        Filter::Compare {
            field: Field::State,
            op: Op::Eq,
            operand: Operand::Code(running),
        }
    );
    assert_eq!(
        *right,
        Filter::Compare {
            field: Field::Priority,
            op: Op::Le,
            operand: Operand::Number(5),
        }
    );
    let several = parse("urgency in ('normal', 'critical')").expect("a filter");
    assert!(
        matches!(several, Filter::In { field: Field::Urgency, operands } if operands.len() == 2)
    );
    assert!(parse("assignee eq null").is_ok());
    assert!(parse("created_at ge 2026-01-01T00:00:00Z").is_ok());
}

#[test]
fn what_a_search_cannot_do_is_refused() {
    for raw in [
        "state eq",
        "tags eq 'a'",
        "state eq 'flying'",
        "urgency eq 'soon'",
        "state gt 'queued'",
        "priority eq 'high'",
        "priority eq 1.5",
        "contains(assignee, 'w')",
        "state eq null",
        "'queued' eq state",
        "created_at eq 'yesterday'",
    ] {
        assert!(parse(raw).is_err(), "{raw}");
    }
    let many = vec!["priority eq 1"; MAX_CONDITIONS + 1].join(" or ");
    assert!(parse(&many).is_err());
    let enough = vec!["priority eq 1"; MAX_CONDITIONS].join(" or ");
    assert!(parse(&enough).is_ok());
}

#[test]
fn queues_and_types_are_bound_to_registry_references() {
    let filter = parse("queue eq 'q.known' or type in ('t.known', 't.unknown')").expect("a filter");
    let mut names = filter.names();
    names.sort_by(|left, right| left.1.cmp(&right.1));
    assert_eq!(
        names,
        vec![
            (Field::Queue, "q.known".to_owned()),
            (Field::Type, "t.known".to_owned()),
            (Field::Type, "t.unknown".to_owned()),
        ]
    );
    let queue = Uuid::new_v4();
    let known = Uuid::new_v4();
    let references = HashMap::from([("q.known".to_owned(), queue), ("t.known".to_owned(), known)]);
    let Filter::Or(left, right) = filter.bind(&references) else {
        panic!("two conditions");
    };
    assert!(matches!(*left, Filter::Compare { operand: Operand::Id(id), .. } if id == queue));
    // A name the registry does not know matches nothing.
    assert_eq!(
        *right,
        Filter::In {
            field: Field::Type,
            operands: vec![Operand::Id(known), Operand::Id(Uuid::nil())],
        }
    );
}

#[test]
fn the_window_of_ended_tasks_is_limited() {
    let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("a time");
    let day = time::Duration::days(1);
    let default = Window::new(None, None, now, 7, 90).expect("a window");
    assert_eq!(default.ended_from, now - 7 * day);
    assert_eq!((default.from, default.to), (None, None));
    let asked = Window::new(Some(now - 90 * day), None, now, 7, 90).expect("a window");
    assert_eq!(asked.ended_from, now - 90 * day);
    assert!(Window::new(Some(now - 91 * day), None, now, 7, 90).is_err());
    assert!(Window::new(Some(now), Some(now - day), now, 7, 90).is_err());
    // An older range is fine when it is narrow enough.
    let old = Window::new(Some(now - 400 * day), Some(now - 390 * day), now, 7, 90);
    assert!(old.is_ok());
    // Only an end: the default window ends there.
    let ending = Window::new(None, Some(now - 30 * day), now, 7, 90).expect("a window");
    assert_eq!(ending.ended_from, now - 37 * day);
}

#[test]
fn a_cursor_belongs_to_its_sort_order() {
    let id = Uuid::now_v7();
    let at = OffsetDateTime::from_unix_timestamp_nanos(1_800_000_000_123_456_789).expect("a time");
    let created = Cursor::Created(id);
    let finished = Cursor::Finished(at, id);
    assert_eq!(
        Cursor::decode(
            &created.encode(None).expect("written"),
            SearchOrder::CreatedDesc,
            None
        )
        .expect("a cursor"),
        created
    );
    assert_eq!(
        Cursor::decode(
            &finished.encode(None).expect("written"),
            SearchOrder::FinishedDesc,
            None
        )
        .expect("a cursor"),
        finished
    );
    assert_eq!(
        Cursor::order_of(&created.encode(None).expect("written")).expect("an order"),
        SearchOrder::CreatedDesc
    );
    assert_eq!(
        Cursor::order_of(&finished.encode(None).expect("written")).expect("an order"),
        SearchOrder::FinishedDesc
    );
    assert!(
        Cursor::decode(
            &created.encode(None).expect("written"),
            SearchOrder::FinishedDesc,
            None
        )
        .is_err()
    );
    assert!(
        Cursor::decode(
            &finished.encode(None).expect("written"),
            SearchOrder::CreatedDesc,
            None
        )
        .is_err()
    );
    // The texts of a cursor before the platform's, and no cursor at all.
    let old = format!("c.{}", id.simple());
    for text in [
        "",
        "c",
        "c.x",
        "f.1",
        "f.x.y",
        "z.1",
        "c.1.2.3",
        old.as_str(),
    ] {
        assert!(
            Cursor::decode(text, SearchOrder::CreatedDesc, None).is_err(),
            "{text}"
        );
        assert!(Cursor::order_of(text).is_err(), "{text}");
    }
}

/// A cursor as the platform writes it, with every part given.
fn platform_cursor(keys: &[&str], order: SortDir, signed: &str, direction: &str) -> String {
    CursorV1 {
        k: keys.iter().map(|key| (*key).to_owned()).collect(),
        o: order,
        s: signed.to_owned(),
        f: None,
        d: direction.to_owned(),
    }
    .encode()
    .expect("a cursor")
}

#[test]
fn a_cursor_is_a_cursor_of_the_platform() {
    let id = Uuid::now_v7();
    let at = OffsetDateTime::from_unix_timestamp_nanos(1_800_000_000_123_456_789).expect("a time");

    // What the engine writes, the reader of the platform reads: the keys
    // of the last task, the order with the id that breaks a tie, the
    // direction, and the fingerprint of the filter.
    let created = CursorV1::decode(&Cursor::Created(id).encode(Some("abc")).expect("written"))
        .expect("readable");
    assert_eq!(created.k, vec![id.simple().to_string()]);
    assert_eq!(created.s, "-created_at,-id");
    assert_eq!((created.o, created.d.as_str()), (SortDir::Desc, "fwd"));
    assert_eq!(created.f.as_deref(), Some("abc"));
    let finished = CursorV1::decode(&Cursor::Finished(at, id).encode(None).expect("written"))
        .expect("readable");
    assert_eq!(
        finished.k,
        vec!["1800000000123456789".to_owned(), id.simple().to_string()]
    );
    assert_eq!(finished.s, "-terminal_at,-id");
    assert_eq!(finished.f, None);

    // A cursor of the platform that is no cursor of a search.
    let task = id.simple().to_string();
    let nanos = "1800000000123456789";
    for (text, order, why) in [
        (
            platform_cursor(&[&task], SortDir::Desc, "-created_at,-id", "bwd"),
            SearchOrder::CreatedDesc,
            "a search does not page backward",
        ),
        (
            platform_cursor(&[&task], SortDir::Asc, "-created_at,-id", "fwd"),
            SearchOrder::CreatedDesc,
            "an ascending cursor",
        ),
        (
            platform_cursor(&[&task], SortDir::Desc, "+created_at,+id", "fwd"),
            SearchOrder::CreatedDesc,
            "an ascending order",
        ),
        (
            platform_cursor(&[&task], SortDir::Desc, "-created_at", "fwd"),
            SearchOrder::CreatedDesc,
            "no tiebreaker",
        ),
        (
            platform_cursor(&[&task], SortDir::Desc, "-priority,-id", "fwd"),
            SearchOrder::CreatedDesc,
            "the order of another list",
        ),
        (
            platform_cursor(&["x"], SortDir::Desc, "-created_at,-id", "fwd"),
            SearchOrder::CreatedDesc,
            "no id",
        ),
        (
            platform_cursor(&[&task, &task], SortDir::Desc, "-created_at,-id", "fwd"),
            SearchOrder::CreatedDesc,
            "too many keys",
        ),
        (
            platform_cursor(&[&task], SortDir::Desc, "-terminal_at,-id", "fwd"),
            SearchOrder::FinishedDesc,
            "too few keys",
        ),
        (
            platform_cursor(&["soon", &task], SortDir::Desc, "-terminal_at,-id", "fwd"),
            SearchOrder::FinishedDesc,
            "no time",
        ),
        (
            platform_cursor(
                &["9999999999999999999999999999999999999", &task],
                SortDir::Desc,
                "-terminal_at,-id",
                "fwd",
            ),
            SearchOrder::FinishedDesc,
            "a time out of range",
        ),
        (
            platform_cursor(&[nanos, "x"], SortDir::Desc, "-terminal_at,-id", "fwd"),
            SearchOrder::FinishedDesc,
            "no id after the time",
        ),
    ] {
        assert!(Cursor::decode(&text, order, None).is_err(), "{why}");
    }
    assert!(
        Cursor::order_of(&platform_cursor(
            &[&task],
            SortDir::Desc,
            "-priority,-id",
            "fwd"
        ))
        .is_err()
    );
}

#[test]
fn a_cursor_belongs_to_the_filter_of_its_search() {
    let id = Uuid::now_v7();
    let (_, queued) = Filter::read(Some("state eq 'queued'")).expect("a filter");
    let (_, same) = Filter::read(Some("  state eq 'queued' ")).expect("a filter");
    let (_, running) = Filter::read(Some("state eq 'running'")).expect("a filter");
    let (all, none) = Filter::read(None).expect("no filter");
    assert_eq!(all, Filter::All);
    assert!(queued.is_some());
    assert_eq!(queued, same);
    assert_ne!(queued, running);
    assert_eq!(none, None);
    assert_eq!(Filter::read(Some("   ")).expect("no filter").1, None);

    let order = SearchOrder::CreatedDesc;
    let of_queued = Cursor::Created(id)
        .encode(queued.as_deref())
        .expect("written");
    let of_all = Cursor::Created(id).encode(None).expect("written");
    assert!(Cursor::decode(&of_queued, order, queued.as_deref()).is_ok());
    assert!(Cursor::decode(&of_all, order, None).is_ok());
    // As the platform has it: a filter added to a search without one
    // only narrows the pages that follow.
    assert!(Cursor::decode(&of_all, order, queued.as_deref()).is_ok());
    for (text, fingerprint, why) in [
        (&of_queued, running.as_deref(), "another filter"),
        (&of_queued, None, "the filter was taken away"),
    ] {
        let error = Cursor::decode(text, order, fingerprint).expect_err(why);
        assert!(
            error.to_string().contains("another filter"),
            "{why}: {error}"
        );
    }
}

#[test]
fn a_window_without_a_limit_takes_any_range() {
    let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("a time");
    let day = time::Duration::days(1);
    let wide = Window::new(Some(now - 5_000 * day), None, now, 7, 0).expect("a window");
    assert_eq!(wide.ended_from, now - 5_000 * day);
    // The default window still applies when the search names none.
    let default = Window::new(None, None, now, 7, 0).expect("a window");
    assert_eq!(default.ended_from, now - 7 * day);
    // A default longer than the calendar starts at the beginning of time.
    let all = Window::new(None, None, now, u32::MAX, 0).expect("a window");
    assert_eq!(all.ended_from, OffsetDateTime::UNIX_EPOCH);
    // A range that ends before it starts is still wrong.
    assert!(Window::new(Some(now), Some(now - day), now, 7, 0).is_err());
}

#[test]
fn a_filter_names_one_type_or_none() {
    let export = "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~";
    let import = "gts.cf.core.tasks.task.v1~acme.app.jobs.import.v1~";
    let only = |raw: &str| parse(raw).expect("a filter").only_type().map(str::to_owned);
    assert_eq!(
        only(&format!("type eq '{export}'")),
        Some(export.to_owned())
    );
    assert_eq!(
        only(&format!("state eq 'completed' and type eq '{export}'")),
        Some(export.to_owned())
    );
    assert_eq!(
        only(&format!("type eq '{export}' and type eq '{export}'")),
        Some(export.to_owned())
    );
    // Tasks of other types can match: the search is not of one type.
    assert_eq!(only("state eq 'completed'"), None);
    assert_eq!(only(&format!("type ne '{export}'")), None);
    assert_eq!(
        only(&format!("type eq '{export}' or state eq 'completed'")),
        None
    );
    assert_eq!(
        only(&format!("type eq '{export}' and type eq '{import}'")),
        None
    );
    assert_eq!(only(&format!("type in ('{export}')")), None);
    assert_eq!(
        parse("")
            .ok()
            .and_then(|f| f.only_type().map(str::to_owned)),
        None
    );
}

fn problem_of(raw: &str) -> String {
    match parse(raw).expect_err("refused") {
        crate::domain::error::DomainError::Invalid { field, problem, .. } => {
            assert_eq!(field, "filter");
            problem
        }
        other => panic!("expected a refused filter, got {other:?}"),
    }
}

#[test]
fn a_filter_that_is_too_long_is_refused_before_it_is_parsed() {
    // Valid text, only too much of it.
    let mut raw = String::from("priority eq 1");
    while raw.len() <= MAX_FILTER_BYTES {
        raw.push_str(" or priority eq 1");
    }
    assert!(problem_of(&raw).contains("bytes long"));
}

#[test]
fn a_filter_that_nests_too_deep_is_refused_before_it_is_parsed() {
    // The parser calls itself once per bracket and once per `not`. A text
    // of a few kilobytes that nests thousands of levels must never reach
    // it: these run on a thread with a small stack, where the parser
    // would overflow.
    let deep_brackets = format!("{}priority eq 1{}", "(".repeat(4_000), ")".repeat(4_000));
    let deep_nots = format!("{}priority eq 1", "not ".repeat(2_000));
    // The parser needs no space after `not`: these nest as deep.
    let nots_in_one_word = format!("{}priority eq 1", "not".repeat(1_990));
    let nots_before_a_bracket = format!("{}(priority eq 1)", "not".repeat(2_000));
    let unclosed = "(".repeat(8_000);
    let on_a_small_stack = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            [
                deep_brackets,
                deep_nots,
                nots_in_one_word,
                nots_before_a_bracket,
                unclosed,
            ]
            .iter()
            .map(|raw| problem_of(raw))
            .collect::<Vec<_>>()
        })
        .expect("a thread")
        .join()
        .expect("no overflow, no panic");
    for problem in on_a_small_stack {
        assert!(problem.contains("nested"), "{problem}");
    }
}

#[test]
fn nesting_up_to_the_limit_is_read() {
    let brackets = format!(
        "{}priority eq 1{}",
        "(".repeat(MAX_FILTER_DEPTH),
        ")".repeat(MAX_FILTER_DEPTH)
    );
    assert!(parse(&brackets).is_ok());
    let one_more = format!("({brackets})");
    assert!(problem_of(&one_more).contains("nested"));
    assert!(parse("not (not (priority eq 1))").is_ok());
    // Brackets and the word `not` inside a text are text, not nesting.
    let quoted = format!("assignee eq '{}'", "( not ".repeat(100));
    assert!(parse(&quoted).is_ok());
    // `not` needs no space after it for the parser, so it counts with one
    // and without: up to the limit it is read, one more is refused.
    let run = |nots: usize| format!("{}priority eq 1", "not".repeat(nots));
    assert!(parse(&run(MAX_FILTER_DEPTH)).is_ok());
    assert!(problem_of(&run(MAX_FILTER_DEPTH + 1)).contains("nested"));
    assert!(parse("not(not(priority eq 1))").is_ok());
    // A word that only starts with `not` is the operator and a shorter
    // word for the parser, so it counts too. No field of a search starts
    // with it.
    let named = vec!["notes eq 1"; MAX_FILTER_DEPTH + 1].join(" and ");
    assert!(problem_of(&named).contains("nested"));
    // `not` inside a word, or in another case, is no operator.
    let inside = vec!["cannot eq 1"; MAX_FILTER_DEPTH + 1].join(" and ");
    assert!(!problem_of(&inside).contains("nested"));
}

#[test]
fn a_field_has_the_one_name_the_document_offers() {
    assert!(parse("state eq 'queued'").is_ok());
    for raw in [
        "STATE eq 'queued'",
        "State eq 'queued'",
        "task/state eq 'queued'",
        "x/y/priority gt 1",
    ] {
        assert!(parse(raw).is_err(), "{raw}");
    }
}

#[test]
fn a_cursor_names_a_time_a_task_can_have_ended_at() {
    let task = Uuid::now_v7().simple().to_string();
    let finished = |nanos: &str| {
        Cursor::decode(
            &platform_cursor(&[nanos, &task], SortDir::Desc, "-terminal_at,-id", "fwd"),
            SearchOrder::FinishedDesc,
            None,
        )
    };
    assert!(finished("0").is_ok());
    assert!(finished("1800000000123456789").is_ok());
    assert!(finished("9223372036854775807").is_ok());
    // Before 1970, and after what a database compares with.
    for nanos in [
        "-1",
        "-377000000000000000000",
        "9223372036854775808",
        "253402300800000000000",
    ] {
        assert!(finished(nanos).is_err(), "{nanos}");
    }
}

#[test]
fn a_cursor_that_is_refused_says_why_in_the_words_of_the_platform() {
    let reason = |error: crate::domain::error::DomainError| match error {
        crate::domain::error::DomainError::Invalid { field, reason, .. } => {
            assert_eq!(field, "cursor");
            reason
        }
        other => panic!("expected a refused cursor, got {other:?}"),
    };
    let id = Uuid::now_v7();
    let order = SearchOrder::CreatedDesc;
    assert_eq!(
        reason(Cursor::decode("no-cursor", order, None).expect_err("no cursor")),
        "INVALID_CURSOR"
    );
    assert_eq!(
        reason(Cursor::order_of("no-cursor").expect_err("no cursor")),
        "INVALID_CURSOR"
    );
    let of_a_filter = Cursor::Created(id).encode(Some("abc")).expect("written");
    assert_eq!(
        reason(Cursor::decode(&of_a_filter, order, Some("xyz")).expect_err("another filter")),
        "FILTER_MISMATCH"
    );
    let plain = Cursor::Created(id).encode(None).expect("written");
    assert_eq!(
        reason(Cursor::decode(&plain, SearchOrder::FinishedDesc, None).expect_err("another order")),
        "ORDER_MISMATCH"
    );
}
