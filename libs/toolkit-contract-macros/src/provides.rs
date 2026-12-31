//! `#[toolkit::provides]` — auto-wire a contract client into a module.
//!
//! Applied on the **gear struct** in the provider crate. Generates an
//! inherent async method `wire_<contract_snake>(&self, &GearCtx)` that:
//!   1. validates the contract IR (fail-fast at startup),
//!   2. reads typed wiring config from
//!      `gears.<gear>.clients.provides.<contract_snake>`,
//!   3. instantiates the local/REST/gRPC client per the wiring,
//!   4. registers the resulting `Arc<dyn Trait>` in the
//!      [`ClientHub`](toolkit::ClientHub). When the wiring selects a transport
//!      and the gear offers `local`, the gear itself still gets its local
//!      client; the other gears get the transport client.
//!
//! It also submits a [`toolkit::binding::ProviderRegistration`], so consumers in
//! the same process can bind the contract lazily.
//!
//! The struct itself is **not** modified — no fields added, no derives
//! injected — so the attribute composes freely with `#[toolkit::gear]`
//! and any other attribute macros. Multi-provide is supported by stacking
//! multiple `#[toolkit::provides(...)]` attributes, or by listing contracts in
//! one: `contract = [sdk::Api(local = ...), sdk::OtherApi(local = ...)]`.
//! `transports` and `policies` given at the top level apply to every entry
//! unless the entry sets its own; the other keys name one contract, so with
//! several contracts they go on the entry. Each contract generates a distinct
//! `wire_<contract_snake>` method.
//!
//! `expose = [rest]` also mounts the contract's inbound HTTP routes. The wire
//! method then always builds the local implementation, whatever client the
//! wiring config selects, and keeps it for the routes and for the gear's own
//! calls, so a factory error fails the wiring; the macro submits a
//! `toolkit::exposed_rest::ExposedContract`, which the gear registry turns
//! into the gear's REST capability.
//!
//! The attribute is read by `toolkit_macro_model::contract::provides`, which
//! owns its grammar, defaults and naming rules; this module generates the
//! `wire_*` methods from it.

use heck::ToSnakeCase;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{ItemStruct, Result as SynResult};
use toolkit_macro_model::contract::provides::{InboundProtocol, ProvidedContract, Transport};

/// Parsed `#[toolkit::provides(...)]` attribute: one entry per contract.
pub use toolkit_macro_model::contract::provides::ProvidesDecl as ProvidesAttr;

/// Top-level entry point invoked by the proc-macro shim in `lib.rs`.
pub fn generate(attr: &ProvidesAttr, item: &ItemStruct) -> SynResult<TokenStream> {
    let impls = attr
        .contracts
        .iter()
        .map(|c| generate_one(c, item))
        .collect::<SynResult<Vec<_>>>()?;
    Ok(quote! {
        #item
        #(#impls)*
    })
}

