use quote::quote;
use syn::parse_quote;

use crate::rest_contract_parse::{ProjectionForm, RestContractAttr, RestContractModel, parse};

/// A standalone projection with one method.
#[allow(clippy::needless_pass_by_value)] // called with `parse_quote!`
fn projection(
    args: proc_macro2::TokenStream,
    method: syn::TraitItemFn,
) -> syn::Result<RestContractModel> {
    parse(
        syn::parse2::<RestContractAttr>(args)?,
        parse_quote! {
            pub trait UserApiRest: UserApi {
                #method
            }
        },
        ProjectionForm::Standalone,
    )
}

fn error_of(args: proc_macro2::TokenStream, method: syn::TraitItemFn) -> String {
    projection(args, method)
        .map(|_| ())
        .expect_err("must be rejected")
        .to_string()
}

#[allow(clippy::needless_pass_by_value)] // called with `quote!`
fn get(rest: proc_macro2::TokenStream) -> syn::TraitItemFn {
    parse_quote! {
        #[get("/users/{id}")]
        #[rest(#rest)]
        async fn get_user(&self, ctx: SecurityContext, id: String) -> Result<User, Error>;
    }
}

fn generated(args: proc_macro2::TokenStream, method: syn::TraitItemFn) -> String {
    crate::rest_contract::generate(&projection(args, method).unwrap()).to_string()
}

#[test]
fn errors_come_from_the_method_then_the_projection() {
    let errors = |args, rest| {
        projection(args, get(rest)).unwrap().methods[0]
            .rest
            .errors
            .clone()
    };
    let args = quote!(
        base_path = "/v1",
        errors(400, 500, 400),
        error_set(write, 409)
    );

    assert_eq!(errors(args.clone(), quote!()), Some(vec![400, 500]));
    assert_eq!(errors(args.clone(), quote!(errors(404))), Some(vec![404]));
    assert_eq!(errors(args.clone(), quote!(errors(write))), Some(vec![409]));
    assert_eq!(errors(args, quote!(errors())), Some(vec![]));
    // Unset everywhere: the generator documents `standard_errors`.
    assert_eq!(errors(quote!(base_path = "/v1"), quote!()), None);
}

