//! `#[toolkit::consumes(contract = path, from = "gear")]` — declare that a gear
//! consumes a contract provided by another gear, wired via eventual-readiness
//! directory discovery.
//!
//! Several contracts fit in one attribute:
//! `contract = [sdk::Api, sdk::OtherApi(from = "other", resolving_client = ...)]`.
//! A top-level `from` applies to every entry unless the entry sets its own;
//! `resolving_client` names one contract, so with several it goes on the entry.
//! With `transport = rest` (the default) the path is also used as a type, so it
//! names a complete type: a generic client is written with its arguments.
//! The list expands exactly like one attribute per contract.
//!
//! `transport = grpc` (top level, or on an entry) wires the contract's
//! `<Contract>GrpcResolvingClient` from `#[toolkit::grpc_contract]` instead:
//! it resolves the gRPC service name from the directory and calls it over a
//! lazily connecting channel. `transport = rest` is the default.
//!
//! Applied on the **gear struct** (alongside `#[toolkit::gear]`). Emits a
//! non-capturing `fn` plus an `inventory::submit!` of a
//! [`toolkit::discovery::ConsumerRegistration`] that the runtime's proxy-wiring
//! phase replays at startup. The wiring closure:
//!   1. short-circuits if a compile-time (local) impl is already in the
//!      `ClientHub` — a co-located provider wins;
//!   2. otherwise registers a directory-resolving REST or gRPC client under the
//!      contract trait, which lazily resolves the provider endpoint per call. A
//!      REST client with `REQUIRES_TLS_BY_DEFAULT`
//!      (`toolkit::discovery::ClientTlsDefault`) and a static endpoint it would
//!      refuse is an error instead, which stops start-up.
//!
//! The runtime passes the consuming gear's view of the hub
//! (`ClientHub::for_gear`), so the proxy belongs to that gear and is built from
//! its own `clients.consumes.<dep>` settings. Two gears consuming one contract
//! get two proxies. One gear declaring the same contract twice would get one
//! proxy for both: on one struct that is a compile error, and the wire fn also
//! refuses it at boot for spellings the macro cannot compare.
//!
//! It also submits a [`toolkit::binding::BindingDemand`], from which the
//! runtime plans the gear's lazy client. The gear opts in with
//! `ClientHub::bind`; without that call nothing changes.
//!
//! **Requirements on the consuming crate.** The emission is unconditional, so
//! the crate needs a `toolkit` dependency (for `ClientHub`, `discovery` and the
//! `inventory` re-export) and its contract SDK built with `rest-client` (or
//! `grpc-client` for `transport = grpc`), which is what makes the resolving
//! client exist. A missing SDK feature is
//! a hard `cannot find type` error rather than silently-dropped wiring; this
//! attribute used to sit behind a `directory-rest-client` feature evaluated in
//! the consuming crate, which turned a forgotten feature into a gear that
//! started fine and never found its provider.
//!
//! **Gear name.** The emitted `owner_gear` is the gear's name, because the
//! runtime uses it as a config key for the ADR-0004 static-endpoint override and
//! the criticality flag (`gears.<owner_gear>.clients.consumes.<dep>`), as
//! the owner of the hub view the proxy is wired into, and in log/error fields.
//! When this attribute sits **above** `#[toolkit::gear]`, the gear attribute is
//! still on the item and its `name = "..."` is used, so a
//! struct named `CredStoreGear` for gear `credstore` keys correctly. Otherwise
//! (gear attribute already expanded, or absent) the kebab-case of the struct
//! ident is used, and `#[toolkit::gear(name = ...)]` must match it.
//!
//! **Topology:** `#[toolkit::consumes]` does NOT inject a topo-sort dependency.
//! A separate attribute cannot mutate the `&'static` deps baked by
//! `#[toolkit::gear]`, and auto-injecting `from` would make topo-sort fail for
//! a *remote* provider (not in the local registry) — contradicting the
//! non-blocking-startup model. Declare co-located hard deps explicitly in
//! `#[toolkit::gear(deps = [...])]`; the resolving client tolerates a
//! not-yet-ready or remote provider lazily.
//!
//! **Client options.** The entry's SDK-owned `clients.consumes.<dep>.options`
//! go to a resolving client that implements
//! `toolkit::discovery::ConsumedClient`: `parse_options` for either binding,
//! before the local short-circuit, so an invalid block fails at boot also when
//! a co-located provider wins, and `build` for a remote one. The error names
//! the gear, the contract, the dependency and the config path. Any other
//! client, generated or hand-written, is built with `new` and leaves the block
//! unread; the choice is made at compile time. So `resolving_client` names a
//! type, with its generic arguments written out (`Client::<Json>`), not a
//! module. The `new` of a client without options may return another type that
//! implements the contract.
//!
//! **Shared model.** The grammar, defaults, the owner name and the stacked
//! duplicate check live in `toolkit_macro_model::contract::consumes`, so
//! source tools read the same declaration; this module generates the wiring.

