use quote::{ToTokens, quote};
use syn::parse_quote;

use super::{reject_rest_attrs, split};
use crate::rest_contract_parse::{ProjectionForm, RestContractAttr, RestContractModel, parse};

#[allow(clippy::needless_pass_by_value)] // called with `parse_quote!`
fn split_one(
    args: proc_macro2::TokenStream,
    method: syn::TraitItemFn,
) -> syn::Result<(syn::ItemTrait, RestContractModel)> {
    split(
        args,
        &parse_quote! {
            pub trait PaymentApi: Send + Sync {
                #method
            }
        },
    )
}

/// The projection of one method, generated server.
fn projected(method: syn::TraitItemFn) -> syn::Result<RestContractModel> {
    split_one(quote!(base_path = "/payments/v1"), method).map(|(_, model)| model)
}

fn error_of<T>(result: syn::Result<T>) -> String {
    result
        .map(|_| ())
        .expect_err("must be rejected")
        .to_string()
}

#[test]
fn the_base_trait_keeps_no_rest_attribute() {
    let (base, model) = split_one(
        quote!(base_path = "/payments/v1"),
        parse_quote! {
            /// Charge a payment.
            #[idempotency(IdempotentWrite)]
            #[post("/charges")]
            #[retryable]
            #[exposed]
            #[circuit_breaker(skip)]
            #[rest(errors(400))]
            async fn charge(&self, ctx: SecurityContext, req: Charge) -> Result<Receipt, Error>;
        },
    )
    .unwrap();

    let syn::TraitItem::Fn(method) = &base.items[0] else {
        panic!("a method");
    };
    let names: Vec<_> = method
        .attrs
        .iter()
        .map(|a| a.path().to_token_stream().to_string())
        .collect();
    assert_eq!(names, ["doc", "idempotency"]);

    assert_eq!(model.trait_ident, "PaymentApiRest");
    assert_eq!(model.base_trait.to_token_stream().to_string(), "PaymentApi");
    let charge = &model.methods[0];
    assert!(charge.retryable && charge.breaker_skip);
    assert_eq!(charge.exposed, Some(true));
    assert_eq!(charge.rest.errors.as_deref(), Some(&[400][..]));
}

#[test]
fn every_method_needs_a_verb_and_no_cfg() {
    let e = error_of(projected(parse_quote! {
        async fn charge(&self, ctx: SecurityContext) -> Result<(), Error>;
    }));
    assert!(e.contains("`charge` has no HTTP mapping"), "{e}");

    let e = error_of(projected(parse_quote! {
        #[cfg(feature = "extra")]
        #[get("/charges")]
        async fn charge(&self, ctx: SecurityContext) -> Result<(), Error>;
    }));
    assert!(e.contains("cannot be conditional"), "{e}");
}

#[test]
fn retry_follows_idempotency() {
    let retryable = |method: syn::TraitItemFn| projected(method).map(|m| m.methods[0].retryable);

    assert!(
        retryable(parse_quote! {
            #[idempotency(SafeRead)]
            #[get("/a")]
            async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
        })
        .unwrap()
    );
    assert!(
        !retryable(parse_quote! {
            #[idempotency(SafeRead)]
            #[no_retry]
            #[post("/a")]
            async fn evaluate(&self, ctx: SecurityContext, req: Req) -> Result<(), Error>;
        })
        .unwrap()
    );
    assert!(
        !retryable(parse_quote! {
            #[idempotency(IdempotentWrite)]
            #[put("/a")]
            async fn put(&self, ctx: SecurityContext, req: Req) -> Result<(), Error>;
        })
        .unwrap()
    );
    assert!(
        retryable(parse_quote! {
            #[idempotency(IdempotentWrite)]
            #[retryable]
            #[put("/a")]
            async fn put(&self, ctx: SecurityContext, req: Req) -> Result<(), Error>;
        })
        .unwrap()
    );
    // The verb does not make a call repeatable: only the declared semantics do.
    assert!(
        !retryable(parse_quote! {
            #[idempotency(NonIdempotentWrite)]
            #[get("/a")]
            async fn odd(&self, ctx: SecurityContext) -> Result<(), Error>;
        })
        .unwrap()
    );
}