#[test]
fn a_projection_without_settings_documents_what_it_did_before() {
    let out = generated(
        quote!(base_path = "/v1"),
        parse_quote! {
            /// Not published: `openapi_docs` is off.
            #[get("/users/{id}")]
            async fn get_user(&self, ctx: SecurityContext, id: String) -> Result<User, Error>;
        },
    );
    assert!(out.contains(". standard_errors (openapi)"), "{out}");
    assert!(
        out.contains(r#". operation_id ("user_api_rest_get_user")"#),
        "{out}"
    );
    assert!(!out.contains(". summary ("), "{out}");
    assert!(!out.contains(". tag ("), "{out}");
}

#[test]
fn documentation_settings_reach_the_operation() {
    let out = generated(
        quote!(
            base_path = "/v1",
            operation_id_prefix = "users.",
            tag = "Users",
            openapi_docs,
            params(id = "User id"),
            errors(400, 404)
        ),
        parse_quote! {
            /// Get a user
            ///
            /// Deleted users
            /// are not returned.
            ///
            /// # Errors
            /// For Rust readers.
            #[get("/users/{id}")]
            #[rest(response = "The user")]
            async fn get_user(&self, ctx: SecurityContext, id: String) -> Result<User, Error>;
        },
    );
    for expected in [
        r#". operation_id ("users.get_user")"#,
        r#". summary ("Get a user")"#,
        r#". description ("Deleted users are not returned.")"#,
        r#". tag ("Users")"#,
        r#". path_param ("id" , "User id")"#,
        r#""The user""#,
        ". error_400 (openapi) . error_404 (openapi)",
    ] {
        assert!(out.contains(expected), "missing {expected} in {out}");
    }
    assert!(!out.contains("standard_errors"), "{out}");
}

#[test]
fn one_method_can_be_described_without_publishing_the_others() {
    let out = generated(
        quote!(base_path = "/v1"),
        get(quote!(summary = "Get a user", description = "By id.")),
    );
    assert!(out.contains(r#". summary ("Get a user")"#), "{out}");
    assert!(out.contains(r#". description ("By id.")"#), "{out}");
}

/// Leaves it to the type of the value whether `$select` narrows a page's items.
const SELECTED: &str = ":: toolkit :: api :: select :: Selectable (__value) \
                        . into_selected_response (__selected . as_deref ())";

#[test]
fn odata_settings_choose_the_extractor_and_the_parameters() {
    let list = |query: syn::Type, rest: proc_macro2::TokenStream| {
        generated(
            quote!(base_path = "/v1"),
            parse_quote! {
                #[get("/users")]
                #[rest(#rest)]
                async fn list(&self, ctx: SecurityContext, query: #query) -> Result<Page<User>, Error>;
            },
        )
    };

    let plain = list(
        parse_quote!(&ODataQuery),
        quote!(odata(filter = UserFilter, orderby = UserOrder, select)),
    );
    for expected in [
        "odata :: OData (query)",
        ". with_odata_filter :: < UserFilter > ()",
        ". with_odata_orderby :: < UserOrder > ()",
        ". with_odata_select ()",
        SELECTED,
    ] {
        assert!(plain.contains(expected), "missing {expected} in {plain}");
    }

    let mixed = list(
        parse_quote!(ListQuery),
        quote!(odata(params(include_subtree = "Descend"))),
    );
    assert!(
        mixed.contains("odata :: ODataWith < ListQuery >"),
        "{mixed}"
    );
    assert!(
        mixed.contains(r#"("include_subtree" , "Descend")"#),
        "{mixed}"
    );
    assert!(!mixed.contains(SELECTED), "{mixed}");
    assert!(
        mixed.contains(". require_odata_options_of :: < ListQuery > ()"),
        "{mixed}"
    );
    assert!(!plain.contains("require_odata_options_of"), "{plain}");
}

#[test]
fn a_scalar_response_is_documented_by_its_type() {
    for (ok, expected) in [
        (parse_quote!(String), r#""" , "string" , false"#),
        (parse_quote!(u64), r#""" , "integer" , false"#),
        (parse_quote!(Option<bool>), r#""" , "boolean" , true"#),
        // JSON has no NaN and no infinity: they are sent as `null`.
        (parse_quote!(f32), r#""" , "number" , true"#),
        (parse_quote!(f64), r#""" , "number" , true"#),
        (parse_quote!(Option<f64>), r#""" , "number" , true"#),
    ] {
        let ok: syn::Type = ok;
        let out = generated(
            quote!(base_path = "/v1"),
            parse_quote! {
                #[get("/users/{id}")]
                async fn name(&self, ctx: SecurityContext, id: String) -> Result<#ok, Error>;
            },
        );
        let call = format!(
            ". json_scalar_response (openapi , :: axum :: http :: StatusCode :: OK , {expected})"
        );
        assert!(out.contains(&call), "missing {call} in {out}");
    }
}

#[test]
fn a_response_type_is_sent_and_documented_but_not_decoded() {
    let method = |ok: syn::Type, rest: proc_macro2::TokenStream| {
        generated(
            quote!(base_path = "/v1"),
            parse_quote! {
                #[get("/users")]
                #[rest(#rest)]
                async fn list(&self, ctx: SecurityContext, query: &ODataQuery) -> Result<#ok, Error>;
            },
        )
    };
    let convert = "< UserDto as :: std :: convert :: From < _ >> :: from";

    let object = method(parse_quote!(User), quote!(response_type = UserDto));
    for expected in [
        format!(". await . map ({convert}) . map (:: axum :: Json)"),
        ". json_response_with_schema :: < UserDto > (".to_owned(),
        // The client and the contract keep the contract's type.
        "Result < User , Error >".to_owned(),
    ] {
        assert!(object.contains(&expected), "missing {expected} in {object}");
    }

    let page = method(
        parse_quote!(toolkit_odata::Page<User>),
        quote!(response_type = UserDto, odata(select)),
    );
    for expected in [
        format!(". map (| __page | __page . map_items ({convert}))"),
        ". json_response_with_schema :: < toolkit_odata :: Page < UserDto > > (".to_owned(),
        SELECTED.to_owned(),
    ] {
        assert!(page.contains(&expected), "missing {expected} in {page}");
    }

    let unset = method(parse_quote!(User), quote!());
    assert!(unset.contains(". await . map (:: axum :: Json)"), "{unset}");
}

/// `$select` is applied to the value that is sent, and in the same way however
/// its type is spelled: `UserPage` may be an alias of a page.
#[test]
fn a_response_type_is_selected_after_the_conversion() {
    for (wire, spelled) in [
        (
            quote!(toolkit_odata::Page<UserDto>),
            "toolkit_odata :: Page < UserDto >",
        ),
        (quote!(UserPage), "UserPage"),
    ] {
        let out = generated(
            quote!(base_path = "/v1"),
            parse_quote! {
                #[get("/users")]
                #[rest(response_type = #wire, odata(select))]
                async fn list(&self, ctx: SecurityContext, query: &ODataQuery) -> Result<UserList, Error>;
            },
        );
        for expected in [
            // The wrapper is converted as a whole.
            format!(
                ". map (< {spelled} as :: std :: convert :: From < _ >> :: from) . map (| __value |"
            ),
            format!(". json_response_with_schema :: < {spelled} > ("),
            SELECTED.to_owned(),
        ] {
            assert!(out.contains(&expected), "missing {expected} in {out}");
        }
    }
}

#[test]
fn a_response_type_needs_a_response_body() {
    let e = error_of(
        quote!(base_path = "/v1"),
        parse_quote! {
            #[delete("/users/{id}")]
            #[rest(response_type = UserDto)]
            async fn delete(&self, ctx: SecurityContext, id: String) -> Result<(), Error>;
        },
    );
    assert!(e.contains("`response_type` needs a response body"), "{e}");
}

#[test]
fn malformed_settings_are_rejected() {
    let v1 = || quote!(base_path = "/v1");
    for (rest, expected) in [
        (quote!(bogus = "x"), "unknown `#[rest(...)]` key `bogus`"),
        (quote!(tag = "a", tag = "b"), "duplicate `tag`"),
        (
            quote!(response_type = A, response_type = B),
            "duplicate `response_type`",
        ),
        (quote!(errors(418)), "unsupported error status 418"),
        (quote!(errors(write)), "unknown error set `write`"),
        (quote!(params(user = "x")), "is not a placeholder"),
        (quote!(request = "x"), "this method has none"),
        (quote!(status = 204), "must return `()`"),
        (quote!(status = 202), "unsupported `status = 202`"),
        (quote!(odata(select)), "this method has none"),
        (quote!(operation_id = " "), "cannot be empty"),
    ] {
        let e = error_of(v1(), get(rest));
        assert!(e.contains(expected), "{expected}: {e}");
    }

    let e = error_of(quote!(base_path = "/v1", bogus), get(quote!()));
    assert!(
        e.contains("unknown REST projection argument `bogus`"),
        "{e}"
    );
    let e = error_of(
        quote!(base_path = "/v1", server = manual, tag = "Users"),
        parse_quote! {
            #[get("/users")]
            async fn list(&self, ctx: SecurityContext) -> Result<User, Error>;
        },
    );
    assert!(e.contains("belong to the manual routes"), "{e}");
    let e = error_of(quote!(base_path = "/v1", server = manual), get(quote!()));
    assert!(e.contains("describes a generated route"), "{e}");
}

#[test]
fn operation_ids_are_unique_within_a_projection() {
    let result = parse(
        syn::parse2(quote!(base_path = "/v1")).unwrap(),
        parse_quote! {
            pub trait UserApiRest: UserApi {
                #[get("/a")]
                #[rest(operation_id = "users.list")]
                async fn a(&self, ctx: SecurityContext) -> Result<User, Error>;
                #[get("/b")]
                #[rest(operation_id = "users.list")]
                async fn b(&self, ctx: SecurityContext) -> Result<User, Error>;
            }
        },
        ProjectionForm::Standalone,
    );
    let e = result.map(|_| ()).expect_err("duplicate id").to_string();
    assert!(
        e.contains("duplicate REST operation id `users.list`"),
        "{e}"
    );
}
