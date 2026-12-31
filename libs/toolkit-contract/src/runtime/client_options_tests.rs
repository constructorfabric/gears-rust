use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Binding, ClientOptions, ClientOptionsBlock};

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
struct Opts {
    size: Option<u32>,
    ratio: Option<f64>,
    offset: Option<i64>,
    mode: Option<Mode>,
    cache: Cache,
    names: Vec<String>,
    pair: Option<(u8, u8)>,
    limits: BTreeMap<String, u32>,
    #[serde(deserialize_with = "quoting")]
    quoted: Option<String>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
struct Cache {
    #[serde(with = "toolkit_utils::humantime_serde::option")]
    window: Option<std::time::Duration>,
    enabled: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Fast,
    Sized(u32),
    Tuned { level: u8 },
}

/// A `Deserialize` impl whose own error quotes the value.
fn quoting<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let text = String::deserialize(d)?;
    Err(serde::de::Error::custom(format!("bad value {text}")))
}

const PATH: &str = "gears.a.clients.consumes.b";

fn parse(value: Value) -> Result<Opts, String> {
    let block = ClientOptionsBlock::new(value);
    ClientOptions::new(Some(&block), Binding::Remote, PATH)
        .deserialize()
        .map_err(|e| e.to_string())
}

#[test]
fn an_absent_or_null_block_is_empty_and_gives_the_defaults() {
    let null = ClientOptionsBlock::new(json!(null));
    for block in [None, Some(&null)] {
        let options = ClientOptions::new(block, Binding::Remote, PATH);
        assert!(options.is_empty());
        assert!(options.value().is_none());
        assert_eq!(options.deserialize::<Opts>().unwrap(), Opts::default());
    }
}

#[test]
fn the_options_carry_the_binding_and_the_path() {
    let block = ClientOptionsBlock::new(json!({}));
    for binding in [Binding::Local, Binding::Remote] {
        let options = ClientOptions::new(Some(&block), binding, PATH);
        assert!(options.is_empty());
        assert_eq!(options.binding(), binding);
        assert_eq!(options.config_path(), PATH);
    }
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
        let block = ClientOptionsBlock::new(value.clone());
        assert_eq!(block.is_empty(), empty, "{value}");
        assert!(!block.was_read(), "checking is not reading");
    }
}

#[test]
fn blocks_compare_by_their_options_without_being_read() {
    let block = ClientOptionsBlock::new(json!({ "size": 1 }));
    let same = ClientOptionsBlock::new(json!({ "size": 1 }));
    let other = ClientOptionsBlock::new(json!({ "size": 2 }));
    assert!(block.same_options(&same));
    assert!(!block.same_options(&other));
    assert!(!block.was_read() && !same.was_read());
}

/// The runtime keeps one clone and the wire fn reads another.
#[test]
fn reading_a_block_marks_its_clones() {
    for read in [
        |o: &ClientOptions<'_>| drop(o.deserialize::<Opts>()),
        |o: &ClientOptions<'_>| assert!(o.value().is_some()),
    ] {
        let kept = ClientOptionsBlock::new(json!({ "size": 1 }));
        let block = kept.clone();
        let options = ClientOptions::new(Some(&block), Binding::Remote, PATH);
        assert!(!options.is_empty());
        assert!(!kept.was_read());
        read(&options);
        assert!(kept.was_read());
    }
}

#[test]
fn a_block_deserializes_as_from_serde_json() {
    for value in [
        json!({}),
        json!({ "size": 3, "ratio": 0.5, "offset": -4 }),
        json!({ "ratio": 2, "size": null }),
        json!({ "mode": "fast" }),
        json!({ "mode": { "sized": 7 } }),
        json!({ "mode": { "tuned": { "level": 1 } } }),
        json!({ "cache": { "window": "10s", "enabled": true } }),
        json!({ "names": ["a", "b"], "pair": [1, 2], "limits": { "x": 1 } }),
    ] {
        let expected: Opts = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parse(value.clone()).unwrap(), expected, "{value}");
    }
}

/// The error names the key and what belongs there.
#[test]
fn errors_name_the_key_inside_the_block() {
    for (value, expected) in [
        (
            json!({ "sise": 3 }),
            "unknown field `sise`, expected one of `size`",
        ),
        (
            json!({ "cache": { "windw": "1s" } }),
            "`cache`: unknown field `windw`, expected one of `window`, `enabled`",
        ),
        (
            json!({ "size": "three" }),
            "`size`: invalid type: string, expected u32",
        ),
        (
            json!({ "size": -1 }),
            "`size`: invalid value: integer, expected u32",
        ),
        (
            json!({ "cache": { "window": "soon" } }),
            "`cache.window`: invalid value: string, expected a duration",
        ),
        (
            json!({ "names": ["a", 5] }),
            "`names.1`: invalid type: integer, expected a string",
        ),
        (
            json!({ "pair": [1, 2, 3] }),
            "`pair`: invalid length 3, expected fewer elements in the sequence",
        ),
        (
            json!({ "mode": "slow" }),
            "`mode`: unknown variant, expected one of `fast`, `sized`, `tuned`",
        ),
        (
            json!({ "mode": { "tuned": {} } }),
            "`mode.tuned`: missing field `level`",
        ),
        (json!([1]), "invalid type: sequence, expected struct Opts"),
        (
            json!({ "cache": ["1s"] }),
            "`cache`: invalid type: sequence, expected struct Cache",
        ),
        (json!("cache"), "invalid type: string, expected struct Opts"),
        (json!({ "quoted": "x" }), "`quoted`: invalid value"),
    ] {
        let err = parse(value.clone()).unwrap_err();
        assert!(err.contains(expected), "{value}: {err}");
    }
}

/// No configured value reaches an error or `Debug` output, whatever the way it
/// fails: a wrong type, an invalid value, a variant or a custom error.
#[test]
fn errors_and_debug_output_leave_out_the_values() {
    const SECRET: &str = "hunter2";
    for value in [
        json!(SECRET),
        json!([SECRET]),
        json!({ "size": SECRET }),
        json!({ "ratio": SECRET }),
        json!({ "mode": SECRET }),
        json!({ "mode": { SECRET: 1 } }),
        json!({ "mode": { "sized": SECRET } }),
        json!({ "cache": { "window": SECRET } }),
        json!({ "cache": SECRET }),
        json!({ "pair": [1, SECRET] }),
        json!({ "limits": { "x": SECRET } }),
        json!({ "quoted": SECRET }),
    ] {
        let block = ClientOptionsBlock::new(value.clone());
        let options = ClientOptions::new(Some(&block), Binding::Remote, PATH);
        let err = options.deserialize::<Opts>().unwrap_err();
        for text in [
            err.to_string(),
            format!("{err:?}"),
            format!("{block:?}"),
            format!("{options:?}"),
        ] {
            assert!(!text.contains(SECRET), "{value}: {text}");
        }
    }

    // Numbers too.
    let err = parse(json!({ "size": 98_765_432_109_u64 })).unwrap_err();
    assert!(!err.contains("98765432109"), "{err}");
}

/// YAML reads `cache:` with every child commented out as null: nothing is set.
#[test]
fn a_null_section_gives_its_defaults() {
    let expected = Opts {
        size: Some(2),
        ..Opts::default()
    };
    let value = json!({ "size": 2, "cache": null, "limits": null });
    assert_eq!(parse(value).unwrap(), expected);
    assert!(ClientOptionsBlock::new(json!({ "cache": null, "limits": null })).is_empty());
}
