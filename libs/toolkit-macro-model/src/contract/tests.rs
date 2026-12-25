use quote::ToTokens;

use super::consumes::{self, ConsumesDecl, Transport as ClientTransport};
use super::provides::{InboundProtocol, ProvidedContract, ProvidesDecl, Transport};
use super::{ContractAttr, ContractDecl, ContractKind, strip_version_suffix, version_marker};

fn path_str(path: &syn::Path) -> String {
    path.to_token_stream().to_string().replace(' ', "")
}

// --- identity -------------------------------------------------------------

#[test]
fn strips_trailing_major_version() {
    assert_eq!(strip_version_suffix("PaymentApiV2"), "PaymentApi");
    assert_eq!(strip_version_suffix("PaymentApiV10"), "PaymentApi");
    assert_eq!(
        strip_version_suffix("NotificationBackendV2"),
        "NotificationBackend"
    );
    assert_eq!(strip_version_suffix("PaymentApi"), "PaymentApi");
}

#[test]
fn does_not_strip_partial_or_whole_name_matches() {
    assert_eq!(strip_version_suffix("Api2"), "Api2");
    assert_eq!(strip_version_suffix("PaymentApiV"), "PaymentApiV");
    assert_eq!(strip_version_suffix("V2"), "V2");
    assert_eq!(strip_version_suffix(""), "");
}

#[test]
fn classifies_versioned_names_by_contract_type() {
    assert_eq!(
        ContractKind::from_suffix("PaymentApiV2"),
        Some(ContractKind::Api)
    );
    assert_eq!(
        ContractKind::from_suffix("FooBackendV10"),
        Some(ContractKind::Backend)
    );
    assert_eq!(
        ContractKind::from_suffix("FooEmbeddedV2"),
        Some(ContractKind::Embedded)
    );
    assert_eq!(
        ContractKind::from_suffix("FooExtensionV2"),
        Some(ContractKind::Extension)
    );
    // Stripping never widens: the base still needs a contract-type suffix.
    assert_eq!(ContractKind::from_suffix("PaymentServiceV2"), None);
    assert!(ContractKind::Backend.is_remote_capable());
    assert!(!ContractKind::Embedded.is_remote_capable());
    assert_eq!(ContractKind::Extension.suffix(), "Extension");
}

#[test]
fn extracts_lowercased_version_marker() {
    assert_eq!(version_marker("PaymentApiV2").as_deref(), Some("v2"));
    assert_eq!(version_marker("FooBackendV10").as_deref(), Some("v10"));
    assert_eq!(version_marker("PaymentApi"), None);
    assert_eq!(version_marker("V2"), None);
}

fn contract(attr: proc_macro2::TokenStream, item: &syn::ItemTrait) -> syn::Result<ContractDecl> {
    ContractDecl::new(syn::parse2::<ContractAttr>(attr)?, item)
}

#[test]
fn a_version_marker_must_match_the_declared_version() {
    let v2: syn::ItemTrait = syn::parse_quote!(
        pub trait PaymentApiV2 {}
    );
    let decl = contract(quote::quote!(gear = "payments", version = "v2"), &v2).unwrap();
    assert_eq!(decl.kind, ContractKind::Api);
    assert_eq!(decl.trait_name, "PaymentApiV2");
    assert_eq!(decl.gear, "payments");

    let e = contract(quote::quote!(gear = "payments", version = "v1"), &v2)
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("trait name declares major version `v2`") && e.contains("version = \"v1\""),
        "{e}"
    );

    // An unmarked name is unconstrained.
    let plain: syn::ItemTrait = syn::parse_quote!(
        pub trait PaymentApi {}
    );
    assert!(contract(quote::quote!(version = "v3", gear = "payments"), &plain).is_ok());
}

