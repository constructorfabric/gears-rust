use serde::{Deserialize, Serialize};
use time::UtcDateTime;

#[derive(Serialize, Deserialize)]
struct Holder {
    #[serde(default, with = "super::option")]
    at: Option<UtcDateTime>,
}

#[test]
fn representable_years_are_zero_through_9999() {
    let year = |y: i32| {
        UtcDateTime::new(
            time::Date::from_calendar_date(y, time::Month::June, 1).unwrap(),
            time::Time::MIDNIGHT,
        )
    };
    assert!(super::is_representable(year(0)));
    assert!(super::is_representable(year(9999)));
    assert!(!super::is_representable(year(-1)));
}

#[test]
fn plain_and_escaped_timestamps_round_trip_with_fractional_seconds() {
    let expected = r#"{"at":"2030-01-01T12:00:00.123456789Z"}"#;
    for input in [
        expected,
        r#"{"at":"2030-01-01T14:00:00.123456789\u002B02:00"}"#,
    ] {
        let holder: Holder = serde_json::from_str(input).unwrap();
        assert_eq!(serde_json::to_string(&holder).unwrap(), expected);
    }
}

#[test]
fn a_parse_error_does_not_quote_the_input() {
    let err = serde_json::from_str::<Holder>(r#"{"at":"secret-looking-input"}"#)
        .err()
        .unwrap()
        .to_string();
    assert!(
        !err.contains("secret-looking-input"),
        "the error does not quote the input"
    );
}

#[test]
fn an_unrepresentable_instant_fails_to_serialize() {
    let holder = Holder {
        at: Some(UtcDateTime::new(
            time::Date::from_calendar_date(-1, time::Month::June, 1).unwrap(),
            time::Time::MIDNIGHT,
        )),
    };
    assert!(serde_json::to_string(&holder).is_err());
}

#[test]
fn missing_and_null_are_none() {
    assert!(serde_json::from_str::<Holder>("{}").unwrap().at.is_none());
    assert!(
        serde_json::from_str::<Holder>(r#"{"at":null}"#)
            .unwrap()
            .at
            .is_none()
    );
    assert_eq!(
        serde_json::to_string(&Holder { at: None }).unwrap(),
        r#"{"at":null}"#
    );
}

#[test]
fn a_wrong_typed_value_is_refused_without_quoting_it() {
    // Every non-string JSON type serde can report with its value: the error
    // must carry a fixed description, never the value itself.
    for (json, sentinel) in [
        (r#"{"at":7829014362}"#, "7829014362"),
        (r#"{"at":-7829014362}"#, "7829014362"),
        (r#"{"at":78290143.625}"#, "78290143.625"),
        (r#"{"at":true}"#, "true"),
        (r#"{"at":["7829014362"]}"#, "7829014362"),
        (r#"{"at":{"k7829014362":1}}"#, "7829014362"),
    ] {
        let err = serde_json::from_str::<Holder>(json)
            .err()
            .unwrap_or_else(|| panic!("{json} must not parse"));
        assert!(err.is_data(), "{json}: a wrong type is a data error: {err}");
        let text = err.to_string();
        assert!(
            !text.contains(sentinel),
            "the rendered text does not quote the input"
        );
        assert!(text.contains("RFC 3339"), "{json}: {text}");
    }
}

#[test]
fn malformed_json_stays_a_syntax_error() {
    let err = serde_json::from_str::<Holder>(r#"{"at":"2030-01-01T12:00:00Z""#)
        .err()
        .unwrap();
    assert!(err.is_eof(), "{err}");
    let err = serde_json::from_str::<Holder>(r#"{"at":tru}"#)
        .err()
        .unwrap();
    assert!(err.is_syntax(), "{err}");
}
