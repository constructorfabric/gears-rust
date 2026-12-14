use serde::Deserialize;
use serde_json::json;

use super::{Binding, ClientOptions, NoClientOptions};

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
