//! Writes a *twin* of every migration target: the SDK's base trait and its
//! standalone REST projection merged into one
//! `#[toolkit::contract(..., rest(...))]` declaration.
//!
//! The twins are generated from the SDK sources, so the comparison in
//! `tests/parity` follows every change of the SDKs and cannot go stale. The
//! rules below are the ones a migration applies by hand:
//!
//! - HTTP attributes move to the base method, next to its idempotency;
//! - a `SafeRead` drops `#[retryable]`, or gets `#[no_retry]` if it was not
//!   retried; the other methods keep what they had;
//! - `#[server_manual]` goes: either the route is generated ([`hand_written`]
//!   says how), or the projection declares `server = manual`
//!   ([`MANUAL_SERVERS`]).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::{env, fs};

use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote};
use syn::punctuated::Punctuated;
use syn::{
    Attribute, Ident, Item, ItemTrait, Meta, Token, TraitItem, TraitItemFn, UseTree, parse_quote,
};

struct Target {
    /// SDK crate, and the name of the module that holds its twins.
    sdk: &'static str,
    /// SDK sources, relative to the repository root.
    src: &'static str,
    /// File with the base traits; the projections are in `rest.rs`.
    base: &'static str,
}

const TARGETS: &[Target] = &[
    Target {
        sdk: "license_enforcement_sdk",
        src: "gears/system/license-enforcement/license-enforcement-sdk/src",
        base: "contract.rs",
    },
    Target {
        sdk: "quota_resolver_sdk",
        src: "gears/system/quota-resolver/quota-resolver-sdk/src",
        base: "api.rs",
    },
    Target {
        sdk: "authn_resolver_sdk",
        src: "gears/system/authn-resolver/authn-resolver-sdk/src",
        base: "contract.rs",
    },
    Target {
        sdk: "authz_resolver_sdk",
        src: "gears/system/authz-resolver/authz-resolver-sdk/src",
        base: "api.rs",
    },
    Target {
        sdk: "license_resolver_sdk",
        src: "gears/system/license-resolver/license-resolver-sdk/src",
        base: "api.rs",
    },
    Target {
        sdk: "quota_enforcement_sdk",
        src: "gears/system/quota-enforcement/quota-enforcement-sdk/src",
        base: "client.rs",
    },
];

/// Contracts whose whole server stays hand-written: `quota_state` is bound to
/// a gateway rate-limit zone.
const MANUAL_SERVERS: &[&str] = &["QuotaResolverApi"];

/// `#[rest(...)]` for the operations that a gear registers by hand today and
/// the combined form generates: the two License Enforcement lists.
fn hand_written(method: &str) -> Option<TokenStream> {
    let list = |id: &str, name: &str, scope: &str, filter: TokenStream, order: TokenStream| {
        let summary = format!("List {name}");
        let description = format!(
            "{}{} of the caller's tenant, or of its subtree with include_subtree, in the scope \
             that the PDP gives, with OData filter{scope}, order, and cursor",
            name[..1].to_uppercase(),
            &name[1..]
        );
        let response = format!("A page of {name}");
        let subtree = format!(
            "true lists the {name} of the tenants below the caller too; needs read_subtree"
        );
        quote! {
            #[internal]
            #[rest(
                operation_id = #id,
                summary = #summary,
                description = #description,
                tag = "License Enforcement",
                response = #response,
                odata(
                    filter = #filter,
                    orderby = #order,
                    limit = "Page size",
                    cursor = "next_cursor of the previous page",
                    params(include_subtree = #subtree)
                )
            )]
        }
    };
    match method {
        "list_grants" => Some(list(
            "license_enforcement.list_grants",
            "grants",
            "",
            quote!(license_enforcement_sdk::dto::GrantFilterField),
            quote!(crate::GrantOrderField),
        )),
        "list_packs" => Some(list(
            "license_enforcement.list_packs",
            "packs",
            " on the members",
            quote!(license_enforcement_sdk::dto::PackFilterField),
            quote!(crate::PackOrderField),
        )),
        _ => None,
    }
}

fn parse(path: &Path) -> syn::File {
    println!("cargo::rerun-if-changed={}", path.display());
    let source = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The attribute whose last path segment is `name`.
fn find<'a>(attrs: &'a [Attribute], name: &str) -> Option<&'a Attribute> {
    attrs
        .iter()
        .find(|a| a.path().segments.last().is_some_and(|s| s.ident == name))
}

fn args(attr: &Attribute) -> TokenStream {
    attr.parse_args().expect("attribute arguments")
}

fn traits(file: &syn::File) -> impl Iterator<Item = &ItemTrait> {
    file.items.iter().filter_map(|item| match item {
        Item::Trait(item) => Some(item),
        _ => None,
    })
}

fn methods(item: &ItemTrait) -> impl Iterator<Item = &TraitItemFn> {
    item.items.iter().filter_map(|item| match item {
        TraitItem::Fn(method) => Some(method),
        _ => None,
    })
}

