use syn::parse_quote;

use super::*;

/// `(name, required)` of each published parameter, and the defaulted names.
fn generated(input: &DeriveInput) -> (Vec<(String, bool)>, Vec<String>) {
    let tokens = generate(input).unwrap().to_string();
    let (specs, defaulted) = tokens.split_once("fn defaulted_params").unwrap();
    let published = specs
        .split("name : \"")
        .skip(1)
        .map(|spec| {
            let (name, rest) = spec.split_once('"').unwrap();
            let (_, required) = rest.split_once("required : ").unwrap();
            (name.to_owned(), required.starts_with("true"))
        })
        .collect();
    let defaulted = defaulted
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();
    (published, defaulted)
}

fn published<const N: usize>(expected: [(&str, bool); N]) -> Vec<(String, bool)> {
    expected.map(|(n, r)| (n.to_owned(), r)).to_vec()
}

/// Documents of existing gears are built from `required`, so a serde default
/// is reported beside it.
#[test]
fn a_default_is_reported_without_changing_required() {
    let (params, defaulted) = generated(&parse_quote! {
        struct Query {
            plain: u32,
            maybe: Option<u32>,
            #[serde(default)]
            maybe_defaulted: Option<u32>,
            #[serde(default)]
            subtree: bool,
            #[serde(default = "two")]
            size: u32,
        }
    });
    assert_eq!(
        params,
        published([
            ("plain", true),
            ("maybe", false),
            ("maybe_defaulted", false),
            ("subtree", true),
            ("size", true),
        ])
    );
    assert_eq!(defaulted, ["subtree", "size"]);
}

#[test]
fn a_default_of_the_struct_covers_every_scalar() {
    let (params, defaulted) = generated(&parse_quote! {
        #[serde(deny_unknown_fields, default)]
        struct Query { limit: u32, name: Option<String> }
    });
    assert_eq!(params, published([("limit", true), ("name", false)]));
    assert_eq!(defaulted, ["limit"]);
}

#[test]
fn a_default_is_found_after_keys_with_values() {
    let (params, defaulted) = generated(&parse_quote! {
        struct Query {
            #[serde(rename = "$tags", default, skip_serializing_if = "Vec::is_empty")]
            tags: Vec<String>,
            #[serde(rename = "sub", bound(serialize = "T: X"), default)]
            subtree: bool,
            #[serde(skip)]
            hidden: u32,
        }
    });
    assert_eq!(params, published([("$tags", false), ("sub", true)]));
    assert_eq!(defaulted, ["sub"]);
}