#[test]
fn retry_overrides_are_checked() {
    let e = error_of(projected(parse_quote! {
        #[idempotency(NonIdempotentWrite)]
        #[retryable]
        #[post("/a")]
        async fn charge(&self, ctx: SecurityContext, req: Req) -> Result<(), Error>;
    }));
    assert!(e.contains("could repeat its effect"), "{e}");

    let e = error_of(projected(parse_quote! {
        #[idempotency(IdempotentWrite)]
        #[retryable]
        #[no_retry]
        #[post("/a")]
        async fn charge(&self, ctx: SecurityContext, req: Req) -> Result<(), Error>;
    }));
    assert!(e.contains("at most one of"), "{e}");

    let e = error_of(projected(parse_quote! {
        #[idempotency(SafeRead)]
        #[no_retry(attempts = 1)]
        #[get("/a")]
        async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
    }));
    assert!(e.contains("take no arguments"), "{e}");
}

#[test]
fn a_stream_needs_a_manual_server_and_is_never_retried() {
    let stream: syn::TraitItemFn = parse_quote! {
        #[idempotency(SafeRead)]
        #[streaming(multipart_mixed, open = fallible)]
        #[get("/events")]
        async fn events(&self, ctx: SecurityContext) -> Result<Event, Error>;
    };
    let e = error_of(projected(stream.clone()));
    assert!(e.contains("`server = manual`"), "{e}");

    let (base, model) = split_one(
        quote!(base_path = "/payments/v1", server = manual),
        stream.clone(),
    )
    .unwrap();
    assert!(!model.methods[0].retryable);
    assert!(model.methods[0].server_manual);
    // The wire framing is REST metadata; the open shape is part of the contract.
    let base = base.to_token_stream().to_string();
    assert!(base.contains("open = fallible"), "{base}");
    assert!(!base.contains("multipart_mixed"), "{base}");

    let mut retried = stream;
    retried.attrs.push(parse_quote!(#[retryable]));
    let e = error_of(split_one(
        quote!(base_path = "/payments/v1", server = manual),
        retried,
    ));
    assert!(e.contains("needs a unary"), "{e}");
}

#[test]
fn a_partial_manual_server_is_rejected() {
    let method: syn::TraitItemFn = parse_quote! {
        #[idempotency(SafeRead)]
        #[server_manual]
        #[get("/a")]
        async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
    };
    for args in [
        quote!(base_path = "/payments/v1"),
        quote!(base_path = "/payments/v1", server = manual),
    ] {
        let e = error_of(split_one(args, method.clone()));
        assert!(e.contains("cannot split this projection"), "{e}");
    }
}

/// Nothing would apply them: the routes are not generated.
#[test]
fn a_manual_server_rejects_visibility_and_authentication() {
    let read = |marker: proc_macro2::TokenStream| -> syn::TraitItemFn {
        parse_quote! {
            #[idempotency(SafeRead)]
            #marker
            #[get("/a")]
            async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
        }
    };
    let manual = || quote!(base_path = "/payments/v1", server = manual);
    split_one(manual(), read(quote!())).unwrap();

    for (marker, name) in [
        (quote!(#[exposed]), "#[exposed]"),
        (quote!(#[internal]), "#[internal]"),
        (quote!(#[anonymous]), "#[anonymous]"),
    ] {
        let e = error_of(split_one(manual(), read(marker.clone())));
        assert!(e.contains(&format!("`{name}` would have no effect")), "{e}");
        // The generated server applies them.
        projected(read(marker)).unwrap();
    }

    // The default is refused too when it is written out, in either order.
    for args in [
        quote!(server = manual, visibility = "internal"),
        quote!(visibility = "exposed", server = manual),
    ] {
        let e = error_of(syn::parse2::<RestContractAttr>(args));
        assert!(e.contains("`visibility` would have no effect"), "{e}");
    }
}

/// Published projections mark single methods, and their other routes use the
/// trait's visibility.
#[test]
fn a_standalone_projection_keeps_visibility_beside_a_manual_method() {
    let attr = syn::parse_str("base_path = \"/quotas/v1\", visibility = \"exposed\"").unwrap();
    let item = parse_quote! {
        pub trait QuotaApiRest: QuotaApi {
            #[get("/a")]
            #[server_manual]
            #[exposed]
            #[anonymous]
            async fn state(&self, ctx: SecurityContext) -> Result<(), Error>;
            #[get("/b")]
            async fn list(&self, ctx: SecurityContext) -> Result<(), Error>;
        }
    };
    let model = parse(attr, item, ProjectionForm::Standalone).unwrap();
    assert!(model.default_exposed);
    let manual: Vec<_> = model.methods.iter().map(|m| m.server_manual).collect();
    assert_eq!(manual, [true, false]);
}

#[test]
fn an_http_mapping_needs_rest_arguments() {
    let e = error_of(reject_rest_attrs(&parse_quote! {
        pub trait PaymentApi {
            #[get("/a")]
            async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
        }
    }));
    assert!(e.contains("needs `rest(base_path"), "{e}");
}

#[test]
fn a_manual_server_generates_the_client_and_binding_only() {
    let method: syn::TraitItemFn = parse_quote! {
        #[idempotency(SafeRead)]
        #[get("/a")]
        async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
    };
    let generate = |args| {
        let (_, model) = split_one(args, method.clone()).unwrap();
        crate::rest_contract::generate(&model).to_string()
    };

    let manual = generate(quote!(base_path = "/payments/v1", server = manual));
    assert!(manual.contains("struct PaymentApiRestClient"));
    assert!(manual.contains("fn payment_api_rest_http_binding"));
    assert!(!manual.contains("register_payment_api_rest_routes"));
    assert!(!manual.contains("RestRegistrar"));

    let generated = generate(quote!(base_path = "/payments/v1"));
    assert!(generated.contains("fn register_payment_api_rest_routes"));
    assert!(generated.contains("RestRegistrar for dyn PaymentApi"));
}

#[test]
fn only_an_unconditional_projection_drops_the_feature_gates() {
    let method: syn::TraitItemFn = parse_quote! {
        #[idempotency(SafeRead)]
        #[get("/a")]
        async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
    };
    let standalone = |args| {
        let item = parse_quote! {
            pub trait PaymentApiRest: PaymentApi {
                #[get("/a")]
                async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
            }
        };
        let attr = syn::parse2::<RestContractAttr>(args).unwrap();
        parse(attr, item, ProjectionForm::Standalone).unwrap()
    };
    let combined = |args| split_one(args, method.clone()).unwrap().1;
    let gates = |model: &RestContractModel| {
        let code = crate::rest_contract::generate(model).to_string();
        for item in [
            "struct PaymentApiRestClient",
            "struct PaymentApiRestResolvingClient",
        ] {
            assert!(code.contains(item), "{item}");
        }
        assert!(code.contains("fn register_payment_api_rest_routes"));
        ["rest-client", "rest-server"]
            .map(|feature| code.contains(&format!("cfg (feature = \"{feature}\")")))
    };

    let legacy_args = quote!(base_path = "/payments/v1");
    assert_eq!(gates(&standalone(legacy_args.clone())), [true, true]);
    assert_eq!(gates(&combined(legacy_args)), [true, true]);

    let unconditional = quote!(base_path = "/payments/v1", unconditional);
    assert_eq!(gates(&standalone(unconditional.clone())), [false, false]);
    assert_eq!(gates(&combined(unconditional)), [false, false]);
}

#[test]
fn a_repeated_unconditional_is_rejected() {
    let e = error_of(split_one(
        quote!(base_path = "/payments/v1", unconditional, unconditional),
        parse_quote! {
            #[idempotency(SafeRead)]
            #[get("/a")]
            async fn read(&self, ctx: SecurityContext) -> Result<(), Error>;
        },
    ));
    assert_eq!(e, "duplicate `unconditional`");
}
