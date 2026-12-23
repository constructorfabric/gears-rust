use super::{
    Capability, DurationUnit, GearDecl, HumanDuration, Lifecycle, StopTimeout, is_gear_attribute,
    validate_kebab_case,
};

fn parse(tokens: proc_macro2::TokenStream) -> syn::Result<GearDecl> {
    syn::parse2(tokens)
}

fn err(tokens: proc_macro2::TokenStream) -> String {
    match parse(tokens) {
        Ok(decl) => panic!("expected an error, got {decl:?}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_minimal_gear_has_no_capabilities_lifecycle_or_publication() {
    let decl = parse(quote::quote!(name = "orders")).unwrap();
    assert_eq!(decl.name, "orders");
    assert!(decl.capabilities.is_empty());
    assert!(decl.deps.is_empty());
    assert!(decl.ctor.is_none() && decl.client.is_none());
    assert!(decl.lifecycle.is_none() && decl.gts_publication.is_none());
    assert!(!decl.one_per_installation);
}

#[test]
fn lifecycle_defaults_to_serve_and_a_thirty_second_stop() {
    let decl = parse(quote::quote!(
        name = "x",
        capabilities = [stateful],
        lifecycle()
    ))
    .unwrap();
    let lc = decl.lifecycle.unwrap();
    assert_eq!(lc.entry, "serve");
    assert_eq!(
        lc.stop_timeout,
        StopTimeout::Fixed(HumanDuration {
            value: 30,
            unit: DurationUnit::Secs
        })
    );
    assert!(!lc.await_ready);
    assert!(lc.ready_warn_after.is_none());
}

#[test]
fn lifecycle_reads_every_setting() {
    let decl = parse(quote::quote!(
        name = "x",
        lifecycle(
            entry = "run",
            stop_timeout = "2m",
            await_ready,
            ready_warn_after = "500ms"
        )
    ))
    .unwrap();
    let lc = decl.lifecycle.unwrap();
    assert_eq!(lc.entry, "run");
    assert_eq!(
        lc.stop_timeout,
        StopTimeout::Fixed(HumanDuration {
            value: 2,
            unit: DurationUnit::Mins
        })
    );
    assert!(lc.await_ready);
    assert_eq!(
        lc.ready_warn_after.map(HumanDuration::to_duration),
        Some(std::time::Duration::from_millis(500))
    );

    let decl = parse(quote::quote!(
        name = "x",
        toolkit::gear::lifecycle(stop_timeout_fn = "shutdown_timeout", await_ready = false)
    ))
    .unwrap();
    let lc = decl.lifecycle.unwrap();
    assert!(matches!(&lc.stop_timeout, StopTimeout::Method(m) if m == "shutdown_timeout"));
    assert!(!lc.await_ready);
}

#[test]
fn lifecycle_rules() {
    for (tokens, expected) in [
        (
            quote::quote!(
                name = "x",
                lifecycle(stop_timeout = "30s", stop_timeout_fn = "f")
            ),
            "mutually exclusive",
        ),
        (
            quote::quote!(
                name = "x",
                lifecycle(entry = "serve", ready_warn_after = "30s")
            ),
            "ready_warn_after requires await_ready",
        ),
        (
            quote::quote!(
                name = "x",
                lifecycle(entry = "serve", ready_warn_after = 30)
            ),
            "ready_warn_after must be a string literal",
        ),
        (
            quote::quote!(name = "x", lifecycle(stop_timeout = "30 sec")),
            "invalid duration: 30 sec",
        ),
        (
            quote::quote!(name = "x", lifecycle(await_ready = "yes")),
            "await_ready must be a bool literal",
        ),
        (
            quote::quote!(name = "x", lifecycle(bogus = 1)),
            "expected lifecycle args",
        ),
        (
            quote::quote!(name = "x", lifecycle(), lifecycle()),
            "duplicate `lifecycle(...)` parameter",
        ),
    ] {
        let e = err(tokens.clone());
        assert!(e.contains(expected), "{tokens}: {e}");
    }
}

#[test]
fn resolve_is_shared_with_the_impl_attribute() {
    let lc = Lifecycle::resolve("run".to_owned(), Some("1h"), None, true, Some("90s")).unwrap();
    assert_eq!(
        lc.stop_timeout,
        StopTimeout::Fixed(HumanDuration {
            value: 1,
            unit: DurationUnit::Hours
        })
    );
    assert_eq!(
        lc.ready_warn_after,
        Some(HumanDuration {
            value: 90,
            unit: DurationUnit::Secs
        })
    );
}

#[test]
fn durations() {
    for (s, unit, value) in [
        ("500ms", DurationUnit::Millis, 500),
        ("45s", DurationUnit::Secs, 45),
        ("2m", DurationUnit::Mins, 2),
        ("1h", DurationUnit::Hours, 1),
    ] {
        assert_eq!(
            HumanDuration::parse(s).unwrap(),
            HumanDuration { value, unit }
        );
    }
    for bad in ["", "s", "-1s", "1d", "1.5s"] {
        assert!(HumanDuration::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(
        HumanDuration::parse("2m").unwrap().to_duration(),
        std::time::Duration::from_secs(120)
    );
}

#[test]
fn one_per_installation_is_kept() {
    assert!(
        parse(quote::quote!(name = "x", one_per_installation = true))
            .unwrap()
            .one_per_installation
    );
    assert!(
        !parse(quote::quote!(name = "x", one_per_installation = false))
            .unwrap()
            .one_per_installation
    );
    assert!(
        err(quote::quote!(name = "x", one_per_installation = "yes"))
            .contains("one_per_installation must be a bool")
    );
    assert!(
        err(quote::quote!(
            name = "x",
            one_per_installation = true,
            one_per_installation = true
        ))
        .contains("duplicate `one_per_installation` parameter")
    );
}

#[test]
fn capabilities_accept_idents_and_strings_and_suggest_typos() {
    let decl = parse(quote::quote!(
        name = "x",
        capabilities = [db, "rest", rest_host, stateful, system, grpc_hub, grpc]
    ))
    .unwrap();
    assert_eq!(
        decl.capabilities,
        [
            Capability::Db,
            Capability::Rest,
            Capability::RestHost,
            Capability::Stateful,
            Capability::System,
            Capability::GrpcHub,
            Capability::Grpc
        ]
    );
    for cap in &decl.capabilities {
        assert_eq!(Capability::from_name(cap.as_str()), Some(*cap));
    }
    let e = err(quote::quote!(name = "x", capabilities = [rets]));
    assert!(
        e.contains("unknown capability 'rets'") && e.contains("did you mean"),
        "{e}"
    );
    let e = err(quote::quote!(name = "x", capabilities = [zzzzzz]));
    assert!(e.contains("expected one of: db, rest"), "{e}");
    assert!(
        err(quote::quote!(name = "x", capabilities = db)).contains("capabilities must be an array")
    );
}

#[test]
fn deps_are_crate_idents_with_hyphenated_runtime_names() {
    let decl = parse(quote::quote!(
        name = "x",
        deps = [authn_resolver, types_registry]
    ))
    .unwrap();
    assert_eq!(decl.dep_gear_names(), ["authn-resolver", "types-registry"]);
    assert!(
        err(quote::quote!(name = "x", deps = [a::b])).contains("deps must be crate identifiers")
    );
    assert!(err(quote::quote!(name = "x", deps = a)).contains("deps must be an array"));
}

#[test]
fn argument_errors() {
    for (tokens, expected) in [
        (
            quote::quote!(capabilities = [db]),
            "name parameter is required",
        ),
        (quote::quote!(name = x), "name must be a string literal"),
        (
            quote::quote!(name = "a", name = "b"),
            "duplicate `name` parameter",
        ),
        (
            quote::quote!(name = "a", ctor = "X::new()"),
            "ctor must be a Rust expression",
        ),
        (
            quote::quote!(name = "a", client = 1),
            "client must be a trait path",
        ),
        (
            quote::quote!(name = "a", bogus = 1),
            "unknown attribute parameter",
        ),
        (quote::quote!(name = "file_parser"), "use 'file-parser'"),
    ] {
        let e = err(tokens.clone());
        assert!(e.contains(expected), "{tokens}: {e}");
    }
}

#[test]
fn kebab_case_rules() {
    assert!(validate_kebab_case("types-registry").is_ok());
    assert!(validate_kebab_case("a1-b2").is_ok());
    for (bad, expected) in [
        ("", "cannot be empty"),
        ("File", "must start with a lowercase letter"),
        ("-x", "must start with a lowercase letter"),
        ("x-", "must not end with a hyphen"),
        ("a--b", "consecutive hyphens"),
        ("a.b", "only lowercase letters"),
    ] {
        let e = validate_kebab_case(bad).unwrap_err();
        assert!(e.contains(expected), "{bad}: {e}");
    }
}

#[test]
fn gts_publication_defaults_the_publisher() {
    let decl = parse(quote::quote!(
        name = "x",
        gts_publication(crates = [crate, my_sdk])
    ))
    .unwrap();
    let publication = decl.gts_publication.unwrap();
    assert_eq!(publication.crates.len(), 2);
    assert!(!publication.publisher_explicit);
    let publisher = &publication.publisher;
    assert_eq!(
        quote::quote!(#publisher).to_string().replace(' ', ""),
        "::types_registry_sdk::publication"
    );

    let decl = parse(quote::quote!(
        name = "x",
        gts_publication(entities = Self::configured, publisher = test::adapter)
    ))
    .unwrap();
    let publication = decl.gts_publication.unwrap();
    assert!(publication.publisher_explicit && publication.entities.is_some());
    assert!(publication.crates.is_empty());
}

#[test]
fn gts_publication_errors() {
    for (tokens, expected) in [
        (
            quote::quote!(name = "x", gts_publication()),
            "publishes nothing",
        ),
        (
            quote::quote!(name = "x", gts_publication(crates = [a, a])),
            "crate listed twice",
        ),
        (
            quote::quote!(name = "x", gts_publication(crates = [a], crates = [b])),
            "duplicate `crates`",
        ),
        (
            quote::quote!(name = "x", gts_publication(crates = [a], on_admitted = f)),
            "`on_admitted` is removed",
        ),
        (
            quote::quote!(name = "x", gts_publication(crates = [a], bogus = f)),
            "unknown `gts_publication(...)` argument",
        ),
        (
            quote::quote!(
                name = "x",
                gts_publication(crates = [a]),
                gts_publication(crates = [b])
            ),
            "duplicate `gts_publication(...)` parameter",
        ),
    ] {
        let e = err(tokens.clone());
        assert!(e.contains(expected), "{tokens}: {e}");
    }
}

#[test]
fn gts_publication_needs_a_plain_non_system_struct() {
    let publishing = parse(quote::quote!(name = "x", gts_publication(crates = [crate]))).unwrap();
    let plain: syn::Generics = syn::Generics::default();
    let generic: syn::ItemStruct = syn::parse_quote!(
        struct X<T>(T);
    );
    assert!(publishing.check_item(&plain).is_ok());
    assert!(
        publishing
            .check_item(&generic.generics)
            .unwrap_err()
            .to_string()
            .contains("not supported on a generic gear struct")
    );

    let system = parse(quote::quote!(
        name = "x",
        capabilities = [system],
        gts_publication(crates = [crate])
    ))
    .unwrap();
    assert!(
        system
            .check_item(&plain)
            .unwrap_err()
            .to_string()
            .contains("not supported on a `system` gear")
    );

    // Without a publication, generics are fine.
    let plain_gear = parse(quote::quote!(name = "x", capabilities = [system])).unwrap();
    assert!(plain_gear.check_item(&generic.generics).is_ok());
}

#[test]
fn gear_attributes_are_recognised_by_path() {
    let item: syn::ItemStruct = syn::parse_quote! {
        #[toolkit::gear(name = "a")]
        #[gear(name = "b")]
        #[other::gear(name = "c")]
        #[toolkit::consumes(contract = x::Api, from = "y")]
        struct S;
    };
    let found: Vec<bool> = item.attrs.iter().map(is_gear_attribute).collect();
    assert_eq!(found, [true, true, false, false]);
    let decl = GearDecl::from_attribute(&item.attrs[0], &item.generics).unwrap();
    assert_eq!(decl.name, "a");
}
