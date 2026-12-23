use syn::{FnArg, ItemTrait, Meta, Pat, ReturnType, TraitItem, TraitItemFn, Type};

/// Parsed arguments of the `#[contract(...)]` attribute (shared model).
pub use toolkit_macro_model::contract::ContractAttr;
use toolkit_macro_model::contract::ContractDecl;

use crate::model::{
    ContractModel, Idempotency, MethodKind, MethodModel, ParamModel, ParamRole, StreamOpen,
};

/// Param-level attributes the macro consumes and must NOT leak into the
/// emitted trait. Kept in sync with `is_secctx_attr` below and with the
/// helper-attribute list declared on the `#[contract]` proc-macro itself.
const SECCTX_ATTRS: &[&str] = &["secctx", "security_context"];

fn is_secctx_attr(attr: &syn::Attribute) -> bool {
    SECCTX_ATTRS.iter().any(|n| attr.path().is_ident(n))
}

/// Builds a [`ContractModel`] from the attribute arguments and the annotated trait, validating the name suffix and methods.
pub fn parse_trait(attr: ContractAttr, item: &ItemTrait) -> syn::Result<ContractModel> {
    // Identity: the trait-name suffix and a version marker that agrees with
    // `version` (ADR-0007). Shared with source tools.
    let identity = ContractDecl::new(attr, item)?;

    let mut methods = Vec::new();

    for trait_item in &item.items {
        let TraitItem::Fn(method) = trait_item else {
            continue;
        };
        methods.push(parse_method(method)?);
    }

    let attrs = item.attrs.clone();

    Ok(ContractModel {
        gear: identity.gear,
        version: identity.version,
        trait_name: identity.trait_name,
        vis: item.vis.clone(),
        supertraits: item.supertraits.clone(),
        methods,
        attrs,
        kind: identity.kind,
    })
}

fn parse_method(method: &TraitItemFn) -> syn::Result<MethodModel> {
    let sig = &method.sig;
    let name = sig.ident.clone();

    let is_streaming = has_attr(&method.attrs, "streaming");
    let idempotency = parse_idempotency(&method.attrs)?;

    // The open shape (immediate vs fallible/awaited) is selected explicitly by
    // `#[streaming(open = fallible)]` and cross-checked against `async` — see
    // `stream_attr`. A framing selector is rejected here: the base trait is
    // transport-agnostic, so `multipart_mixed`/`sse` name a media type it does
    // not have. `async fn` *without* `#[streaming]` is just the unary form.
    let mut streaming_attrs = method
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("streaming"));
    let open = match streaming_attrs.next() {
        Some(attr) => {
            // Reject a SECOND `#[streaming]` rather than silently parsing only
            // the first — the projections dedup the same way, and letting a
            // second attribute be ignored hides an authoring mistake.
            if let Some(dup) = streaming_attrs.next() {
                return Err(syn::Error::new_spanned(
                    dup,
                    "duplicate `#[streaming]` attribute: a streaming method declares it exactly \
                     once (the open selector goes in that one attribute)",
                ));
            }
            let args = crate::stream_attr::parse_streaming_args(attr)?;
            if args.framing.is_some() {
                return Err(syn::Error::new_spanned(
                    attr,
                    "#[contract]: `#[streaming]` takes no framing selector on the base trait. A \
                     framing such as `multipart_mixed` names an HTTP media type, and the base \
                     contract is transport-agnostic. Declare the framing on the `#[rest_contract]` \
                     projection instead. `open = fallible` is allowed here.",
                ));
            }
            crate::stream_attr::resolve_stream_open(
                args.open,
                sig.asyncness.is_some(),
                name.span(),
            )?
        }
        None => StreamOpen::Immediate,
    };

    let kind = if is_streaming {
        MethodKind::ServerStreaming
    } else {
        MethodKind::Unary
    };

    let params = parse_params(&sig.inputs)?;
    let (output_type, error_type) = parse_return_type(&sig.output, sig.ident.span())?;
    let attrs = method
        .attrs
        .iter()
        .filter(|a| !is_macro_attr(a))
        .cloned()
        .collect();
    let optional = method.default.is_some();

    // Strip param-level `#[secctx]` / `#[security_context]` from the cloned
    // signature so they don't appear on the user-visible trait definition.
    // The same pattern is used for method-level `#[streaming]` / `#[idempotency]`.
    let mut clean_sig = sig.clone();
    for arg in &mut clean_sig.inputs {
        if let FnArg::Typed(pat_type) = arg {
            pat_type.attrs.retain(|a| !is_secctx_attr(a));
        }
    }

    Ok(MethodModel {
        name,
        kind,
        open,
        idempotency,
        params,
        output_type,
        error_type,
        attrs,
        sig: clean_sig,
        optional,
    })
}

fn has_attr(attrs: &[syn::Attribute], name: &str) -> bool {
    attrs.iter().any(|a| a.path().is_ident(name))
}

fn is_macro_attr(attr: &syn::Attribute) -> bool {
    attr.path().is_ident("streaming") || attr.path().is_ident("idempotency") || is_secctx_attr(attr)
}