/// The `wire_<contract_snake>` method for one provided contract.
fn generate_one(attr: &ProvidedContract, item: &ItemStruct) -> SynResult<TokenStream> {
    let struct_ident = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();

    let contract_path = &attr.contract;
    let contract_ident = attr.contract_ident()?;
    let contract_snake = contract_ident.to_string().to_snake_case();
    let wire_method = format_ident!("wire_{contract_snake}");
    // Names and defaults come from the shared model.
    let config_key = attr.config_key()?;
    let ir_fn_path = attr.ir_fn_path()?;
    let rest_client_path = attr.rest_client_path()?;
    let grpc_client_path = attr.grpc_client_path()?;
    let rest_binding_fn_path = attr.rest_binding_fn_path()?;

    let factory = attr.local.as_ref();
    let enable_local = attr.offers(Transport::Local);
    let enable_rest = attr.offers(Transport::Rest);
    let enable_grpc = attr.offers(Transport::Grpc);

    // Policy stack expression. Default: `default_policy_stack()`.
    // Override: list of bare policy constructors → wrap each in `Arc::new(...)`
    // and feed into `policy_stack_from`.
    let policy_stack_expr = match &attr.policies {
        None => quote! { ::toolkit::wiring::default_policy_stack() },
        Some(list) if list.is_empty() => {
            quote! { ::std::sync::Arc::new(::toolkit_contract::policy::PolicyStack::new()) }
        }
        Some(list) => {
            let items = list.iter().map(|e| quote!(::std::sync::Arc::new(#e) as ::std::sync::Arc<dyn ::toolkit_contract::policy::Policy>));
            quote! { ::toolkit::wiring::policy_stack_from(vec![#(#items),*]) }
        }
    };

    // The policy stack is a local-transport construct: it wraps the in-process
    // call, and the generated REST/gRPC clients have no hook to run it through
    // (their `new(config)` takes no policies). A `compile_error!` would be
    // wrong — `transports = [local, rest]` with policies is legitimate, since
    // the transport is chosen at runtime from config and the policies do apply
    // on the local path. So warn at wiring time when the choice lands on a
    // transport that will ignore them, rather than dropping them silently.
    let policies_declared = attr.policies.is_some();
    let warn_policies_ignored = |transport: &str| {
        if policies_declared {
            let msg = format!(
                "contract `{contract_ident}`: `policies = [...]` is declared but the configured \
                 `{transport}` transport does not run them - the policy stack applies to the \
                 local (in-process) transport only"
            );
            quote! { ::tracing::warn!(gear = ctx.gear_name(), #msg); }
        } else {
            quote! {}
        }
    };
    let rest_policy_warning = warn_policies_ignored("rest");
    let grpc_policy_warning = warn_policies_ignored("grpc");

    // gRPC does not apply the REST-only pool/concurrency knobs or
    // `stream_reconnect`; on a `transport: grpc` wiring they parse but go
    // nowhere. Warn at wiring time rather than dropping them silently. The
    // message is a static literal (built here) and the offending keys ride along
    // as the structured `ignored` field, mirroring `warn_policies_ignored`.
    let grpc_rest_only_warning_msg = format!(
        "contract `{contract_ident}`: gRPC transport ignores these client tuning knobs; \
         pool_max_idle_per_host, pool_idle_timeout and max_concurrent_requests are REST-only, \
         and gRPC streams do not reconnect (stream_reconnect)"
    );
    let grpc_rest_only_warning = quote! {
        let __ignored = tuning.grpc_ignored_knobs();
        if !__ignored.is_empty() {
            ::tracing::warn!(gear = ctx.gear_name(), ignored = ?__ignored, #grpc_rest_only_warning_msg);
        }
    };

    let exposed = attr.exposes(InboundProtocol::Rest);
    let retain_local = retain_local(attr, &policy_stack_expr);

    // Build the match arms based on enabled transports.
    let local_arm = if exposed {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Local => ::std::sync::Arc::clone(&__local),
        }
    } else if let (true, Some(factory)) = (enable_local, factory) {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Local => {
                let __policies = #policy_stack_expr;
                #factory(ctx, __policies)?
            }
        }
    } else {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Local => {
                ::anyhow::bail!(
                    concat!(
                        "contract `", stringify!(#contract_ident),
                        "`: local transport is not enabled for gear `{}` ",
                        "(provider was declared with `transports = [...]` excluding `local`)"
                    ),
                    ctx.gear_name()
                )
            }
        }
    };

    let rest_arm = if enable_rest {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Rest { endpoint, tuning } => {
                #rest_policy_warning
                // Thread the process's platform-plane credential source onto the
                // client config so platform-plane (`PlatformSecurityContext`)
                // methods attach `X-ToolKit-Internal-Token`. `None` (Profile 1 /
                // no credential) attaches nothing (cpt-cf-adr-two-plane-auth).
                let __breaker = tuning.circuit_breaker_for(
                    &::std::format!("{}:{}", ctx.gear_name(), stringify!(#contract_ident)),
                );
                let __cfg = tuning.apply_to(endpoint)
                    .with_internal_token_provider(ctx.internal_token_provider())
                    .with_circuit_breaker(__breaker);
                ::std::sync::Arc::new(
                    #rest_client_path::new(__cfg)
                        .map_err(|e| ::anyhow::anyhow!(
                            concat!("building REST client for `", stringify!(#contract_ident), "`: {}"), e
                        ))?
                ) as ::std::sync::Arc<dyn #contract_path>
            }
        }
    } else {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Rest { .. } => {
                ::anyhow::bail!(
                    concat!(
                        "contract `", stringify!(#contract_ident),
                        "`: REST transport requested in config but provider was declared without `rest` in `transports = [...]`"
                    )
                )
            }
        }
    };

    let grpc_arm = if enable_grpc {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Grpc { endpoint, tuning } => {
                #grpc_policy_warning
                #grpc_rest_only_warning
                // See the REST arm: platform-plane methods attach the runtime
                // internal credential as `x-toolkit-internal-token` metadata.
                let __breaker = tuning.circuit_breaker_for(
                    &::std::format!("{}:{}", ctx.gear_name(), stringify!(#contract_ident)),
                );
                let __cfg = tuning.apply_to(endpoint)
                    .with_internal_token_provider(ctx.internal_token_provider())
                    .with_circuit_breaker(__breaker);
                ::std::sync::Arc::new(
                    #grpc_client_path::connect(__cfg).await
                        .map_err(|e| ::anyhow::anyhow!(
                            concat!("connecting gRPC client for `", stringify!(#contract_ident), "`: {}"), e
                        ))?
                ) as ::std::sync::Arc<dyn #contract_path>
            }
        }
    } else {
        quote! {
            ::toolkit_contract::wiring::ClientWiring::Grpc { .. } => {
                ::anyhow::bail!(
                    concat!(
                        "contract `", stringify!(#contract_ident),
                        "`: gRPC transport requested in config but provider was declared without `grpc` in `transports = [...]`"
                    )
                )
            }
        }
    };

    // REST binding validation is only meaningful if REST is enabled.
    let rest_binding_check = if enable_rest {
        quote! {
            ::toolkit_contract::ir::validation::validate_http_binding(&__ir, &#rest_binding_fn_path())
                .map_err(|errs| ::anyhow::anyhow!(
                    concat!("HTTP binding IR for `", stringify!(#contract_ident), "` failed validation: {:?}"),
                    errs
                ))?;
        }
    } else {
        quote! {}
    };

    let publish = publish_client(attr, &policy_stack_expr);
    let registration = provider_registration(attr, item)?;

    let expanded = quote! {
        #registration

        impl #impl_generics #struct_ident #ty_generics #where_clause {
            /// Auto-generated by `#[toolkit::provides]`. Validates the
            /// contract IR, reads wiring config, builds the requested
            /// transport, and registers the resulting client in the
            /// `ClientHub`.
            #[allow(clippy::needless_return, dead_code, unused_imports, unused_variables)]
            pub async fn #wire_method(
                &self,
                ctx: &::toolkit::GearCtx,
            ) -> ::anyhow::Result<()> {
                // (1) IR fail-fast at startup.
                let __ir = #ir_fn_path();
                ::toolkit_contract::ir::validation::validate_contract(&__ir)
                    .map_err(|errs| ::anyhow::anyhow!(
                        concat!("contract IR for `", stringify!(#contract_ident), "` failed validation: {:?}"),
                        errs
                    ))?;
                #rest_binding_check

                // (2) Read wiring config (or default to Local).
                let __wiring = ::toolkit::wiring::read_wiring(ctx, #config_key)?;
                let __is_local = ::std::matches!(
                    __wiring,
                    ::toolkit_contract::wiring::ClientWiring::Local
                );
                #retain_local

                // (3) Build per-transport client.
                let __client: ::std::sync::Arc<dyn #contract_path> = match __wiring {
                    #local_arm
                    #rest_arm
                    #grpc_arm
                };

                // (4) Publish in ClientHub.
                #publish
                Ok(())
            }
        }
    };

    let exposure = if exposed {
        generate_exposure(attr, item, &wire_method.to_string())?
    } else {
        quote! {}
    };
    Ok(quote! {
        #expanded
        #exposure
    })
}

/// The `ExposedContract` submission of one contract with `expose = [rest]`.
fn generate_exposure(
    attr: &ProvidedContract,
    item: &ItemStruct,
    wire_method: &str,
) -> SynResult<TokenStream> {
    if !item.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &item.generics,
            "`expose = [rest]` needs a concrete gear type: the host finds the routes by the type \
             of the registered gear",
        ));
    }
    let gear = &item.ident;
    let contract = &attr.contract;
    let name = quote!(#contract).to_string().replace(' ', "");
    let register_fn = format_ident!(
        "__register_{}_rest",
        attr.contract_ident()?.to_string().to_snake_case()
    );

    // A custom registrar owns the whole projection; the binding still says
    // which operations it has to register.
    let (binding, register) = if let Some(registrar) = &attr.rest_registrar {
        let binding = attr.rest_binding_fn_path()?;
        (
            quote! { #binding },
            quote! { #registrar(ctx, router, openapi, service) },
        )
    } else {
        (
            quote! { <dyn #contract as ::toolkit::api::RestRegistrar>::http_binding },
            quote! {
                ::anyhow::Result::Ok(
                    <dyn #contract as ::toolkit::api::RestRegistrar>::register_routes(
                        service, router, openapi,
                    )
                )
            },
        )
    };

    Ok(quote! {
        impl #gear {
            #[doc(hidden)]
            fn #register_fn(
                ctx: &::toolkit::GearCtx,
                router: ::toolkit::exposed_rest::Router,
                openapi: &dyn ::toolkit::api::OpenApiRegistry,
            ) -> ::anyhow::Result<::toolkit::exposed_rest::Router> {
                let service = ::toolkit::exposed_rest::local::<Self, dyn #contract>(
                    ctx,
                    #name,
                    #wire_method,
                )?;
                #register
            }
        }

        ::toolkit::inventory::submit! {
            ::toolkit::exposed_rest::ExposedContract {
                gear: ::std::any::TypeId::of::<#gear>,
                contract: #name,
                binding: #binding,
                register: #gear::#register_fn,
            }
        }
    })
}

/// Builds `__local`, the implementation of an exposed contract, once and before
/// the client is chosen: the routes need it even when the client is remote. The
/// local arm and [`publish_client`] reuse it.
fn retain_local(attr: &ProvidedContract, policy_stack_expr: &TokenStream) -> TokenStream {
    let contract_path = &attr.contract;
    match &attr.local {
        Some(factory) if attr.exposes(InboundProtocol::Rest) => quote! {
            let __local: ::std::sync::Arc<dyn #contract_path> = {
                let __policies = #policy_stack_expr;
                #factory(ctx, __policies)?
            };
            ::toolkit::exposed_rest::retain_local::<Self, dyn #contract_path>(
                ctx,
                ::std::sync::Arc::clone(&__local),
            );
        },
        _ => quote! {},
    }
}

/// Registers `__client` in the hub.
///
/// A transport client is for the other gears. The provider keeps calling its
/// own implementation, from the same registration. If that cannot be built,
/// wiring still succeeds and only the provider's own calls are unavailable.
///
/// An exposed contract already has its implementation in `__local`. The
/// provider calls that one, so it shares state with the inbound routes.
fn publish_client(attr: &ProvidedContract, policy_stack_expr: &TokenStream) -> TokenStream {
    let contract_path = &attr.contract;
    let factory = attr.local.as_ref();
    let (true, Some(factory)) = (attr.offers(Transport::Local), factory) else {
        return quote! { ctx.client_hub().register::<dyn #contract_path>(__client); };
    };
    let own = if attr.exposes(InboundProtocol::Rest) {
        quote! { ::std::result::Result::Ok(__local) }
    } else {
        quote! {
            (|| -> ::anyhow::Result<::std::sync::Arc<dyn #contract_path>> {
                let __policies = #policy_stack_expr;
                let __own: ::std::sync::Arc<dyn #contract_path> = #factory(ctx, __policies)?;
                ::std::result::Result::Ok(__own)
            })()
        }
    };
    quote! {
        if __is_local {
            ctx.client_hub().register::<dyn #contract_path>(__client);
        } else {
            let __own = #own;
            ctx.client_hub().register_with_local::<dyn #contract_path>(__client, __own);
        }
    }
}

/// Lets the runtime bind this gear's consumers to it (`ClientHub::bind`). A
/// generic gear has no single type to record.
fn provider_registration(attr: &ProvidedContract, item: &ItemStruct) -> SynResult<TokenStream> {
    if !item.generics.params.is_empty() {
        return Ok(TokenStream::new());
    }
    let struct_ident = &item.ident;
    let contract_path = &attr.contract;
    let config_key = attr.config_key()?;
    let local = attr.offers(Transport::Local);
    Ok(quote! {
        ::toolkit::inventory::submit! {
            ::toolkit::binding::ProviderRegistration {
                provider: ::toolkit::binding::type_id_of::<#struct_ident>,
                contract: ::toolkit::binding::type_id_of::<dyn #contract_path>,
                config_key: #config_key,
                local: #local,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::ProvidesAttr;

    fn parse_all(args: &str) -> syn::Result<ProvidesAttr> {
        syn::parse_str(args)
    }

    fn generate(args: &str) -> String {
        let attr = parse_all(args).expect("parses");
        let item: syn::ItemStruct = syn::parse_quote!(
            struct ClusterGear;
        );
        super::generate(&attr, &item).unwrap().to_string()
    }

    #[test]
    fn local_factories_can_mix_methods_and_function_paths() {
        let out =
            generate("contract = [sdk::A(local = self.build_a), sdk::B(local = Self::build_b)]");
        assert!(out.contains("self . build_a (ctx , __policies)"), "{out}");
        assert!(out.contains("Self :: build_b (ctx , __policies)"), "{out}");
    }

    #[test]
    fn a_contract_list_generates_one_struct_and_a_method_per_contract() {
        let out = generate("transports = [grpc], contract = [sdk::CacheApi, sdk::LockApi]");
        assert_eq!(out.matches("struct ClusterGear").count(), 1, "{out}");
        assert!(out.contains("fn wire_cache_api"), "{out}");
        assert!(out.contains("fn wire_lock_api"), "{out}");
    }

    #[test]
    fn a_one_element_list_expands_like_the_single_form() {
        assert_eq!(
            generate("contract = sdk::Api, local = make, transports = [local, rest]"),
            generate("contract = [sdk::Api(local = make)], transports = [local, rest]")
        );
    }

    /// Default names come from the model: IR fn, REST client, binding fn and
    /// config key all derive from the trait name.
    #[test]
    fn generated_wiring_uses_the_model_names() {
        let out = generate("contract = sdk::PaymentApi, transports = [rest]");
        assert!(out.contains("sdk :: payment_api_ir ()"), "{out}");
        assert!(out.contains("sdk :: PaymentApiRestClient :: new"), "{out}");
        assert!(
            out.contains("sdk :: payment_api_rest_http_binding ()"),
            "{out}"
        );
        assert!(
            out.contains(r#"read_wiring (ctx , "payment_api")"#),
            "{out}"
        );
    }

    #[test]
    fn a_contract_that_is_not_exposed_adds_no_routes() {
        let out = generate("contract = sdk::Api, local = make, transports = [local, rest]");
        assert!(!out.contains("ExposedContract"), "{out}");
        assert!(!out.contains("retain_local"), "{out}");
    }

    /// The local implementation is built once, before the client is chosen, so
    /// a remote client does not take the routes away.
    #[test]
    fn an_exposed_contract_keeps_its_local_implementation() {
        let out = generate(
            "contract = sdk::Api, local = make, transports = [local, rest], expose = [rest]",
        );
        assert_eq!(out.matches("make (ctx , __policies)").count(), 1, "{out}");
        let retained = out.find("retain_local").expect("retained");
        assert!(
            retained < out.find("match __wiring").expect("wiring"),
            "{out}"
        );
        assert!(
            out.contains(
                "< dyn sdk :: Api as :: toolkit :: api :: RestRegistrar > :: http_binding"
            ),
            "{out}"
        );
    }

    /// A provider need not depend on `axum` itself.
    #[test]
    fn an_exposed_contract_names_the_router_through_toolkit() {
        for args in [
            "contract = sdk::Api, local = make, expose = [rest]",
            "contract = sdk::Api, local = make, expose = [rest], rest_registrar = register",
        ] {
            let out = generate(args);
            assert!(!out.contains("axum"), "{out}");
            assert!(
                out.contains("router : :: toolkit :: exposed_rest :: Router"),
                "{out}"
            );
        }
    }

    #[test]
    fn a_custom_registrar_replaces_the_generated_one() {
        let out = generate(
            "contract = sdk::Api, local = make, expose = [rest], rest_registrar = routes::register",
        );
        assert!(
            out.contains("routes :: register (ctx , router , openapi , service)"),
            "{out}"
        );
        assert!(
            out.contains("binding : sdk :: api_rest_http_binding"),
            "{out}"
        );
        assert!(!out.contains("RestRegistrar"), "{out}");
    }

    #[test]
    fn only_a_concrete_gear_can_expose_a_contract() {
        let attr = parse_all("contract = sdk::Api, local = make, expose = [rest]").unwrap();
        let item: syn::ItemStruct = syn::parse_quote!(
            struct ClusterGear<T>(T);
        );
        let e = super::generate(&attr, &item).unwrap_err().to_string();
        assert!(e.contains("concrete gear type"), "{e}");
    }

    /// A gRPC-only provider gets no local factory call: the local arm reports
    /// the transport as not enabled.
    #[test]
    fn a_grpc_only_provider_generates_no_local_factory() {
        let out = generate(
            "contract = sdk::CacheApi, transports = [grpc], grpc_client = sdk::grpc::CacheClient",
        );
        assert!(out.contains("local transport is not enabled"), "{out}");
        assert!(!out.contains("__policies"), "{out}");
        assert!(!out.contains("register_with_local"), "{out}");
        assert!(out.contains("local : false"), "{out}");
        assert!(
            out.contains("sdk :: grpc :: CacheClient :: connect"),
            "{out}"
        );
    }

    /// The local factory builds the client of the local wiring, and the
    /// provider's own client next to a transport client.
    #[test]
    fn a_provider_offering_local_keeps_its_own_client_under_a_transport() {
        let out = generate("contract = sdk::Api, local = make, transports = [local, rest]");
        assert_eq!(out.matches("make (ctx , __policies)").count(), 2, "{out}");
        assert!(
            out.contains("register_with_local :: < dyn sdk :: Api > (__client , __own)"),
            "{out}"
        );
    }

    #[test]
    fn a_provider_submits_a_registration_unless_it_is_generic() {
        let out = generate("contract = sdk::Api, local = make, config_key = \"billing\"");
        let (_, record) = out.split_once("ProviderRegistration {").expect("a record");
        for part in [
            "type_id_of :: < ClusterGear >",
            "type_id_of :: < dyn sdk :: Api >",
            r#"config_key : "billing""#,
            "local : true",
        ] {
            assert!(record.contains(part), "{part}: {record}");
        }

        let attr = parse_all("contract = sdk::Api, local = make").unwrap();
        let generic: syn::ItemStruct = syn::parse_quote!(
            struct ClusterGear<T: Send>(T);
        );
        let out = super::generate(&attr, &generic).unwrap().to_string();
        assert!(!out.contains("ProviderRegistration"), "{out}");
        assert!(out.contains("fn wire_api"), "{out}");
    }
}
