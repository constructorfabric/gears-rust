#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
use heck::ToSnakeCase;
use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use syn::{
    DeriveInput, Expr, Ident, ImplItem, ItemImpl, Lit, LitStr, Meta, Path, Token, TypePath,
    parse_macro_input, punctuated::Punctuated,
};
// The arguments of `#[toolkit::gear]` are read by the shared model
// (ADR `docs/adrs/toolkit/0006-toolkit-shared-macro-model.md`); this crate
// only generates code from it.
use toolkit_macro_model::gear::{
    Capability, DurationUnit, GearDecl, HumanDuration, Lifecycle, StopTimeout,
};

/// Implementation of the `api_dto` attribute macro.
mod api_dto;
mod domain_model;
mod expand_vars;
mod grpc_client;
mod gts_publication;
mod temporary;
/// Implementation of the `temporary` attribute macro.
mod utils;

/// Main #[gear] attribute macro
///
/// `ctor` must be a Rust expression that evaluates to the gear instance,
/// e.g. `ctor = MyGear::new()` or `ctor = Default::default()`.
///
/// # Gear dependencies (`deps`)
///
/// `deps` lists the **crate identifiers** (`snake_case`) of gears that this gear
/// depends on.  The runtime gear name is derived by replacing underscores with
/// hyphens (`authn_resolver` → `"authn-resolver"`), which matches the universal
/// convention that `lib-name == gear-name` across the workspace.
///
/// The macro generates hidden `pub use` re-exports so the linker keeps each
/// dependency's `inventory::submit!` registration alive.  Because these
/// re-exports only exist in macro-expanded code, `cargo-shear` cannot see
/// them and will flag the dependency crates as unused.
///
/// **When adding a new gear dependency** you must also add the crate name to
/// the `[workspace.metadata.cargo-shear] ignored` list in the workspace
/// `Cargo.toml`, otherwise the `shear` CI job will fail.
#[proc_macro_attribute]
#[allow(clippy::too_many_lines)]
pub fn gear(attr: TokenStream, item: TokenStream) -> TokenStream {
    let config = parse_macro_input!(attr as GearDecl);
    let input = parse_macro_input!(item as DeriveInput);
    // `gts_publication(...)` needs a non-generic, non-system struct.
    if let Err(err) = config.check_item(&input.generics) {
        return err.to_compile_error().into();
    }

    // --- Clone all needed pieces early to avoid use-after-move issues ---
    let struct_ident = input.ident.clone();
    let generics_clone = input.generics.clone();
    let (impl_generics, ty_generics, where_clause) = generics_clone.split_for_impl();

    let name_owned: String = config.name.clone();
    let deps_idents: Vec<Ident> = config.deps.clone();
    // Runtime dep names (`authn_resolver` -> "authn-resolver"): the model's
    // rule, so source tools and the registry agree.
    let dep_gear_names: Vec<String> = config.dep_gear_names();
    let caps_for_asserts: Vec<Capability> = config.capabilities.clone();
    let caps_for_regs: Vec<Capability> = config.capabilities.clone();
    let ctor_expr_opt: Option<Expr> = config.ctor.clone();
    let client_trait_opt: Option<Path> = config.client.clone();
    let lifecycle_cfg_opt: Option<Lifecycle> = config.lifecycle;
    let gts_publication_cfg = config.gts_publication;

    // Prepare string literals for name/deps
    let name_lit = LitStr::new(&name_owned, Span::call_site());
    let deps_lits: Vec<LitStr> = dep_gear_names
        .iter()
        .map(|name| LitStr::new(name, Span::call_site()))
        .collect();

    // Constructor expression (provided or Default::default())
    let constructor = if let Some(expr) = &ctor_expr_opt {
        quote! { #expr }
    } else {
        // Use `<T as Default>::default()` so generics/where-clause are honored.
        quote! { <#struct_ident #ty_generics as ::core::default::Default>::default() }
    };

    // Compile-time capability assertions (no calls in consts)
    let mut cap_asserts = Vec::new();

    // Always assert Gear is implemented
    cap_asserts.push(quote! {
        const _: () = {
            #[allow(dead_code)]
            fn __toolkit_require_Gear_impl()
            where
                #struct_ident #ty_generics: ::toolkit::contracts::Gear,
            {}
        };
    });

    for cap in &caps_for_asserts {
        let q = match cap {
            Capability::Db => quote! {
                const _: () = {
                    #[allow(dead_code)]
                    fn __toolkit_require_DatabaseCapability_impl()
                    where
                        #struct_ident #ty_generics: ::toolkit::contracts::DatabaseCapability,
                    {}
                };
            },
            Capability::Rest => quote! {
                const _: () = {
                    #[allow(dead_code)]
                    fn __toolkit_require_RestApiCapability_impl()
                    where
                        #struct_ident #ty_generics: ::toolkit::contracts::RestApiCapability,
                    {}
                };
            },
            Capability::RestHost => quote! {
                const _: () = {
                    #[allow(dead_code)]
                    fn __toolkit_require_ApiGatewayCapability_impl()
                    where
                        #struct_ident #ty_generics: ::toolkit::contracts::ApiGatewayCapability,
                    {}
                };
            },
            Capability::Stateful => {
                if lifecycle_cfg_opt.is_none() {
                    // Only require direct RunnableCapability impl when lifecycle(...) is NOT used.
                    quote! {
                        const _: () = {
                            #[allow(dead_code)]
                            fn __toolkit_require_RunnableCapability_impl()
                            where
                                #struct_ident #ty_generics: ::toolkit::contracts::RunnableCapability,
                            {}
                        };
                    }
                } else {
                    quote! {}
                }
            }
            Capability::System => {
                // Selects the system group; the registration below requires
                // `SystemCapability`.
                quote! {}
            }
            Capability::GrpcHub => quote! {
                const _: () = {
                    #[allow(dead_code)]
                    fn __toolkit_require_GrpcHubCapability_impl()
                    where
                        #struct_ident #ty_generics: ::toolkit::contracts::GrpcHubCapability,
                    {}
                };
            },
            Capability::Grpc => quote! {
                const _: () = {
                    #[allow(dead_code)]
                    fn __toolkit_require_GrpcServiceCapability_impl()
                    where
                        #struct_ident #ty_generics: ::toolkit::contracts::GrpcServiceCapability,
                    {}
                };
            },
        };
        cap_asserts.push(q);
    }

    let gts_publication_items = match &gts_publication_cfg {
        Some(cfg) => gts_publication::expand(cfg, &struct_ident, &name_lit),
        None => proc_macro2::TokenStream::new(),
    };
    let gts_publication_registration = if gts_publication_cfg.is_some() {
        quote! {
            b.register_gts_publication_with_meta(#name_lit,
                gear.clone() as ::std::sync::Arc<dyn ::toolkit::gts_publication::GtsPublicationCapability>);
        }
    } else {
        proc_macro2::TokenStream::new()
    };

    // Registrator name (avoid lowercasing to reduce collisions)
    let struct_name_snake = struct_ident.to_string().to_snake_case();
    let registrator_name = format_ident!("__{}_registrator", struct_name_snake);

    // === Top-level extras (impl Runnable + optional ready shim) ===
    let mut extra_top_level = proc_macro2::TokenStream::new();

    if let Some(lc) = &lifecycle_cfg_opt {
        // If the type declares lifecycle(...), we generate Runnable at top-level.
        let entry_ident = format_ident!("{}", lc.entry);
        let timeout_config = lifecycle_timeout_tokens(&lc.stop_timeout);
        let ready_warn_after_config = ready_warn_after_tokens(lc.ready_warn_after);
        let await_ready_bool = lc.await_ready;

        if await_ready_bool {
            let ready_shim_ident =
                format_ident!("__toolkit_run_ready_shim_for_{}", struct_name_snake);

            // Runnable calls entry(cancel, ready). Shim is used by WithLifecycle in ready mode.
            extra_top_level.extend(quote! {
                #[::async_trait::async_trait]
                impl #impl_generics ::toolkit::lifecycle::Runnable for #struct_ident #ty_generics #where_clause {
                    async fn run(self: ::std::sync::Arc<Self>, cancel: ::tokio_util::sync::CancellationToken) -> ::anyhow::Result<()> {
                        let (_tx, _rx) = ::toolkit::tokio::sync::oneshot::channel::<()>();
                        let ready = ::toolkit::lifecycle::ReadySignal::from_sender(_tx);
                        self.#entry_ident(cancel, ready).await
                    }
                }

                #[doc(hidden)]
                #[allow(dead_code, non_snake_case)]
                fn #ready_shim_ident(
                    this: ::std::sync::Arc<#struct_ident #ty_generics>,
                    cancel: ::tokio_util::sync::CancellationToken,
                    ready: ::toolkit::lifecycle::ReadySignal,
                ) -> ::core::pin::Pin<Box<dyn ::core::future::Future<Output = ::anyhow::Result<()>> + Send>> {
                    Box::pin(async move { this.#entry_ident(cancel, ready).await })
                }
            });

            // Convenience `into_gear()` API.
            extra_top_level.extend(quote! {
                impl #impl_generics #struct_ident #ty_generics #where_clause {
                    /// Wrap this instance into a stateful gear with lifecycle configuration.
                    pub fn into_gear(self) -> ::toolkit::lifecycle::WithLifecycle<Self> {
                        ::toolkit::lifecycle::WithLifecycle::new_with_name(self, #name_lit)
                            #timeout_config
                            #ready_warn_after_config
                            .with_ready_mode(true, true, Some(#ready_shim_ident))
                    }
                }
            });
        } else {
            // No ready gating: Runnable calls entry(cancel).
            extra_top_level.extend(quote! {
                #[::async_trait::async_trait]
                impl #impl_generics ::toolkit::lifecycle::Runnable for #struct_ident #ty_generics #where_clause {
                    async fn run(self: ::std::sync::Arc<Self>, cancel: ::tokio_util::sync::CancellationToken) -> ::anyhow::Result<()> {
                        self.#entry_ident(cancel).await
                    }
                }

                impl #impl_generics #struct_ident #ty_generics #where_clause {
                    /// Wrap this instance into a stateful gear with lifecycle configuration.
                    pub fn into_gear(self) -> ::toolkit::lifecycle::WithLifecycle<Self> {
                        ::toolkit::lifecycle::WithLifecycle::new_with_name(self, #name_lit)
                            #timeout_config
                            #ready_warn_after_config
                            .with_ready_mode(false, false, None)
                    }
                }
            });
        }
    }

    // Capability registrations (builder API), with special handling for stateful + lifecycle
    let capability_registrations = caps_for_regs.iter().map(|cap| {
        match cap {
            Capability::Db => quote! {
                b.register_db_with_meta(#name_lit,
                    gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::DatabaseCapability>);
            },
            Capability::Rest => quote! {
                b.register_rest_with_meta(#name_lit,
                    gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::RestApiCapability>);
            },
            Capability::RestHost => quote! {
                b.register_rest_host_with_meta(#name_lit,
                    gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::ApiGatewayCapability>);
            },
            Capability::Stateful => {
                if let Some(lc) = &lifecycle_cfg_opt {
                    let timeout_config = lifecycle_timeout_tokens(&lc.stop_timeout);
                    let ready_warn_after_config = ready_warn_after_tokens(lc.ready_warn_after);
                    let await_ready_bool = lc.await_ready;
                    let ready_shim_ident =
                        format_ident!("__toolkit_run_ready_shim_for_{}", struct_name_snake);

                    if await_ready_bool {
                        quote! {
                            let wl = ::toolkit::lifecycle::WithLifecycle::from_arc_with_name(
                                    gear.clone(),
                                    #name_lit,
                                )
                                #timeout_config
                                #ready_warn_after_config
                                .with_ready_mode(true, true, Some(#ready_shim_ident));

                            b.register_stateful_with_meta(
                                #name_lit,
                                ::std::sync::Arc::new(wl) as ::std::sync::Arc<dyn ::toolkit::contracts::RunnableCapability>
                            );
                        }
                    } else {
                        quote! {
                            let wl = ::toolkit::lifecycle::WithLifecycle::from_arc_with_name(
                                    gear.clone(),
                                    #name_lit,
                                )
                                #timeout_config
                                #ready_warn_after_config
                                .with_ready_mode(false, false, None);

                            b.register_stateful_with_meta(
                                #name_lit,
                                ::std::sync::Arc::new(wl) as ::std::sync::Arc<dyn ::toolkit::contracts::RunnableCapability>
                            );
                        }
                    }
                } else {
                    // Alternative path: the type itself must implement RunnableCapability
                    quote! {
                        b.register_stateful_with_meta(#name_lit,
                            gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::RunnableCapability>);
                    }
                }
            },
            Capability::System => quote! {
                b.register_system_with_meta(#name_lit,
                    gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::SystemCapability>);
            },
            Capability::GrpcHub => quote! {
                b.register_grpc_hub_with_meta(#name_lit,
                    gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::GrpcHubCapability>);
            },
            Capability::Grpc => quote! {
                b.register_grpc_service_with_meta(#name_lit,
                    gear.clone() as ::std::sync::Arc<dyn ::toolkit::contracts::GrpcServiceCapability>);
            },
        }
    });

    // ClientHub DX helpers (optional)
    // Note: The `client` parameter now only triggers compile-time trait checks.
    // For client registration/access, use `hub.register::<dyn Trait>(client)` and
    // `hub.get::<dyn Trait>()` directly, or provide helpers in your *-sdk crate.
    let client_code = if let Some(client_trait_path) = &client_trait_opt {
        quote! {
            // Compile-time trait checks: object-safe + Send + Sync + 'static
            const _: () = {
                fn __toolkit_obj_safety<T: ?Sized + ::core::marker::Send + ::core::marker::Sync + 'static>() {}
                let _ = __toolkit_obj_safety::<dyn #client_trait_path> as fn();
            };

            impl #impl_generics #struct_ident #ty_generics #where_clause {
                pub const MODULE_NAME: &'static str = #name_lit;
            }
        }
    } else {
        // Even without a client trait, expose MODULE_NAME for ergonomics.
        quote! {
            impl #impl_generics #struct_ident #ty_generics #where_clause {
                pub const MODULE_NAME: &'static str = #name_lit;
            }
        }
    };

    // Generate re-exports for gear dependencies so their `inventory::submit!`
    // registrations survive linking when this gear is pulled in transitively.
    let dep_reexports: Vec<_> = deps_idents
        .iter()
        .map(|crate_ident| {
            let alias_ident = format_ident!("_gear_dep_{}", crate_ident);
            quote! {
                #[cfg(not(test))]
                #[doc(hidden)]
                pub use ::#crate_ident as #alias_ident;
            }
        })
        .collect();

    // Final expansion:
    let expanded = quote! {
        #input

        // Compile-time capability assertions (better errors if trait impls are missing)
        #(#cap_asserts)*

        // Re-export gear dependencies to force-link their inventory registrations
        #(#dep_reexports)*

        // Registrator that targets the *builder*, not the final registry
        #[doc(hidden)]
        fn #registrator_name(b: &mut ::toolkit::registry::RegistryBuilder) {
            use ::std::sync::Arc;

            let gear: Arc<#struct_ident #ty_generics> = Arc::new(#constructor);

            // register core with metadata (name + deps)
            b.register_core_with_meta(
                #name_lit,
                &[#(#deps_lits),*],
                gear.clone() as Arc<dyn ::toolkit::contracts::Gear>
            );

            // capabilities
            #(#capability_registrations)*
            #gts_publication_registration
        }

        ::toolkit::inventory::submit! {
            ::toolkit::registry::Registrator(#registrator_name)
        }

        #client_code

        // Top-level extras for lifecycle-enabled types (impl Runnable, ready shim, into_gear)
        #extra_top_level

        // GTS publication capability (`gts_publication(...)`)
        #gts_publication_items
    };

    TokenStream::from(expanded)
}

// ============================================================================
// Lifecycle Macro (impl-block attribute) — still supported for opt-in usage
// ============================================================================

#[proc_macro_attribute]
pub fn lifecycle(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr with Punctuated::<Meta, Token![,]>::parse_terminated);
    let impl_item = parse_macro_input!(item as ItemImpl);

    let cfg = match parse_lifecycle_args(args) {
        Ok(c) => c,
        Err(e) => return e.to_compile_error().into(),
    };

    // Extract impl type ident
    let ty = match &*impl_item.self_ty {
        syn::Type::Path(TypePath { path, .. }) => path.clone(),
        other => {
            return syn::Error::new_spanned(other, "unsupported impl target")
                .to_compile_error()
                .into();
        }
    };

    let runner_ident = format_ident!("{}", cfg.entry);
    let mut has_runner = false;
    let mut takes_ready_signal = false;
    for it in &impl_item.items {
        if let ImplItem::Fn(f) = it
            && f.sig.ident == runner_ident
        {
            has_runner = true;
            if f.sig.asyncness.is_none() {
                return syn::Error::new_spanned(f.sig.fn_token, "runner must be async")
                    .to_compile_error()
                    .into();
            }
            let input_count = f.sig.inputs.len();
            match input_count {
                2 => {}
                3 => {
                    if let Some(syn::FnArg::Typed(pat_ty)) = f.sig.inputs.iter().nth(2) {
                        match &*pat_ty.ty {
                            syn::Type::Path(tp) => {
                                if let Some(seg) = tp.path.segments.last() {
                                    if seg.ident == "ReadySignal" {
                                        takes_ready_signal = true;
                                    } else {
                                        return syn::Error::new_spanned(
                                            &pat_ty.ty,
                                            "third parameter must be ReadySignal when await_ready=true",
                                        )
                                            .to_compile_error()
                                            .into();
                                    }
                                }
                            }
                            other => {
                                return syn::Error::new_spanned(
                                    other,
                                    "third parameter must be ReadySignal when await_ready=true",
                                )
                                .to_compile_error()
                                .into();
                            }
                        }
                    }
                }
                _ => {
                    return syn::Error::new_spanned(
                        f.sig.inputs.clone(),
                        "invalid runner signature; expected (&self, CancellationToken) or (&self, CancellationToken, ReadySignal)",
                    )
                        .to_compile_error()
                        .into();
                }
            }
        }
    }
    if !has_runner {
        return syn::Error::new(
            Span::call_site(),
            format!("runner method `{}` not found in impl", cfg.entry),
        )
        .to_compile_error()
        .into();
    }

    // Fixed timeout or a provider evaluated at stop
    let timeout_config = lifecycle_timeout_tokens(&cfg.stop_timeout);
    let ready_warn_after_config = ready_warn_after_tokens(cfg.ready_warn_after);

    // Generated additions (outside of impl-block)
    let ty_ident = match ty.segments.last() {
        Some(seg) => seg.ident.clone(),
        None => {
            return syn::Error::new_spanned(
                &ty,
                "unsupported impl target: expected a concrete type path",
            )
            .to_compile_error()
            .into();
        }
    };
    let ty_snake = ty_ident.to_string().to_snake_case();

    let ready_shim_ident = format_ident!("__toolkit_run_ready_shim{ty_snake}");
    let await_ready_bool = cfg.await_ready;

    let extra = if takes_ready_signal {
        quote! {
            #[async_trait::async_trait]
            impl ::toolkit::lifecycle::Runnable for #ty {
                async fn run(self: ::std::sync::Arc<Self>, cancel: ::tokio_util::sync::CancellationToken) -> ::anyhow::Result<()> {
                    let (_tx, _rx) = ::toolkit::tokio::sync::oneshot::channel::<()>();
                    let ready = ::toolkit::lifecycle::ReadySignal::from_sender(_tx);
                    self.#runner_ident(cancel, ready).await
                }
            }

            #[doc(hidden)]
            #[allow(non_snake_case, dead_code)]
            fn #ready_shim_ident(
                this: ::std::sync::Arc<#ty>,
                cancel: ::tokio_util::sync::CancellationToken,
                ready: ::toolkit::lifecycle::ReadySignal,
            ) -> ::core::pin::Pin<Box<dyn ::core::future::Future<Output = ::anyhow::Result<()>> + Send>> {
                Box::pin(async move { this.#runner_ident(cancel, ready).await })
            }

            impl #ty {
                /// Converts this value into a stateful gear wrapper with configured stop-timeout.
                pub fn into_gear(self) -> ::toolkit::lifecycle::WithLifecycle<Self> {
                    ::toolkit::lifecycle::WithLifecycle::new(self)
                        #timeout_config
                        #ready_warn_after_config
                        .with_ready_mode(#await_ready_bool, true, Some(#ready_shim_ident))
                }
            }
        }
    } else {
        quote! {
            #[async_trait::async_trait]
            impl ::toolkit::lifecycle::Runnable for #ty {
                async fn run(self: ::std::sync::Arc<Self>, cancel: ::tokio_util::sync::CancellationToken) -> ::anyhow::Result<()> {
                    self.#runner_ident(cancel).await
                }
            }

            impl #ty {
                /// Converts this value into a stateful gear wrapper with configured stop-timeout.
                pub fn into_gear(self) -> ::toolkit::lifecycle::WithLifecycle<Self> {
                    ::toolkit::lifecycle::WithLifecycle::new(self)
                        #timeout_config
                        #ready_warn_after_config
                        .with_ready_mode(#await_ready_bool, false, None)
                }
            }
        }
    };

    let out = quote! {
        #impl_item
        #extra
    };
    out.into()
}

fn parse_lifecycle_args(args: Punctuated<Meta, Token![,]>) -> syn::Result<Lifecycle> {
    let mut method: Option<String> = None;
    let mut stop_timeout = None;
    let mut stop_timeout_fn = None;
    let mut await_ready = false;
    let mut ready_warn_after = None;

    for m in args {
        match m {
            Meta::NameValue(nv) if nv.path.is_ident("method") => {
                if let Expr::Lit(el) = nv.value {
                    if let Lit::Str(s) = el.lit {
                        method = Some(s.value());
                    } else {
                        return Err(syn::Error::new_spanned(
                            el,
                            "method must be a string literal",
                        ));
                    }
                } else {
                    return Err(syn::Error::new_spanned(
                        nv,
                        "method must be a string literal",
                    ));
                }
            }
            Meta::NameValue(nv) if nv.path.is_ident("stop_timeout") => {
                if let Expr::Lit(el) = nv.value {
                    if let Lit::Str(s) = el.lit {
                        stop_timeout = Some(s.value());
                    } else {
                        return Err(syn::Error::new_spanned(
                            el,
                            "stop_timeout must be a string literal like \"45s\"",
                        ));
                    }
                } else {
                    return Err(syn::Error::new_spanned(
                        nv,
                        "stop_timeout must be a string literal like \"45s\"",
                    ));
                }
            }
            Meta::NameValue(nv) if nv.path.is_ident("stop_timeout_fn") => {
                if let Expr::Lit(syn::ExprLit {
                    lit: Lit::Str(s), ..
                }) = nv.value
                {
                    stop_timeout_fn = Some(s.parse()?);
                } else {
                    return Err(syn::Error::new_spanned(
                        nv,
                        "stop_timeout_fn must name a method in a string literal",
                    ));
                }
            }
            Meta::NameValue(nv) if nv.path.is_ident("ready_warn_after") => {
                if let Expr::Lit(el) = nv.value {
                    if let Lit::Str(s) = el.lit {
                        ready_warn_after = Some(s.value());
                    } else {
                        return Err(syn::Error::new_spanned(
                            el,
                            "ready_warn_after must be a string literal like \"90s\"",
                        ));
                    }
                } else {
                    return Err(syn::Error::new_spanned(
                        nv,
                        "ready_warn_after must be a string literal like \"90s\"",
                    ));
                }
            }
            Meta::NameValue(nv) if nv.path.is_ident("await_ready") => {
                if let Expr::Lit(el) = nv.value {
                    if let Lit::Bool(b) = el.lit {
                        await_ready = b.value();
                    } else {
                        return Err(syn::Error::new_spanned(
                            el,
                            "await_ready must be a bool literal (true/false)",
                        ));
                    }
                } else {
                    return Err(syn::Error::new_spanned(
                        nv,
                        "await_ready must be a bool literal (true/false)",
                    ));
                }
            }
            Meta::Path(p) if p.is_ident("await_ready") => {
                await_ready = true;
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "expected named args: method=\"...\", stop_timeout=\"...\" or stop_timeout_fn=\"...\", await_ready=true|false, ready_warn_after=\"...\"",
                ));
            }
        }
    }

    let method = method.ok_or_else(|| {
        syn::Error::new(
            Span::call_site(),
            "missing required arg: method=\"runner_name\"",
        )
    })?;
    // The same validation and defaults as `lifecycle(...)` in `#[toolkit::gear]`.
    Lifecycle::resolve(
        method,
        stop_timeout.as_deref(),
        stop_timeout_fn,
        await_ready,
        ready_warn_after.as_deref(),
    )
}