/// Read `#[idempotency(...)]`; a method without it is a `NonIdempotentWrite`.
pub fn parse_idempotency(attrs: &[syn::Attribute]) -> syn::Result<Idempotency> {
    let mut declared = attrs.iter().filter(|a| a.path().is_ident("idempotency"));
    if let Some(attr) = declared.next() {
        // Retry eligibility is derived from this value, so a contradiction
        // must not be settled by order.
        if let Some(second) = declared.next() {
            return Err(syn::Error::new_spanned(
                second,
                "duplicate `#[idempotency(...)]` attribute",
            ));
        }

        let Meta::List(meta_list) = &attr.meta else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected #[idempotency(SafeRead)], #[idempotency(IdempotentWrite)], or #[idempotency(NonIdempotentWrite)]",
            ));
        };

        let variant: syn::Ident = syn::parse2(meta_list.tokens.clone())?;
        return match variant.to_string().as_str() {
            "SafeRead" => Ok(Idempotency::SafeRead),
            "IdempotentWrite" => Ok(Idempotency::IdempotentWrite),
            "NonIdempotentWrite" => Ok(Idempotency::NonIdempotentWrite),
            other => Err(syn::Error::new(
                variant.span(),
                format!(
                    "unknown idempotency variant `{other}`; expected SafeRead, IdempotentWrite, or NonIdempotentWrite"
                ),
            )),
        };
    }

    Ok(Idempotency::NonIdempotentWrite)
}

fn parse_params(
    inputs: &syn::punctuated::Punctuated<FnArg, syn::Token![,]>,
) -> syn::Result<Vec<ParamModel>> {
    let mut params = Vec::new();

    for arg in inputs {
        let FnArg::Typed(pat_type) = arg else {
            continue;
        };

        let Pat::Ident(pat_ident) = pat_type.pat.as_ref() else {
            return Err(syn::Error::new_spanned(
                &pat_type.pat,
                "expected a simple identifier pattern for method parameter",
            ));
        };

        let role = determine_param_role(&pat_type.ty, &pat_type.attrs);

        params.push(ParamModel {
            name: pat_ident.ident.clone(),
            ty: (*pat_type.ty).clone(),
            role,
        });
    }

    Ok(params)
}

/// Classify a parameter:
///
/// - explicit `#[secctx]` / `#[security_context]` attribute wins (future-proof);
/// - otherwise a security-context type — the tenant [`SecurityContext`] **or**
///   the platform [`PlatformSecurityContext`], in value or reference form — is
///   the plane marker and is kept off the wire.
///
/// This delegates to [`crate::projection::is_security_context_type`] so the IR
/// (and therefore protogen's request-message field selection) agrees exactly
/// with the projection layer on which parameters are off-wire. Matching only the
/// bare `SecurityContext` ident here previously let a `PlatformSecurityContext`
/// leak into the generated `.proto` request as a `Wire` field.
fn determine_param_role(ty: &Type, attrs: &[syn::Attribute]) -> ParamRole {
    if attrs.iter().any(is_secctx_attr) {
        return ParamRole::SecurityContext;
    }
    if crate::projection::is_security_context_type(ty) {
        return ParamRole::SecurityContext;
    }
    ParamRole::Wire
}

fn parse_return_type(
    ret: &ReturnType,
    method_span: proc_macro2::Span,
) -> syn::Result<(syn::Type, syn::Type)> {
    let ReturnType::Type(_, ty) = ret else {
        return Err(syn::Error::new(
            method_span,
            "contract methods must return `Result<T, E>`",
        ));
    };

    extract_result_types(ty)
}

fn extract_result_types(ty: &Type) -> syn::Result<(syn::Type, syn::Type)> {
    let Type::Path(type_path) = ty else {
        return Err(syn::Error::new_spanned(
            ty,
            "expected `Result<T, E>` return type",
        ));
    };

    let last_seg = type_path
        .path
        .segments
        .last()
        .ok_or_else(|| syn::Error::new_spanned(ty, "expected `Result<T, E>` return type"))?;

    if last_seg.ident != "Result" {
        return Err(syn::Error::new_spanned(
            ty,
            "expected `Result<T, E>` return type",
        ));
    }

    let syn::PathArguments::AngleBracketed(args) = &last_seg.arguments else {
        return Err(syn::Error::new_spanned(
            ty,
            "expected `Result<T, E>` with generic arguments",
        ));
    };

    let mut iter = args.args.iter();

    let ok_arg = iter
        .next()
        .ok_or_else(|| syn::Error::new_spanned(ty, "Result must have two type arguments"))?;
    let err_arg = iter
        .next()
        .ok_or_else(|| syn::Error::new_spanned(ty, "Result must have two type arguments"))?;

    let syn::GenericArgument::Type(ok_type) = ok_arg else {
        return Err(syn::Error::new_spanned(ok_arg, "expected a type argument"));
    };
    let syn::GenericArgument::Type(err_type) = err_arg else {
        return Err(syn::Error::new_spanned(err_arg, "expected a type argument"));
    };

    Ok((ok_type.clone(), err_type.clone()))
}