use heck::ToSnakeCase;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::ItemStruct;
use syn::Result as SynResult;
use toolkit_macro_model::contract::consumes::{self as model, ConsumedContract, Transport};

/// Parsed `#[toolkit::consumes(...)]` attribute: one entry per contract.
pub use toolkit_macro_model::contract::consumes::ConsumesDecl as ConsumesAttr;

/// Top-level entry point invoked by the proc-macro shim in `lib.rs`.
pub fn generate(attr: &ConsumesAttr, item: &ItemStruct) -> SynResult<TokenStream> {
    // `owner_gear` is the *gear name*, not the Rust type name: the runtime uses
    // it as a config key (`gears.<owner_gear>.clients.consumes.<dep>`) for
    // the ADR-0004 static-endpoint override, and as a log/error field. Gear
    // names are kebab-case, so derive it from the struct ident rather than
    // emitting `stringify!` — `stringify!(ApiContractsConsumer)` would look up
    // `gears.ApiContractsConsumer`, which no config declares, and the override
    // would silently never fire.
    let owner_gear = model::owner_gear(&item.ident, &item.attrs);
    attr.check_item(&item.attrs)?;
    let wirings = attr
        .contracts
        .iter()
        .map(|c| generate_one(c, &owner_gear))
        .collect::<SynResult<Vec<_>>>()?;
    Ok(quote! {
        #item
        #(#wirings)*
    })
}