/// Builder call for the stop timeout: a fixed duration or a method on the gear
/// evaluated at stop.
fn lifecycle_timeout_tokens(stop_timeout: &StopTimeout) -> proc_macro2::TokenStream {
    match stop_timeout {
        StopTimeout::Method(method) => quote! { .with_stop_timeout_fn(|gear| gear.#method()) },
        StopTimeout::Fixed(duration) => {
            let duration = duration_tokens(*duration);
            quote! { .with_stop_timeout(#duration) }
        }
    }
}

/// Builder tokens for a per-gear readiness warning period. Emits nothing when
/// unset, so the lifecycle's `DEFAULT_READY_WARN_AFTER` applies.
fn ready_warn_after_tokens(ready_warn_after: Option<HumanDuration>) -> proc_macro2::TokenStream {
    match ready_warn_after {
        None => quote! {},
        Some(duration) => {
            let duration = duration_tokens(duration);
            quote! { .with_ready_warn_after(#duration) }
        }
    }
}

fn duration_tokens(duration: HumanDuration) -> proc_macro2::TokenStream {
    let v = duration.value;
    match duration.unit {
        DurationUnit::Millis => quote! { ::std::time::Duration::from_millis(#v) },
        DurationUnit::Secs => quote! { ::std::time::Duration::from_secs(#v) },
        DurationUnit::Mins => quote! { ::std::time::Duration::from_secs(#v * 60) },
        DurationUnit::Hours => quote! { ::std::time::Duration::from_secs(#v * 3600) },
    }
}

// ============================================================================
// Client Generation Macros
// ============================================================================

/// Generate a gRPC client that wraps a tonic-generated service client
///
/// This macro generates a client struct that implements an API trait by delegating
/// to a tonic gRPC client, converting between domain types and protobuf messages.
///
/// # Example
///
/// ```ignore
/// #[toolkit::grpc_client(
///     api = "crate::contracts::UsersApi",
///     tonic = "toolkit_users_v1::users_service_client::UsersServiceClient<tonic::transport::Channel>",
///     package = "toolkit.users.v1"
/// )]
/// pub struct UsersGrpcClient;
/// ```
///
/// This generates:
/// - A struct wrapping the tonic client
/// - An async `connect(uri)` method
/// - A `from_channel(Channel)` constructor
/// - Validation that the client implements the API trait
///
/// Note: The actual trait implementation must be provided manually, as procedural
/// macros cannot introspect trait methods from external gears at compile time.
/// Each method should convert requests/responses using `.into()`.
///
/// # TLS between processes
///
/// The generated `connect` methods do not know the process TLS policy
/// (`tls.between_processes`, `tls.secure_profile`; ADR-0013
/// `cpt-cf-adr-encryption-between-processes`): they refuse `https` and dial
/// any `http` endpoint in plaintext, also under `native`. Such a client is an
/// independently constructed client in the sense of ADR-0013 "Secure
/// installation profile", outside the guarantees given there. Between
/// processes use a contract client (`#[toolkit::grpc_contract]` with
/// `#[toolkit::consumes]`), or pass `from_channel` a channel built with the
/// connector of `ClientTlsContext::process_grpc_connector`
/// (`toolkit_contract::runtime::tls`).
#[proc_macro_attribute]
pub fn grpc_client(attr: TokenStream, item: TokenStream) -> TokenStream {
    let config = parse_macro_input!(attr as grpc_client::GrpcClientConfig);
    let input = parse_macro_input!(item as DeriveInput);

    match grpc_client::expand_grpc_client(config, input) {
        Ok(expanded) => TokenStream::from(expanded),
        Err(e) => TokenStream::from(e.to_compile_error()),
    }
}

/// Generates API DTO (Data Transfer Object) boilerplate for REST API types.
///
/// This macro automatically derives the necessary traits and attributes for types
/// used in REST API requests and responses, ensuring they follow API conventions.
///
/// # Arguments
///
/// - `request` - Marks the type as a request DTO (adds `Deserialize` and `RequestApiDto`)
/// - `response` - Marks the type as a response DTO (adds `Serialize` and `ResponseApiDto`)
///
/// At least one of `request` or `response` must be specified. Both can be used together
/// for types that serve as both request and response DTOs.
///
/// # Generated Code
///
/// The macro generates:
/// - `#[derive(serde::Serialize)]` if `response` is specified
/// - `#[derive(serde::Deserialize)]` if `request` is specified
/// - `#[derive(utoipa::ToSchema)]` for `OpenAPI` schema generation
/// - `#[serde(rename_all = "snake_case")]` to enforce `snake_case` field naming
/// - `impl RequestApiDto` if `request` is specified
/// - `impl ResponseApiDto` if `response` is specified
///
/// # Examples
///
/// ```ignore
/// // Request-only DTO
/// #[api_dto(request)]
/// pub struct CreateUserRequest {
///     pub user_name: String,
///     pub email: String,
/// }
///
/// // Response-only DTO
/// #[api_dto(response)]
/// pub struct UserResponse {
///     pub id: String,
///     pub user_name: String,
/// }
///
/// // Both request and response
/// #[api_dto(request, response)]
/// pub struct UserDto {
///     pub id: String,
///     pub user_name: String,
/// }
/// ```
///
/// # Field Naming
///
/// All fields are automatically converted to `snake_case` in JSON serialization,
/// regardless of the Rust field name.
#[proc_macro_attribute]
pub fn api_dto(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attrs = parse_macro_input!(attr with Punctuated::<Ident, Token![,]>::parse_terminated);
    let input = parse_macro_input!(item as DeriveInput);
    TokenStream::from(api_dto::expand_api_dto(&attrs, &input))
}

/// Marks a struct or enum as a domain model, enforcing DDD boundaries at compile time.
///
/// This macro:
/// - Implements `DomainModel` for the type
/// - Validates at compile-time that fields do not use forbidden infrastructure types
///
/// # Usage
///
/// ```ignore
/// // Note: This example requires `toolkit` crate which is not available in proc-macro doctest context
/// use toolkit_macros::domain_model;
///
/// #[domain_model]
/// pub struct User {
///     pub id: i64,
///     pub email: String,
///     pub active: bool,
/// }
/// ```
///
/// # Compile-Time Enforcement
///
/// If any field uses an infrastructure type (e.g., `http::StatusCode`, `sqlx::Pool`),
/// the code will fail to compile with a clear error message:
///
/// ```compile_fail
/// use toolkit_macros::domain_model;
///
/// #[domain_model]
/// pub struct BadModel {
///     pub status: http::StatusCode,  // ERROR: forbidden crate 'http'
/// }
/// ```
///
/// # Forbidden Types
///
/// The macro blocks types from infrastructure crates:
/// - Database: `sqlx::*`, `sea_orm::*`
/// - HTTP/Web: `http::*`, `axum::*`, `hyper::*`
/// - External clients: `reqwest::*`, `tonic::*`
/// - File system: `std::fs::*`, `tokio::fs::*`
/// - Database-specific names: `PgPool`, `MySqlPool`, `SqlitePool`, `DatabaseConnection`
#[proc_macro_attribute]
pub fn domain_model(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as DeriveInput);
    TokenStream::from(domain_model::expand_domain_model(&input))
}

/// Marks an item as a temporary stand-in, tracked by a follow-up issue.
///
/// No-op at runtime: expands to the item unchanged plus an injected `#[doc]`
/// line, so it's both greppable (`grep -rn "TEMPORARY("`) and visible in
/// rustdoc/IDE hover. Applies to any item - struct, enum, impl block, fn.
///
/// # Usage
///
/// ```ignore
/// use toolkit_macros::temporary;
///
/// #[temporary(
///     tracking = "gears-rust#4347",
///     reason = "in-memory stand-in until the real storage backend lands"
/// )]
/// pub struct InMemoryFooRepo {
///     // ...
/// }
/// ```
///
/// Both `tracking` (`<repo>#<issue-number>`, e.g. `gears-rust#4347` or
/// `cargo-gears#89`) and `reason` are required and fail to compile if
/// missing, empty, or malformed.
#[proc_macro_attribute]
pub fn temporary(attr: TokenStream, item: TokenStream) -> TokenStream {
    match temporary::expand_temporary(attr.into(), &item.into()) {
        Ok(tokens) => TokenStream::from(tokens),
        Err(err) => TokenStream::from(err.to_compile_error()),
    }
}

/// Derive macro that implements [`toolkit::var_expand::ExpandVars`].
///
/// Mark individual `String` or `Option<String>` fields with `#[expand_vars]`
/// to have `${VAR}` placeholders expanded from environment variables when
/// `expand_vars()` is called.
///
/// ```ignore
/// #[derive(Deserialize, Default, ExpandVars)]
/// pub struct MyConfig {
///     #[expand_vars]
///     pub api_key: String,
///     #[expand_vars]
///     pub endpoint: Option<String>,
///     pub retries: u32, // not expanded
/// }
/// ```
#[proc_macro_derive(ExpandVars, attributes(expand_vars))]
pub fn derive_expand_vars(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    TokenStream::from(expand_vars::derive(&input))
}

#[cfg(test)]
mod lifecycle_timeout_tests {
    use super::*;
    use syn::parse::Parser;

    /// The gear's `lifecycle(...)` section, read by the shared model.
    fn gear_lifecycle(section: proc_macro2::TokenStream) -> syn::Result<Lifecycle> {
        let mut tokens = quote!(name = "x",);
        tokens.extend(section);
        let decl: GearDecl = syn::parse2(tokens)?;
        Ok(decl
            .lifecycle
            .unwrap_or_else(|| unreachable!("lifecycle(...) is given")))
    }

    fn impl_lifecycle(tokens: proc_macro2::TokenStream) -> syn::Result<Lifecycle> {
        parse_lifecycle_args(Punctuated::<Meta, Token![,]>::parse_terminated.parse2(tokens)?)
    }

    fn both_fail(gear: proc_macro2::TokenStream, imp: proc_macro2::TokenStream, expected: &str) {
        for err in [gear_lifecycle(gear), impl_lifecycle(imp)] {
            let msg = err.unwrap_err().to_string();
            assert!(msg.contains(expected), "{msg}");
        }
    }

    #[test]
    fn rejects_fixed_and_computed_timeouts_in_both_macros() {
        both_fail(
            quote!(lifecycle(
                stop_timeout = "30s",
                stop_timeout_fn = "shutdown_timeout"
            )),
            quote!(
                method = "serve",
                stop_timeout_fn = "shutdown_timeout",
                stop_timeout = "30s"
            ),
            "mutually exclusive",
        );
    }

    #[test]
    fn parses_ready_warn_after_in_both_macros() {
        let cfg = gear_lifecycle(quote!(lifecycle(
            entry = "serve",
            await_ready,
            ready_warn_after = "30s"
        )))
        .unwrap();
        assert_eq!(
            cfg.ready_warn_after,
            Some(HumanDuration {
                value: 30,
                unit: DurationUnit::Secs
            })
        );

        let cfg = impl_lifecycle(quote!(
            method = "serve",
            await_ready = true,
            ready_warn_after = "90s"
        ))
        .unwrap();
        assert_eq!(cfg.entry, "serve");
        assert_eq!(
            cfg.ready_warn_after,
            Some(HumanDuration {
                value: 90,
                unit: DurationUnit::Secs
            })
        );
    }

    #[test]
    fn rejects_ready_warn_after_without_await_ready_in_both_macros() {
        // `ready_warn_after` only bounds the readiness-signal wait, which exists
        // only under `await_ready`; without it the value would silently expand to
        // a no-op, so it must be a compile error.
        both_fail(
            quote!(lifecycle(entry = "serve", ready_warn_after = "30s")),
            quote!(method = "serve", ready_warn_after = "90s"),
            "ready_warn_after requires await_ready",
        );
    }

    #[test]
    fn rejects_non_string_ready_warn_after_in_both_macros() {
        // A non-string literal and a non-literal expression both fail.
        both_fail(
            quote!(lifecycle(entry = "serve", ready_warn_after = 30)),
            quote!(method = "serve", ready_warn_after = 30),
            "ready_warn_after must be a string literal",
        );
        let msg = impl_lifecycle(quote!(
            method = "serve",
            ready_warn_after = std::time::Duration::from_secs(30)
        ))
        .unwrap_err()
        .to_string();
        assert!(
            msg.contains("ready_warn_after must be a string literal"),
            "{msg}"
        );
    }

    #[test]
    fn duration_tokens_keep_their_unit() {
        for (s, expected) in [
            ("500ms", "from_millis (500u64)"),
            ("45s", "from_secs (45u64)"),
            ("2m", "from_secs (2u64 * 60)"),
            ("1h", "from_secs (1u64 * 3600)"),
        ] {
            let tokens = duration_tokens(HumanDuration::parse(s).unwrap()).to_string();
            assert!(tokens.contains(expected), "{s}: {tokens}");
        }
        let default = impl_lifecycle(quote!(method = "serve")).unwrap();
        assert!(
            lifecycle_timeout_tokens(&default.stop_timeout)
                .to_string()
                .contains("from_secs (30u64)")
        );
    }
}