#[test]
fn contract_identity_errors() {
    let plain: syn::ItemTrait = syn::parse_quote!(
        pub trait PaymentApi {}
    );
    let service: syn::ItemTrait = syn::parse_quote!(
        pub trait PaymentService {}
    );
    for (attr, item, expected) in [
        (
            quote::quote!(gear = "p", version = "v1"),
            &service,
            "must end with one of",
        ),
        (
            quote::quote!(version = "v1"),
            &plain,
            "missing required `gear",
        ),
        (
            quote::quote!(gear = "p"),
            &plain,
            "missing required `version",
        ),
        (
            quote::quote!(gear = "p", gear = "q", version = "v1"),
            &plain,
            "duplicate `gear` parameter",
        ),
        (quote::quote!(gear = "p", owner = "q"), &plain, "expected"),
    ] {
        let e = contract(attr.clone(), item).unwrap_err().to_string();
        assert!(e.contains(expected), "{attr}: {e}");
    }
}

#[test]
fn rest_arguments_are_kept_for_the_projection_macro() {
    let parse = |attr| syn::parse2::<ContractAttr>(attr);
    let plain = parse(quote::quote!(gear = "p", version = "v1")).unwrap();
    assert!(plain.rest.is_none());

    let args = quote::quote!(base_path = "/p/v1", errors(400));
    let rest = parse(quote::quote!(gear = "p", version = "v1", rest(#args)))
        .unwrap()
        .rest
        .unwrap();
    assert_eq!(rest.0.to_string(), args.to_string());

    let e = parse(quote::quote!(gear = "p", version = "v1", rest(), rest()))
        .unwrap_err()
        .to_string();
    assert!(e.contains("duplicate `rest(...)`"), "{e}");
}

// --- provides -------------------------------------------------------------

fn provides(args: &str) -> syn::Result<ProvidesDecl> {
    syn::parse_str(args)
}

fn provided(args: &str) -> syn::Result<ProvidedContract> {
    let mut decl = provides(args)?;
    assert_eq!(decl.contracts.len(), 1);
    Ok(decl.contracts.remove(0))
}

#[test]
fn a_grpc_only_provider_has_no_local_transport() {
    let c = provided("contract = sdk::CacheApi, transports = [grpc]").unwrap();
    assert_eq!(c.transports, [Transport::Grpc]);
    assert!(!c.offers(Transport::Local));
    assert!(c.local.is_none());
}

#[test]
fn transports_default_to_local_only_when_omitted() {
    let c = provided("contract = sdk::Api, local = make").unwrap();
    assert_eq!(c.transports, [Transport::Local]);
    let c =
        provided("contract = sdk::Api, local = self.build, transports = [local, rest]").unwrap();
    assert_eq!(c.transports, [Transport::Local, Transport::Rest]);
}

#[test]
fn local_is_required_exactly_when_transports_include_it() {
    for (args, expected) in [
        ("contract = sdk::Api", "missing required arg `local"),
        (
            "contract = sdk::Api, transports = [local, grpc]",
            "missing required arg `local",
        ),
        (
            "contract = sdk::Api, local = make, transports = [grpc]",
            "excludes `local`",
        ),
    ] {
        let e = provided(args).unwrap_err().to_string();
        assert!(e.contains(expected), "{args}: {e}");
    }
}

#[test]
fn local_method_requires_the_gear_receiver_and_no_arguments() {
    for factory in ["other.build", "self.0", "self.inner.build", "self.build()"] {
        let e = provided(&format!("contract = sdk::Api, local = {factory}"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("self.method"), "{factory}: {e}");
    }
}

#[test]
fn a_provider_list_applies_shared_keys_and_entry_overrides() {
    let decl = provides(
        "transports = [grpc], contract = [\
            sdk::CacheApi(grpc_client = sdk::grpc::CacheClient), \
            sdk::LockApi(transports = [local, rest], local = make_lock, config_key = \"lock\"), \
        ]",
    )
    .unwrap();
    let [cache, lock] = decl.contracts.as_slice() else {
        panic!("two contracts");
    };
    assert_eq!(cache.transports, [Transport::Grpc]);
    assert_eq!(
        path_str(&cache.grpc_client_path().unwrap()),
        "sdk::grpc::CacheClient"
    );
    assert_eq!(cache.config_key().unwrap(), "cache_api");
    assert_eq!(lock.transports, [Transport::Local, Transport::Rest]);
    assert_eq!(lock.config_key().unwrap(), "lock");
    assert_eq!(
        path_str(&lock.grpc_client_path().unwrap()),
        "sdk::LockApiGrpcClient"
    );
}

#[test]
fn provider_naming_rules() {
    let c = provided("contract = a::b::PaymentApi, transports = [rest]").unwrap();
    assert_eq!(c.contract_ident().unwrap(), "PaymentApi");
    assert_eq!(path_str(&c.ir_fn_path().unwrap()), "a::b::payment_api_ir");
    assert_eq!(
        path_str(&c.rest_client_path().unwrap()),
        "a::b::PaymentApiRestClient"
    );
    assert_eq!(
        path_str(&c.rest_binding_fn_path().unwrap()),
        "a::b::payment_api_rest_http_binding"
    );
    assert_eq!(
        path_str(&c.grpc_binding_fn_path().unwrap()),
        "a::b::payment_api_grpc_binding"
    );
    // A bare trait resolves siblings in the call-site scope.
    let bare = provided("contract = PaymentApi, transports = [rest]").unwrap();
    assert_eq!(
        path_str(&bare.rest_client_path().unwrap()),
        "PaymentApiRestClient"
    );
}

#[test]
fn provider_list_errors() {
    for (args, expected) in [
        (
            "local = make, contract = [sdk::A, sdk::B]",
            "`local` is per contract",
        ),
        (
            "config_key = \"k\", transports = [grpc], contract = [sdk::A, sdk::B]",
            "`config_key` is per contract",
        ),
        (
            "contract = [sdk::A(local = a), sdk::B]",
            "missing required arg `local",
        ),
        ("transports = [grpc], contract = []", "lists no contracts"),
        (
            "transports = [grpc], contract = [sdk::A, sdk::A]",
            "listed more than once",
        ),
        (
            "contract = [sdk::A(bogus = 1)]",
            "unknown #[toolkit::provides] arg `bogus`",
        ),
        (
            "contrct = sdk::A, transports = [grpc]",
            "unknown #[toolkit::provides] arg `contrct`",
        ),
        (
            "contract = sdk::A, transports = [soap]",
            "unknown transport `soap`",
        ),
        ("contract = sdk::A, transports = grpc", "expects `[...]`"),
    ] {
        let e = provides(args).unwrap_err().to_string();
        assert!(e.contains(expected), "{args}: {e}");
    }
}

#[test]
fn nothing_is_exposed_unless_listed() {
    let c = provided("contract = sdk::Api, local = make, transports = [local, rest]").unwrap();
    assert!(!c.exposes(InboundProtocol::Rest));

    // `expose` is inbound: it needs no remote client transport.
    let c = provided("contract = sdk::Api, local = make, expose = [rest]").unwrap();
    assert!(c.exposes(InboundProtocol::Rest));
    assert_eq!(c.transports, [Transport::Local]);
    assert!(c.rest_registrar.is_none());
}

#[test]
fn a_list_exposes_all_or_single_entries() {
    let decl =
        provides("expose = [rest], contract = [sdk::A(local = a), sdk::B(local = b, expose = [])]")
            .unwrap();
    let exposed: Vec<_> = decl
        .contracts
        .iter()
        .map(|c| c.exposes(InboundProtocol::Rest))
        .collect();
    assert_eq!(exposed, [true, false]);

    let c =
        provided("contract = sdk::Api, local = a, expose = [rest], rest_registrar = x::register")
            .unwrap();
    assert_eq!(path_str(c.rest_registrar.as_ref().unwrap()), "x::register");
}

#[test]
fn exposure_errors() {
    for (args, expected) in [
        (
            "contract = sdk::A, transports = [rest], expose = [rest]",
            "serves the in-process implementation",
        ),
        (
            "contract = sdk::A, local = a, rest_registrar = x::register",
            "used only with `expose = [rest]`",
        ),
        (
            "contract = sdk::A, local = a, expose = [grpc]",
            "accepts only `rest`",
        ),
        (
            "contract = sdk::A, local = a, expose = [rest, rest]",
            "listed more than once",
        ),
        (
            "expose = [rest], rest_registrar = x::register, \
             contract = [sdk::A(local = a), sdk::B(local = b)]",
            "`rest_registrar` is per contract",
        ),
    ] {
        let e = provides(args).unwrap_err().to_string();
        assert!(e.contains(expected), "{args}: {e}");
    }
}

// --- consumes -------------------------------------------------------------

fn consumes(args: &str) -> syn::Result<ConsumesDecl> {
    syn::parse_str(args)
}

#[test]
fn a_consumer_list_applies_shared_keys_and_entry_overrides() {
    let decl = consumes(
        r#"from = "b", transport = grpc, contract = [sdk::Fast, sdk::Plain(transport = rest, from = "p")]"#,
    )
    .unwrap();
    let [fast, plain] = decl.contracts.as_slice() else {
        panic!("two contracts");
    };
    assert_eq!(
        (fast.from.as_str(), fast.transport),
        ("b", ClientTransport::Grpc)
    );
    assert_eq!(
        (plain.from.as_str(), plain.transport),
        ("p", ClientTransport::Rest)
    );
    assert_eq!(
        path_str(&fast.resolving_client_path().unwrap()),
        "sdk::FastGrpcResolvingClient"
    );
    assert_eq!(
        path_str(&plain.resolving_client_path().unwrap()),
        "sdk::PlainRestResolvingClient"
    );
}

#[test]
fn rest_is_the_default_client_transport() {
    let implicit = consumes(r#"contract = sdk::Api, from = "billing""#).unwrap();
    let explicit =
        consumes(r#"contract = sdk::Api, from = "billing", transport = "rest""#).unwrap();
    assert_eq!(implicit.contracts[0].transport, ClientTransport::Rest);
    assert_eq!(explicit.contracts[0].transport, ClientTransport::Rest);
}

#[test]
fn an_entry_sets_its_own_resolving_client() {
    let decl = consumes(
        r#"from = "b", contract = [sdk::Api(resolving_client = sdk::rest::Client), sdk::Other]"#,
    )
    .unwrap();
    assert_eq!(
        path_str(&decl.contracts[0].resolving_client_path().unwrap()),
        "sdk::rest::Client"
    );
    assert_eq!(
        path_str(&decl.contracts[1].resolving_client_path().unwrap()),
        "sdk::OtherRestResolvingClient"
    );
}

#[test]
fn consumer_errors() {
    for (args, expected) in [
        (
            r#"from = "b", resolving_client = x::C, contract = [sdk::A, sdk::B]"#,
            "`resolving_client` is per contract",
        ),
        (
            r#"from = "b", contract = [sdk::A, sdk::A]"#,
            "listed more than once",
        ),
        (r#"from = "b", contract = []"#, "lists no contracts"),
        (
            r#"contract = [sdk::A(from = "a"), sdk::B]"#,
            "missing required arg `from",
        ),
        ("contract = sdk::A", "missing required arg `from"),
        (
            r#"from = "b", contract = [sdk::A(bogus = 1)]"#,
            "unknown #[toolkit::consumes] arg `bogus`",
        ),
        (
            r#"from = "b", contract = [sdk::A(contract = x)]"#,
            "cannot be set on a list entry",
        ),
        (
            r#"from = "b", contract = [sdk::A], contract = sdk::B"#,
            "given more than once",
        ),
        (
            r#"from = "b", contract = sdk::A, contract = [sdk::B]"#,
            "given more than once",
        ),
        (
            r#"contract = sdk::A, from = "b", transport = soap"#,
            "`transport` is `rest` or `grpc`",
        ),
        (
            r#"contrct = sdk::Api, from = "b""#,
            "unknown #[toolkit::consumes] arg `contrct`",
        ),
        (
            "from = b, contract = sdk::A",
            "`from` expects a string literal",
        ),
        ("", "missing required arg `contract"),
    ] {
        let e = consumes(args).unwrap_err().to_string();
        assert!(e.contains(expected), "{args}: {e}");
    }
}

#[test]
fn a_contract_stacked_twice_is_an_error() {
    let decl = consumes(r#"contract = billing_sdk::BillingApi, from = "a""#).unwrap();
    for item in [
        syn::parse_quote! {
            #[toolkit::consumes(contract = billing_sdk::BillingApi, from = "b")]
            pub struct OrdersGear;
        },
        syn::parse_quote! {
            #[consumes(from = "b", contract = [other::Api, billing_sdk::BillingApi])]
            pub struct OrdersGear;
        },
    ] {
        let item: syn::ItemStruct = item;
        let e = decl.check_item(&item.attrs).unwrap_err().to_string();
        assert!(e.contains("consumed by another"), "{e}");
    }
    // An unrelated or unparsable attribute below is fine.
    let item: syn::ItemStruct = syn::parse_quote! {
        #[toolkit::consumes(contract = other::Api, from = "b")]
        #[toolkit::consumes(nonsense)]
        #[other::consumes(contract = billing_sdk::BillingApi, from = "b")]
        pub struct OrdersGear;
    };
    assert!(decl.check_item(&item.attrs).is_ok());
}

fn owner(item: &syn::ItemStruct) -> String {
    consumes::owner_gear(&item.ident, &item.attrs)
}

#[test]
fn the_owner_is_the_gear_name_below_else_the_kebab_struct_ident() {
    let cases: [(syn::ItemStruct, &str); 6] = [
        (
            syn::parse_quote! {
                #[toolkit::gear(name = "credstore", deps = [tenant_resolver], capabilities = [system, db], lifecycle(entry = "serve"))]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[toolkit::gear(deps = [tenant_resolver], lifecycle(entry = "serve"), name = "credstore")]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[gear(name = "billing-core")]
                pub struct BillingGear;
            },
            "billing-core",
        ),
        (
            syn::parse_quote! {
                #[toolkit::gear(name = 42)]
                pub struct OrdersGear;
            },
            "orders-gear",
        ),
        (
            syn::parse_quote! {
                #[other::gear(name = "billing")]
                pub struct OrdersGear;
            },
            "orders-gear",
        ),
        (
            syn::parse_quote!(
                pub struct ApiContractsConsumer;
            ),
            "api-contracts-consumer",
        ),
    ];
    for (item, expected) in cases {
        assert_eq!(owner(&item), expected, "{}", item.to_token_stream());
    }
}

/// The owner lookup reads only `name`: a gear attribute written for a newer
/// (or older) `toolkit-macros` than this model still yields its name, so the
/// runtime config key does not silently fall back to the struct ident.
#[test]
fn the_owner_lookup_skips_arguments_it_does_not_know() {
    let cases: [(syn::ItemStruct, &str); 7] = [
        // `GearDecl` reads arguments as `syn::Meta`, so `[...]` and `{...}`
        // groups are valid there and must not hide the name.
        (
            syn::parse_quote! {
                #[toolkit::gear(lifecycle[entry = "serve"], name = "credstore")]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[toolkit::gear(name = "credstore", future_section{x = 1})]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[toolkit::gear(future_key = some::expr(1), name = "credstore")]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[toolkit::gear(name = "credstore", future_key = [a, b])]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[toolkit::gear(future_section(x = 1, y(z)), name = "credstore")]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        (
            syn::parse_quote! {
                #[gear(name = "credstore", future_section(x = 1))]
                pub struct CredStoreGear;
            },
            "credstore",
        ),
        // A name that is not a string literal cannot be read: fall back.
        (
            syn::parse_quote! {
                #[toolkit::gear(future_key = 1, name = credstore)]
                pub struct CredStoreGear;
            },
            "cred-store-gear",
        ),
    ];
    for (item, expected) in cases {
        assert_eq!(owner(&item), expected, "{}", item.to_token_stream());
    }
}

/// The tolerant owner lookup does not loosen the strict readers: the same
/// unknown argument is still an error for `GearDecl` and `read_struct`.
#[test]
fn strict_readers_still_reject_unknown_gear_arguments() {
    let item: syn::ItemStruct = syn::parse_quote! {
        #[toolkit::consumes(contract = sdk::Api, from = "b")]
        #[toolkit::gear(future_key = 1, name = "credstore")]
        pub struct CredStoreGear;
    };
    assert_eq!(owner(&item), "credstore");
    let e = crate::gear::GearDecl::from_attribute(&item.attrs[1], &item.generics)
        .unwrap_err()
        .to_string();
    assert!(e.contains("unknown attribute parameter"), "{e}");
    let e = crate::source::read_struct(&item).unwrap_err().to_string();
    assert!(e.contains("unknown attribute parameter"), "{e}");
}