/// The wire fn and `ConsumerRegistration` for one consumed contract.
fn generate_one(attr: &ConsumedContract, owner_gear: &str) -> SynResult<TokenStream> {
    let contract_path = &attr.contract;
    let contract_ident = attr.contract_ident()?;
    let contract_name = contract_ident.to_string();
    let from = &attr.from;

    // `<parent>::<Contract>RestResolvingClient` (or `GrpcResolvingClient`)
    // unless overridden; the naming rule is the model's.
    let resolving_client_path = attr.resolving_client_path()?;
    // What the runtime probes for readiness: the provider's REST endpoint, or
    // the gRPC service the client resolves.
    let remote = match attr.transport {
        Transport::Rest => quote! { ::toolkit::discovery::WireOutcome::Remote },
        Transport::Grpc => quote! {
            ::toolkit::discovery::WireOutcome::RemoteGrpc {
                service: #resolving_client_path::GRPC_SERVICE,
            }
        },
    };

    // A static endpoint skips discovery and counts as resolved, so one that the
    // client refuses on every call must stop start-up. No gRPC client has a TLS
    // default of its own.
    let static_endpoint_check = match attr.transport {
        Transport::Rest => quote! {
            {
                // Unused when the client declares the constant itself.
                #[allow(unused_imports)]
                use ::toolkit::discovery::ClientTlsDefault as _;
                ::toolkit::discovery::check_static_rest_endpoint(
                    <#resolving_client_path>::REQUIRES_TLS_BY_DEFAULT,
                    #owner_gear,
                    #from,
                    ::std::convert::AsRef::as_ref(&__resolver),
                    &__tuning,
                )?;
            }
        },
        Transport::Grpc => TokenStream::new(),
    };

    let wire_fn = format_ident!(
        "__toolkit_wire_{}_from_{}",
        contract_ident.to_string().to_snake_case(),
        from.replace(['-', '.'], "_"),
    );

    Ok(quote! {
        #[doc(hidden)]
        #[allow(non_snake_case)]
        fn #wire_fn(
            __hub: &::toolkit::ClientHub,
            __resolver: ::std::sync::Arc<dyn ::toolkit::discovery::EndpointResolver>,
            __tuning: ::toolkit::contract_support::wiring::ClientTuning,
        ) -> ::anyhow::Result<::toolkit::discovery::WireOutcome> {
            // Unused when the client implements `ConsumedClient`.
            #[allow(unused_imports)]
            use ::toolkit::discovery::PlainClient as _;

            // The SDK parses the entry's `options` for either binding, before
            // any return, so an invalid block fails at boot also when a
            // co-located provider wins.
            let __entry = ::toolkit::discovery::ClientEntry::new(
                __hub,
                #owner_gear,
                #from,
                ::std::stringify!(#contract_path),
            );
            let __options = ::toolkit::discovery::ClientProbe::<#resolving_client_path>::parse_options(
                &__entry.options::<dyn #contract_path>(__hub),
            )
            .map_err(|__e| __entry.invalid(&__e))?;
            // A compile-time (local) impl already registered wins — Profile 1.
            // Report `Local` so the runtime treats the dep as readiness-resolved
            // without a directory lookup.
            //
            // `try_get_local` rather than `try_get`: `try_get` also returns a
            // process-wide proxy, which is not a local impl and must not mark
            // the dependency resolved.
            if __hub.try_get_local::<dyn #contract_path>().is_some() {
                return ::std::result::Result::Ok(::toolkit::discovery::WireOutcome::Local);
            }
            // This gear provides the contract itself and its local client
            // failed: a proxy would call this gear over the network.
            __hub.check_own_client::<dyn #contract_path>()?;
            // This view already holds a proxy for the contract. In a gear's view
            // that means a second `#[consumes]` of the same contract, which would
            // silently share the first one's provider and settings. In the
            // process-wide hub (owner not a gear here) reuse it as before.
            if __hub.has_remote_proxy::<dyn #contract_path>() {
                if let ::std::option::Option::Some(__owner) = __hub.owner() {
                    return ::std::result::Result::Err(::anyhow::anyhow!(
                        "gear `{}` declares #[toolkit::consumes] for `{}` more than once \
                         (from = \"{}\"); a gear gets one client per contract",
                        __owner,
                        ::std::stringify!(#contract_path),
                        #from,
                    ));
                }
                __entry.reuses_proxy::<dyn #contract_path>(__hub);
                return ::std::result::Result::Ok(#remote);
            }
            #static_endpoint_check
            // Otherwise register the directory-resolving client. The tuning
            // is prepared by the runtime's proxy-wiring phase from the consumer's
            // `clients.consumes.<dep>` config and carries the process's platform-plane
            // credential source, so platform-plane methods attach
            // `X-ToolKit-Internal-Token` (`cpt-cf-adr-two-plane-auth`).
            let __client = ::toolkit::discovery::ClientProbe::<#resolving_client_path>::build(
                __resolver,
                #from,
                __tuning,
                __options,
                |__resolver, __from, __tuning| {
                    #resolving_client_path::new(__resolver, __from, __tuning)
                },
            );
            __hub.register_remote_proxy::<dyn #contract_path>(::std::sync::Arc::new(__client));
            ::std::result::Result::Ok(#remote)
        }

        ::toolkit::inventory::submit! {
            ::toolkit::discovery::ConsumerRegistration {
                owner_gear: #owner_gear,
                dep_gear: #from,
                wire: #wire_fn,
            }
        }

        // What `ClientHub::bind` is planned from. A contract without a lazy
        // client carries `None`: it compiles and is wired as before, and only
        // binding it is refused.
        ::toolkit::inventory::submit! {
            ::toolkit::binding::BindingDemand {
                owner_gear: #owner_gear,
                dep_gear: #from,
                contract: ::toolkit::binding::type_id_of::<dyn #contract_path>,
                name: #contract_name,
                install: {
                    // Unused when the contract has a lazy client.
                    #[allow(unused_imports)]
                    use ::toolkit::binding::ProbeFallback as _;
                    ::toolkit::binding::Probe::<dyn #contract_path>::INSTALL
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{ConsumesAttr, generate};
    use syn::parse_quote;

    fn expand(item: &syn::ItemStruct) -> String {
        let attr: ConsumesAttr = parse_quote!(contract = billing_sdk::BillingApi, from = "billing");
        generate(&attr, item).unwrap().to_string()
    }

    /// `owner_gear` is a config key (`gears.<owner_gear>.clients.consumes.<dep>`),
    /// so it must be the kebab gear name — not the Rust type name. Emitting
    /// `stringify!(ApiContractsConsumer)` made the static override unresolvable.
    #[test]
    fn owner_gear_is_kebab_case_of_the_struct_ident() {
        let out = expand(&parse_quote!(
            pub struct ApiContractsConsumer;
        ));
        assert!(
            out.contains(r#"owner_gear : "api-contracts-consumer""#),
            "expected kebab owner_gear, got:\n{out}"
        );
        assert!(
            !out.contains("stringify ! (ApiContractsConsumer)"),
            "owner_gear must not be the Rust type name"
        );
    }

    /// Version skew: a `#[toolkit::gear]` argument this macro's model does not
    /// know must not change the runtime key `gears.<owner_gear>.clients.consumes`.
    #[test]
    fn an_unknown_gear_argument_keeps_the_declared_owner() {
        for item in [
            parse_quote! {
                #[toolkit::gear(future_key = 1, name = "credstore", future_section(x))]
                pub struct CredStoreGear;
            },
            parse_quote! {
                #[toolkit::gear(future_section(x = 1), name = "credstore", future_key = a::b)]
                pub struct CredStoreGear;
            },
        ] {
            let out = expand(&item);
            assert!(out.contains(r#"owner_gear : "credstore""#), "got:\n{out}");
        }
    }

    /// With `#[toolkit::gear]` written below, its declared `name` is the key, even
    /// when it is not the kebab-case of the struct (`CredStoreGear` / `credstore`).
    #[test]
    fn declared_gear_name_wins_over_the_struct_ident() {
        let attr: ConsumesAttr =
            syn::parse_quote!(contract = authz::AuthZResolverApi, from = "authz-resolver");
        let item: syn::ItemStruct = syn::parse_quote! {
            #[toolkit::gear(name = "credstore", deps = [tenant_resolver], capabilities = [system, db], lifecycle(entry = "serve"))]
            pub struct CredStoreGear;
        };
        let out = generate(&attr, &item).unwrap().to_string();
        assert!(out.contains(r#"owner_gear : "credstore""#), "got:\n{out}");
    }

    #[test]
    fn an_unqualified_gear_attribute_names_the_gear() {
        let out = expand(&parse_quote! {
            #[gear(name = "billing-core")]
            pub struct BillingGear;
        });
        assert!(
            out.contains(r#"owner_gear : "billing-core""#),
            "got:\n{out}"
        );
    }

    /// `lifecycle(...)` is a parenthesised group; consuming it whole is what lets
    /// a `name` written after it still be read.
    #[test]
    fn a_name_after_a_lifecycle_group_is_read() {
        let out = expand(&parse_quote! {
            #[toolkit::gear(deps = [tenant_resolver], lifecycle(entry = "serve"), name = "credstore")]
            pub struct CredStoreGear;
        });
        assert!(out.contains(r#"owner_gear : "credstore""#), "got:\n{out}");
    }

    /// An attribute this cannot parse, or one that only ends in `gear`, falls
    /// back to the struct ident rather than failing the expansion.
    #[test]
    fn an_unreadable_or_foreign_gear_attribute_falls_back_to_the_ident() {
        for item in [
            parse_quote! {
                #[toolkit::gear(name = 42)]
                pub struct OrdersGear;
            },
            parse_quote! {
                #[other::gear(name = "billing")]
                pub struct OrdersGear;
            },
        ] {
            let out = expand(&item);
            assert!(out.contains(r#"owner_gear : "orders-gear""#), "got:\n{out}");
        }
    }

    /// The static-endpoint check reads the constant of the client it wires and
    /// runs after a local provider has won; gRPC clients have no such check.
    #[test]
    fn a_rest_client_is_checked_against_its_static_endpoint() {
        let item: syn::ItemStruct = parse_quote!(
            pub struct Orders;
        );
        let out = expand(&item);
        let check = out.find("check_static_rest_endpoint").expect("the check");
        assert!(
            out.contains(
                "< billing_sdk :: BillingApiRestResolvingClient > :: REQUIRES_TLS_BY_DEFAULT"
            ),
            "{out}"
        );
        assert!(out.find("try_get_local").expect("local lookup") < check);
        assert!(check < out.find("register_remote_proxy").expect("registration"));

        let grpc: ConsumesAttr = parse_quote!(
            contract = billing_sdk::BillingApi,
            from = "billing",
            transport = grpc
        );
        let out = generate(&grpc, &item).unwrap().to_string();
        assert!(!out.contains("check_static_rest_endpoint"), "{out}");
    }

    #[test]
    fn single_word_struct_ident_is_unchanged() {
        let out = expand(&parse_quote!(
            pub struct Orders;
        ));
        assert!(out.contains(r#"owner_gear : "orders""#), "got:\n{out}");
    }

    /// A second proxy for the same contract in a gear's view is a boot error;
    /// only the process-wide hub reuses an existing proxy.
    #[test]
    fn a_duplicate_in_a_gear_view_is_an_error() {
        let out = expand(&parse_quote!(
            pub struct OrdersGear;
        ));
        assert!(out.contains("__hub . owner ()"), "got:\n{out}");
        assert!(
            out.contains("stringify ! (billing_sdk :: BillingApi)"),
            "got:\n{out}"
        );
    }

    fn expand_with(attr: &str) -> syn::Result<String> {
        let attr: ConsumesAttr = syn::parse_str(attr)?;
        let item: syn::ItemStruct = parse_quote!(
            pub struct OrdersGear;
        );
        Ok(generate(&attr, &item)?.to_string())
    }

    /// The list form wires each contract and emits the struct once.
    #[test]
    fn a_contract_list_wires_each_contract() {
        let out = expand_with(
            r#"from = "registry", contract = [sdk::PlatformApi, sdk::TenantApi(from = "tenants")]"#,
        )
        .unwrap();
        assert_eq!(out.matches("pub struct OrdersGear").count(), 1, "{out}");
        assert_eq!(out.matches("ConsumerRegistration {").count(), 2, "{out}");
        assert_eq!(out.matches("BindingDemand {").count(), 2, "{out}");
        assert!(
            out.contains("__toolkit_wire_platform_api_from_registry"),
            "{out}"
        );
        assert!(
            out.contains("__toolkit_wire_tenant_api_from_tenants"),
            "{out}"
        );
        assert!(out.contains("sdk :: TenantApiRestResolvingClient"), "{out}");
    }

    #[test]
    fn transport_grpc_wires_the_grpc_resolving_client() {
        let out =
            expand_with(r#"contract = sdk::Api, from = "billing", transport = grpc"#).unwrap();
        assert!(
            out.contains("sdk :: ApiGrpcResolvingClient :: new"),
            "{out}"
        );
        assert!(
            out.contains("ClientProbe :: < sdk :: ApiGrpcResolvingClient > :: build"),
            "{out}"
        );
        assert!(
            out.contains("WireOutcome :: RemoteGrpc { service : sdk :: ApiGrpcResolvingClient :: GRPC_SERVICE"),
            "{out}"
        );
        assert!(!out.contains("RestResolvingClient"), "{out}");
    }

    /// A co-located provider does not skip the validation of the options.
    #[test]
    fn options_are_parsed_before_the_local_short_circuit() {
        let out = expand_with(r#"contract = sdk::Api, from = "billing""#).unwrap();
        let parse = out
            .find("ClientProbe :: < sdk :: ApiRestResolvingClient > :: parse_options")
            .expect(&out);
        assert!(parse < out.find("WireOutcome :: Local").unwrap(), "{out}");
        assert!(
            out.contains(r#"ClientEntry :: new (__hub , "orders-gear" , "billing" ,"#),
            "{out}"
        );
    }

    #[test]
    fn rest_is_the_default_transport() {
        let implicit = expand_with(r#"contract = sdk::Api, from = "billing""#).unwrap();
        let explicit =
            expand_with(r#"contract = sdk::Api, from = "billing", transport = rest"#).unwrap();
        assert_eq!(implicit, explicit);
        assert!(!implicit.contains("RemoteGrpc"), "{implicit}");
    }

    #[test]
    fn an_entry_sets_its_own_transport() {
        let out = expand_with(
            r#"from = "b", transport = grpc, contract = [sdk::Fast, sdk::Plain(transport = rest)]"#,
        )
        .unwrap();
        assert!(out.contains("sdk :: FastGrpcResolvingClient"), "{out}");
        assert!(out.contains("sdk :: PlainRestResolvingClient"), "{out}");
    }

    #[test]
    fn a_one_element_list_expands_like_the_single_form() {
        let single = expand_with(r#"contract = sdk::Api, from = "billing""#).unwrap();
        let list = expand_with(r#"contract = [sdk::Api], from = "billing""#).unwrap();
        assert_eq!(single, list);
    }

    #[test]
    fn an_entry_sets_its_own_resolving_client() {
        let out = expand_with(
            r#"from = "b", contract = [sdk::Api(resolving_client = sdk::rest::Client), sdk::Other]"#,
        )
        .unwrap();
        assert!(out.contains("sdk :: rest :: Client :: new"), "{out}");
        assert!(
            out.contains("sdk :: OtherRestResolvingClient :: new"),
            "{out}"
        );
    }

    /// A list and a separate attribute on one struct: each expands on its own,
    /// leaving the other attribute on the item for the compiler to expand next.
    #[test]
    fn a_list_mixes_with_a_separate_attribute() {
        let attr: ConsumesAttr =
            syn::parse_str(r#"from = "registry", contract = [sdk::PlatformApi, sdk::TenantApi]"#)
                .unwrap();
        let item: syn::ItemStruct = parse_quote! {
            #[toolkit::consumes(contract = billing_sdk::BillingApi, from = "billing")]
            pub struct OrdersGear;
        };
        let out = generate(&attr, &item).unwrap().to_string();
        assert!(
            out.contains("# [toolkit :: consumes (contract = billing_sdk :: BillingApi"),
            "{out}"
        );
        assert_eq!(out.matches("ConsumerRegistration {").count(), 2, "{out}");
        assert_eq!(out.matches("BindingDemand {").count(), 2, "{out}");
    }

    /// The demand names the contract and both gears, and takes the installer
    /// from the probe, so a contract without a lazy client still compiles.
    #[test]
    fn a_consumer_submits_a_binding_demand() {
        let out = expand_with(r#"contract = sdk::nested::PaymentApi, from = "billing""#).unwrap();
        let (_, demand) = out.split_once("BindingDemand {").expect("a demand");
        for part in [
            r#"owner_gear : "orders-gear""#,
            r#"dep_gear : "billing""#,
            "type_id_of :: < dyn sdk :: nested :: PaymentApi >",
            r#"name : "PaymentApi""#,
            "Probe :: < dyn sdk :: nested :: PaymentApi > :: INSTALL",
        ] {
            assert!(demand.contains(part), "{part}: {demand}");
        }
    }

    /// The own local client is checked before a proxy is reused or created.
    #[test]
    fn a_gear_whose_own_client_failed_gets_no_proxy() {
        let out = expand_with(r#"contract = sdk::Api, from = "billing""#).unwrap();
        let check = out.find("check_own_client").expect("checked");
        assert!(check < out.find("has_remote_proxy").unwrap(), "{out}");
        assert!(check < out.find("register_remote_proxy").unwrap(), "{out}");
    }

    #[test]
    fn a_contract_stacked_twice_is_an_error() {
        let attr: ConsumesAttr =
            syn::parse_str(r#"contract = billing_sdk::BillingApi, from = "a""#).unwrap();
        for item in [
            parse_quote! {
                #[toolkit::consumes(contract = billing_sdk::BillingApi, from = "b")]
                pub struct OrdersGear;
            },
            parse_quote! {
                #[consumes(from = "b", contract = [other::Api, billing_sdk::BillingApi])]
                pub struct OrdersGear;
            },
        ] {
            let err = generate(&attr, &item).unwrap_err().to_string();
            assert!(err.contains("consumed by another"), "{err}");
        }
    }

    #[test]
    fn dep_gear_is_the_verbatim_from_value() {
        let out = expand(&parse_quote!(
            pub struct OrdersGear;
        ));
        // `from` is a directory lookup key and must survive untouched.
        assert!(out.contains(r#"dep_gear : "billing""#), "got:\n{out}");
    }
}