/// The leaves of `use a::{b, c::d};` as full paths.
fn leaves(tree: &UseTree, prefix: &[Ident], out: &mut Vec<Vec<Ident>>) {
    match tree {
        UseTree::Path(path) => {
            let mut prefix = prefix.to_vec();
            prefix.push(path.ident.clone());
            leaves(&path.tree, &prefix, out);
        }
        UseTree::Name(name) => {
            let mut path = prefix.to_vec();
            path.push(name.ident.clone());
            out.push(path);
        }
        UseTree::Group(group) => {
            for tree in &group.items {
                leaves(tree, prefix, out);
            }
        }
        other => panic!("unsupported import: {}", other.to_token_stream()),
    }
}

/// The imports of the projection file as seen from outside the SDK, without
/// the base traits, which the twins declare anew.
fn imports(file: &syn::File, sdk: &Ident, declared: &[Ident]) -> TokenStream {
    let mut paths = Vec::new();
    for item in &file.items {
        if let Item::Use(item) = item {
            leaves(&item.tree, &[], &mut paths);
        }
    }
    let uses = paths
        .into_iter()
        .filter(|path| !path.last().is_some_and(|name| declared.contains(name)))
        .map(|mut path| {
            if path[0] == "crate" {
                path[0] = sdk.clone();
            }
            quote! { use #(#path)::*; }
        });
    quote! { #(#uses)* }
}

fn combine_method(base: &TraitItemFn, projected: &TraitItemFn, manual: bool) -> TokenStream {
    let idempotency = find(&base.attrs, "idempotency").expect("declared idempotency");
    let safe_read = args(idempotency).to_string() == "SafeRead";
    let retried = find(&projected.attrs, "retryable").is_some();

    let kept = projected.attrs.iter().filter(|a| {
        let implied = safe_read && a.path().is_ident("retryable");
        !implied && !a.path().is_ident("server_manual")
    });
    let no_retry = (safe_read && !retried).then(|| quote!(#[no_retry]));
    let described = if !manual && find(&projected.attrs, "server_manual").is_some() {
        let name = projected.sig.ident.to_string();
        Some(hand_written(&name).unwrap_or_else(|| panic!("no generated form for `{name}`")))
    } else {
        None
    };
    let sig = &projected.sig;
    quote! { #idempotency #(#kept)* #no_retry #described #sig; }
}

fn combine(base: &ItemTrait, projection: &ItemTrait) -> TokenStream {
    let ident = &base.ident;
    let contract = args(find(&base.attrs, "contract").expect("a contract"));
    let mut rest: Vec<Meta> = find(&projection.attrs, "rest_contract")
        .expect("a projection")
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .expect("projection arguments")
        .into_iter()
        .collect();
    let manual = MANUAL_SERVERS.iter().any(|name| ident == name);
    if manual {
        // The manual route sets its own visibility.
        rest.retain(|arg| !arg.path().is_ident("visibility"));
        rest.push(parse_quote!(server = manual));
    }

    let combined: Vec<_> = methods(base)
        .map(|method| {
            let projected = methods(projection)
                .find(|p| p.sig.ident == method.sig.ident)
                .unwrap_or_else(|| panic!("`{ident}::{}` is not projected", method.sig.ident));
            combine_method(method, projected, manual)
        })
        .collect();
    quote! {
        #[toolkit::contract(#contract, rest(#(#rest),*))]
        pub trait #ident: Send + Sync { #(#combined)* }
    }
}

fn twins(root: &Path, target: &Target) -> TokenStream {
    let src = root.join(target.src);
    let base = parse(&src.join(target.base));
    let rest = parse(&src.join("rest.rs"));
    let sdk = format_ident!("{}", target.sdk);

    let projections: Vec<_> = traits(&rest)
        .filter(|t| find(&t.attrs, "rest_contract").is_some())
        .collect();
    assert!(!projections.is_empty(), "{}: no projection", target.sdk);
    let declared: Vec<Ident> = projections
        .iter()
        .map(|p| {
            let name = p.ident.to_string();
            format_ident!("{}", name.strip_suffix("Rest").expect("`<Trait>Rest`"))
        })
        .collect();

    let imports = imports(&rest, &sdk, &declared);
    let combined = projections.iter().zip(&declared).map(|(projection, name)| {
        let base = traits(&base)
            .find(|t| t.ident == *name)
            .unwrap_or_else(|| panic!("{}: `{name}` not found", target.sdk));
        combine(base, projection)
    });
    let doc = format!("Combined twins of the contracts in `{}`.", target.sdk);
    quote! {
        #[doc = #doc]
        pub mod #sdk { #imports #(#combined)* }
    }
}

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let modules = TARGETS.iter().map(|target| twins(&root, target));
    let source = quote! { #(#modules)* }.to_string();
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("twins.rs");
    fs::write(out, source).unwrap();
}
