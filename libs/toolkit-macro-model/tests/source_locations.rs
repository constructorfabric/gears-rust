//! A source tool gets a location for every error, including the ones the
//! macros report at their call site (the whole attribute in a compiler
//! diagnostic). Read from source, those errors point at the attribute; the
//! macros' own path (`syn::parse::Parse`) keeps the call site and the same
//! message.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use toolkit_macro_model::contract::consumes::ConsumesDecl;
use toolkit_macro_model::contract::provides::ProvidesDecl;
use toolkit_macro_model::gear::GearDecl;
use toolkit_macro_model::source::read_struct;

/// The line the first attribute is written on in [`read_error`].
const ATTR_LINE: usize = 4;

/// The error `read_struct` reports for a struct carrying `attrs`, written
/// after a few lines so that "no location" (line 1) cannot pass.
fn read_error(attrs: &str) -> syn::Error {
    let source = format!("// one\n// two\n// three\n{attrs}\npub struct OrdersGear;\n");
    let file = syn::parse_file(&source).expect("parses");
    let syn::Item::Struct(item) = &file.items[0] else {
        panic!("a struct");
    };
    match read_struct(item) {
        Ok(decls) => panic!("expected an error, got {decls:?}"),
        Err(err) => err,
    }
}

fn assert_at_attribute(attrs: &str, expected: &str) {
    let err = read_error(attrs);
    let start = err.span().start();
    assert!(err.to_string().contains(expected), "{attrs}: {err}");
    assert_eq!(
        (start.line, start.column),
        (ATTR_LINE, 0),
        "{attrs}: `{err}` must point at the attribute"
    );
}

#[test]
fn consumes_errors_about_the_whole_attribute_point_at_it() {
    assert_at_attribute(
        "#[toolkit::consumes(contract = billing_sdk::BillingApi)]",
        "missing required arg `from",
    );
    assert_at_attribute(
        r#"#[toolkit::consumes(from = "billing")]"#,
        "missing required arg `contract",
    );
}

#[test]
fn provides_errors_about_the_whole_attribute_point_at_it() {
    assert_at_attribute(
        "#[toolkit::provides(contract = sdk::Api)]",
        "missing required arg `local",
    );
    assert_at_attribute(
        "#[toolkit::provides(contract = sdk::Api, local = make, transports = [grpc])]",
        "excludes `local`",
    );
    assert_at_attribute(
        "#[toolkit::provides(transports = [grpc])]",
        "missing required arg `contract",
    );
}

#[test]
fn gear_errors_about_the_whole_attribute_point_at_it() {
    for (attrs, expected) in [
        (
            "#[toolkit::gear(capabilities = [db])]",
            "name parameter is required",
        ),
        (
            r#"#[toolkit::gear(name = "x", lifecycle(stop_timeout = "1s", stop_timeout_fn = "f"))]"#,
            "mutually exclusive",
        ),
        (
            r#"#[toolkit::gear(name = "x", lifecycle(stop_timeout = "soon"))]"#,
            "invalid duration: soon",
        ),
        (
            r#"#[toolkit::gear(name = "x", lifecycle(ready_warn_after = "1s"))]"#,
            "ready_warn_after requires await_ready",
        ),
        (
            r#"#[toolkit::gear(name = "x", capabilities = [system], gts_publication(crates = [crate]))]"#,
            "not supported on a `system` gear",
        ),
    ] {
        assert_at_attribute(attrs, expected);
    }
}

/// A list entry keeps its own location, not the attribute's.
#[test]
fn a_list_entry_error_points_at_the_entry() {
    let err =
        read_error("#[toolkit::consumes(contract = [\n    sdk::A(from = \"a\"),\n    sdk::B,\n])]");
    assert!(
        err.to_string().contains("missing required arg `from"),
        "{err}"
    );
    assert_eq!(err.span().start().line, ATTR_LINE + 2, "{err}");
}

/// The macros parse through `Parse`; the message is the same on both paths.
#[test]
fn the_macro_path_reports_the_same_messages() {
    // Blank lines first, so the call site (no location) differs from every
    // attribute line.
    let source = "\n\n\n#[toolkit::consumes(contract = sdk::Api)]\n\
                  #[toolkit::provides(contract = sdk::Api)]\n\
                  #[toolkit::gear(lifecycle())]\n\
                  struct S;";
    let item: syn::ItemStruct = syn::parse_str(source).unwrap();
    let [consumes, provides, gear] = item.attrs.as_slice() else {
        panic!("three attributes");
    };
    let pairs = [
        (
            consumes.parse_args::<ConsumesDecl>().unwrap_err(),
            ConsumesDecl::from_attribute(consumes, &[]).unwrap_err(),
        ),
        (
            provides.parse_args::<ProvidesDecl>().unwrap_err(),
            ProvidesDecl::from_attribute(provides).unwrap_err(),
        ),
        (
            gear.parse_args::<GearDecl>().unwrap_err(),
            GearDecl::from_attribute(gear, &item.generics).unwrap_err(),
        ),
    ];
    for (macro_path, source_path) in pairs {
        assert_eq!(macro_path.to_string(), source_path.to_string());
        assert_ne!(
            macro_path.span().start().line,
            source_path.span().start().line,
            "only the source path is anchored at the attribute"
        );
    }
}
