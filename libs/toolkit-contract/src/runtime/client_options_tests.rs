use serde::Deserialize;
use serde_json::json;

use std::sync::atomic::{AtomicBool, Ordering};

use super::{Binding, ClientOptions, NoClientOptions, options_are_empty};

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Opts {
    #[serde(default)]
    size: Option<u32>,
}

const PATH: &str = "gears.a.clients.consumes.b";

#[test]
fn an_absent_or_null_block_is_empty_and_gives_the_defaults() {
    let null = json!(null);
    for value in [None, Some(&null)] {
        let options = ClientOptions::new(value, Binding::Remote, PATH);
        assert!(options.is_empty());
        assert!(options.value().is_none());
        assert_eq!(options.deserialize::<Opts>().unwrap(), Opts::default());
    }
}

#[test]
fn an_empty_object_is_empty() {
    let value = json!({});
    let options = ClientOptions::new(Some(&value), Binding::Local, PATH);
    assert!(options.is_empty());
    assert_eq!(options.binding(), Binding::Local);
    assert_eq!(options.config_path(), PATH);
    assert_eq!(options.deserialize::<Opts>().unwrap(), Opts::default());
}

#[test]
fn a_block_deserializes_and_reports_its_errors() {
    let value = json!({ "size": 3 });
    let options = ClientOptions::new(Some(&value), Binding::Remote, PATH);
    assert!(!options.is_empty());
    assert_eq!(
        options.deserialize::<Opts>().unwrap(),
        Opts { size: Some(3) }
    );

    let typo = json!({ "sise": 3 });
    let err = ClientOptions::new(Some(&typo), Binding::Remote, PATH)
        .deserialize::<Opts>()
        .unwrap_err();
    assert!(err.to_string().contains("unknown field `sise`"), "{err}");

    let wrong = json!({ "size": "three" });
    let err = ClientOptions::new(Some(&wrong), Binding::Remote, PATH)
        .deserialize::<Opts>()
        .unwrap_err();
    assert!(err.to_string().contains("invalid type"), "{err}");
}

#[test]
fn a_client_without_options_accepts_any_block() {
    let value = json!({ "anything": [1, 2] });
    let options = ClientOptions::new(Some(&value), Binding::Remote, PATH);
    assert_eq!(NoClientOptions::accept(&options).unwrap(), NoClientOptions);
}

#[test]
fn nested_empty_objects_are_empty_and_scalars_are_not() {
    for (value, empty) in [
        (json!({ "cache": {} }), true),
        (json!({ "cache": { "inner": {} }, "other": null }), true),
        (json!({ "cache": { "max_entries": 0 } }), false),
        (json!([]), false),
        (json!(0), false),
    ] {
        assert_eq!(options_are_empty(&value), empty, "{value}");
        assert_eq!(
            ClientOptions::new(Some(&value), Binding::Remote, PATH).is_empty(),
            empty,
            "{value}"
        );
    }
}

#[test]
fn reading_the_block_sets_the_read_flag() {
    let value = json!({ "size": 1 });
    let read = AtomicBool::new(false);
    let options = ClientOptions::new(Some(&value), Binding::Remote, PATH).with_read_flag(&read);
    assert!(!options.is_empty());
    assert!(NoClientOptions::accept(&options).is_ok());
    assert!(
        !read.load(Ordering::Relaxed),
        "checking or accepting is not reading"
    );
    assert_eq!(
        options.deserialize::<Opts>().unwrap(),
        Opts { size: Some(1) }
    );
    assert!(read.load(Ordering::Relaxed));
}
