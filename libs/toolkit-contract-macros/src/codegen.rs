use heck::{ToShoutySnakeCase, ToSnakeCase};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::visit::{self, Visit};

use crate::model::{
    ContractKind, ContractModel, Idempotency, MethodKind, MethodModel, ParamRole, StreamOpen,
};
use crate::support::contract_support_path;

/// Expands a parsed `#[contract]` trait into the cleaned trait, its descriptor and IR registration tokens.
pub fn generate(model: &ContractModel) -> TokenStream {
    let support = contract_support_path();
    let trait_def = generate_trait(model);
    let descriptor = generate_descriptor(model, &support);
    let ir_fn = generate_ir_function(model, &support);
    let contract_impl = generate_contract_impl(model, &support);
    let lazy_client = generate_lazy_client(model, &support);

    quote! {
        #trait_def
        #descriptor
        #ir_fn
        #contract_impl
        #lazy_client
    }
}

/// Whether an adapter that implements nothing but the contract can forward
/// every call through `&dyn Trait`. A contract that fails this compiles as
/// before; it has no lazy client, so binding it is refused.
fn has_lazy_client(model: &ContractModel) -> bool {
    let plain_supertraits = model.supertraits.iter().all(|bound| match bound {
        syn::TypeParamBound::Lifetime(_) => true,
        syn::TypeParamBound::Trait(t) => is_marker(&t.path),
        _ => false,
    });
    plain_supertraits && model.methods.iter().all(is_forwardable)
}

/// `Send` or `Sync` of the standard library, and not `other::Send`.
fn is_marker(path: &syn::Path) -> bool {
    let path = quote!(#path).to_string().replace(' ', "");
    let name = ["std::marker::", "core::marker::"]
        .iter()
        .find_map(|module| path.trim_start_matches("::").strip_prefix(module))
        .unwrap_or(&path);
    name == "Send" || name == "Sync"
}

/// See [`has_lazy_client`]. A lifetime hidden in a type of the author, as in
/// `Result<Name, E>` for `Name<'_>`, cannot be seen here.
fn is_forwardable(method: &MethodModel) -> bool {
    let sig = &method.sig;
    let Some(receiver) = sig.receiver().filter(|r| is_shared_ref(r)) else {
        return false;
    };
    let param_attrs = sig.inputs.iter().filter_map(|arg| match arg {
        syn::FnArg::Typed(param) => Some(&param.attrs),
        syn::FnArg::Receiver(_) => None,
    });
    // A method or parameter that may be absent: its types may not exist in this
    // build either, and a bound cannot carry the `cfg`.
    let mut attrs = method.attrs.iter().chain(param_attrs.flatten());
    if sig.generics.where_clause.is_some() || attrs.any(|a| may_remove(&a.meta)) {
        return false;
    }

    // Each call borrows a provider that is dropped when the call returns.
    let borrowed = provider_lifetimes(receiver, method);
    if borrowed.iter().any(|l| l.ident == "static")
        || !method.params.iter().all(|p| can_pass(&p.ty, &borrowed))
    {
        return false;
    }
    // The bounds of the client are outside the method, where its lifetimes are
    // not declared. They name the error and the item of an immediate stream.
    let declared: Vec<_> = sig
        .generics
        .lifetimes()
        .map(|p| p.lifetime.clone())
        .collect();
    let item_in_bounds =
        method.kind == MethodKind::ServerStreaming && method.open == StreamOpen::Immediate;
    let in_result = if item_in_bounds { &declared } else { &borrowed };
    !Lifetimes::of(&method.error_type).mentions(&declared)
        && !Lifetimes::of(&method.output_type).mentions(in_result)
}

/// `cfg`, or a `cfg_attr` that can turn into one. Any other `cfg_attr`, such as
/// `cfg_attr(docsrs, doc(cfg(..)))`, keeps the item.
fn may_remove(meta: &syn::Meta) -> bool {
    if !meta.path().is_ident("cfg_attr") {
        return meta.path().is_ident("cfg");
    }
    let syn::Meta::List(list) = meta else {
        return true;
    };
    let added = list.parse_args_with(|input: syn::parse::ParseStream<'_>| {
        // The condition need not be a `Meta`: it can be `true`.
        while !input.peek(syn::Token![,]) {
            input.parse::<proc_macro2::TokenTree>()?;
        }
        input.parse::<syn::Token![,]>()?;
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated(input)
    });
    added.map_or(true, |attrs| attrs.iter().any(may_remove))
}

/// The named lifetimes a value borrowed from the provider can have: the
/// receiver's, and those it outlives. `<'a: 'b, 'b>` declares that `'a` outlives
/// `'b`, and a parameter of type `&'b &'a str` implies it.
fn provider_lifetimes(receiver: &syn::Receiver, method: &MethodModel) -> Vec<syn::Lifetime> {
    let mut found = Lifetimes::default();
    found.visit_receiver(receiver);
    let mut borrowed = found.named;

    let mut params = Lifetimes::default();
    for param in &method.params {
        params.visit_type(&param.ty);
    }
    let mut outlives = params.outlives;
    for param in method.sig.generics.lifetimes() {
        let bounds = param.bounds.iter().cloned();
        outlives.extend(bounds.map(|shorter| (param.lifetime.clone(), shorter)));
    }

    let mut next = 0;
    while let Some(lifetime) = borrowed.get(next).cloned() {
        next += 1;
        for (_, shorter) in outlives.iter().filter(|(longer, _)| *longer == lifetime) {
            if !borrowed.contains(shorter) {
                borrowed.push(shorter.clone());
            }
        }
    }
    borrowed
}

/// Whether an argument of type `ty` can be passed on with each of `lifetimes`
/// shortened to the borrow of the provider. The call reborrows an argument that
/// is itself a `&'a mut T`; any other has to be covariant in them.
fn can_pass(ty: &syn::Type, lifetimes: &[syn::Lifetime]) -> bool {
    match ty {
        syn::Type::Reference(r) if r.mutability.is_some() => {
            !Lifetimes::of(&r.elem).names(lifetimes)
        }
        _ => can_shrink(ty, lifetimes),
    }
}

/// Whether `ty` is known to be covariant in each of `lifetimes`. `&'a str` is;
/// `&mut Vec<&'a str>` is not. The variance of a type of the author cannot be
/// seen here, so it counts as not. So does a `&'a mut T` inside another type:
/// for a trait object `T`, `'a` is also its unwritten bound, which is invariant.
fn can_shrink(ty: &syn::Type, lifetimes: &[syn::Lifetime]) -> bool {
    let absent = |ty: &syn::Type| !Lifetimes::of(ty).names(lifetimes);
    if absent(ty) {
        return true;
    }
    match ty {
        syn::Type::Reference(r) => r.mutability.is_none() && can_shrink(&r.elem, lifetimes),
        syn::Type::Slice(t) => can_shrink(&t.elem, lifetimes),
        syn::Type::Array(t) => can_shrink(&t.elem, lifetimes),
        syn::Type::Paren(t) => can_shrink(&t.elem, lifetimes),
        syn::Type::Group(t) => can_shrink(&t.elem, lifetimes),
        syn::Type::Tuple(t) => t.elems.iter().all(|t| can_shrink(t, lifetimes)),
        syn::Type::Path(t) if t.qself.is_none() => {
            let Some(segment) = t.path.segments.last() else {
                return false;
            };
            let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
                return false;
            };
            let is_cow = segment.ident == "Cow";
            let is_container = ["Option", "Vec", "Box", "Arc"]
                .iter()
                .any(|name| segment.ident == name);
            args.args.iter().all(|arg| match arg {
                syn::GenericArgument::Lifetime(_) => is_cow,
                // `Cow` is invariant in its type.
                syn::GenericArgument::Type(t) if is_cow => absent(t),
                syn::GenericArgument::Type(t) => is_container && can_shrink(t, lifetimes),
                _ => false,
            })
        }
        _ => false,
    }
}

/// The lifetimes in a type.
#[derive(Default)]
struct Lifetimes {
    named: Vec<syn::Lifetime>,
    /// One is `'_` or left out. In the result of a `&self` method it is the
    /// receiver's.
    elided: bool,
    /// Inside `fn(..)` or `Fn(..)`, where an elided one is that function's own.
    in_fn: bool,
    /// `('a, 'b)` for `&'b T` with `'a` in `T`, which is valid only if `'a`
    /// outlives `'b`.
    outlives: Vec<(syn::Lifetime, syn::Lifetime)>,
}

impl Lifetimes {
    fn of(ty: &syn::Type) -> Self {
        let mut found = Self::default();
        found.visit_type(ty);
        found
    }

    /// Whether the type has an elided lifetime or one of `lifetimes`.
    fn mentions(&self, lifetimes: &[syn::Lifetime]) -> bool {
        self.elided || self.names(lifetimes)
    }

    fn names(&self, lifetimes: &[syn::Lifetime]) -> bool {
        self.named.iter().any(|l| lifetimes.contains(l))
    }

    fn elide(&mut self) {
        self.elided |= !self.in_fn;
    }

    fn within_fn(&mut self, visit: impl FnOnce(&mut Self)) {
        let outer = std::mem::replace(&mut self.in_fn, true);
        visit(self);
        self.in_fn = outer;
    }
}

impl<'ast> Visit<'ast> for Lifetimes {
    fn visit_lifetime(&mut self, lifetime: &'ast syn::Lifetime) {
        if lifetime.ident == "_" {
            self.elide();
        } else {
            self.named.push(lifetime.clone());
        }
    }

    fn visit_type_reference(&mut self, reference: &'ast syn::TypeReference) {
        if reference.lifetime.is_none() {
            self.elide();
        }
        let first = self.named.len();
        visit::visit_type_reference(self, reference);
        if let Some(shorter) = &reference.lifetime {
            let inner = self.named[first..].iter().cloned();
            self.outlives
                .extend(inner.map(|longer| (longer, shorter.clone())));
        }
    }

    fn visit_path_segment(&mut self, segment: &'ast syn::PathSegment) {
        // `Cow<str>`: the one common type known to hide a lifetime.
        if segment.ident == "Cow"
            && let syn::PathArguments::AngleBracketed(args) = &segment.arguments
            && !matches!(args.args.first(), Some(syn::GenericArgument::Lifetime(_)))
        {
            self.elide();
        }
        visit::visit_path_segment(self, segment);
    }

    fn visit_type_fn_ptr(&mut self, function: &'ast syn::TypeFnPtr) {
        self.within_fn(|v| visit::visit_type_fn_ptr(v, function));
    }

    fn visit_parenthesized_generic_arguments(
        &mut self,
        function: &'ast syn::ParenthesizedGenericArguments,
    ) {
        self.within_fn(|v| visit::visit_parenthesized_generic_arguments(v, function));
    }
}

/// `&self` or `&'a self`, and not `&mut self` or `self: Type`.
fn is_shared_ref(receiver: &syn::Receiver) -> bool {
    let mut tokens = quote!(#receiver).into_iter().map(|t| t.to_string());
    tokens.next().as_deref() == Some("&") && tokens.all(|t| t != "mut")
}

/// The lazy client of the contract: a private adapter, generic over a
/// `LazyResolver`, that asks for the provider on each call and forwards to it.
///
/// It lives in an anonymous `const`, so the SDK gets no new name, and names
/// only the contract support crate, so the SDK needs no runtime dependency.
/// Converting the resolver's error into each method's error type is a bound on
/// the impls, not on the trait: a contract whose errors cannot convert still
/// compiles and has no lazy client for that resolver.
fn generate_lazy_client(model: &ContractModel, support: &TokenStream) -> TokenStream {
    if !has_lazy_client(model) {
        return TokenStream::new();
    }
    let name = &model.trait_name;
    let resolver = quote!(#support::contract::LazyResolver<dyn #name>);
    let resolver_error = quote!(<__R as #resolver>::Error);
    // Hygienic: a parameter of the contract with this name is another variable.
    let provider = syn::Ident::new("__provider", proc_macro2::Span::mixed_site());

    let mut bounds: Vec<TokenStream> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut methods: Vec<TokenStream> = Vec::with_capacity(model.methods.len());
    for method in &model.methods {
        let sig = trait_method_sig(method);
        let m = &method.name;
        let args = method.params.iter().map(|p| &p.name);
        let error = &method.error_type;
        // Through the trait, not method syntax on the `Arc`: a contract method
        // named like an `Arc` method still reaches the provider.
        let call = quote!(<dyn #name as #name>::#m(&*#provider, #(#args),*));

        let mut method_bounds = vec![quote!(#error: ::std::convert::From<#resolver_error>)];
        let body = if sig.asyncness.is_some() {
            quote! {
                let #provider = <__R as #resolver>::resolve_async(&self.0).await?;
                <__R as #resolver>::call(&self.0, #call).await
            }
        } else if method.kind == MethodKind::ServerStreaming {
            let stream = boxed_stream_type(method);
            let error_stream = quote!(#support::contract::LazyErrorStream<#stream, #error>);
            method_bounds.push(quote!(__R: #error_stream));
            quote! {
                match <__R as #resolver>::resolve(&self.0) {
                    ::std::result::Result::Ok(#provider) => #call,
                    ::std::result::Result::Err(__err) => {
                        <__R as #error_stream>::error_stream(::std::convert::From::from(__err))
                    }
                }
            }
        } else {
            quote! {
                let #provider = <__R as #resolver>::resolve(&self.0)?;
                #call
            }
        };
        for bound in method_bounds {
            if seen.insert(bound.to_string()) {
                bounds.push(bound);
            }
        }
        methods.push(quote!(#sig { #body }));
    }

    quote! {
        #[allow(deprecated)]
        const _: () = {
            struct __LazyClient<__R>(__R);

            #[::async_trait::async_trait]
            impl<__R> #name for __LazyClient<__R>
            where
                __R: #resolver,
                #(#bounds,)*
            {
                #(#methods)*
            }

            impl<__R> #support::contract::LazyContract<__R> for dyn #name
            where
                __R: #resolver,
                #(#bounds,)*
            {
                fn lazy(resolver: __R) -> ::std::sync::Arc<Self> {
                    ::std::sync::Arc::new(__LazyClient(resolver))
                }
            }
        };
    }
}

/// The boxed stream of a server-streaming method: the whole return type of an
/// immediate open, the `Ok` type of an awaited one.
fn boxed_stream_type(method: &MethodModel) -> syn::Type {
    let output = &method.output_type;
    let error = &method.error_type;
    syn::parse_quote! {
        ::std::pin::Pin<Box<
            dyn ::futures_core::Stream<Item = Result<#output, #error>> + Send + 'static
        >>
    }
}

fn generate_trait(model: &ContractModel) -> TokenStream {
    let vis = &model.vis;
    let name = &model.trait_name;
    let supertraits = if model.supertraits.is_empty() {
        quote!()
    } else {
        let bounds = &model.supertraits;
        quote!(: #bounds)
    };
    let attrs = &model.attrs;
    let methods: Vec<TokenStream> = model.methods.iter().map(generate_trait_method).collect();

    quote! {
        #(#attrs)*
        #[::async_trait::async_trait]
        #vis trait #name #supertraits {
            #(#methods)*
        }
    }
}

fn generate_trait_method(method: &MethodModel) -> TokenStream {
    let attrs = &method.attrs;
    let sig = trait_method_sig(method);

    quote! {
        #(#attrs)*
        #sig;
    }
}

/// The method signature as emitted on the trait, with streams boxed.
fn trait_method_sig(method: &MethodModel) -> syn::Signature {
    let mut sig = method.sig.clone();

    match method.kind {
        MethodKind::Unary => {}
        MethodKind::ServerStreaming => {
            let error = &method.error_type;
            let stream = boxed_stream_type(method);

            match method.open {
                // Historical shape: the stream is handed back synchronously.
                // `sig.asyncness` is already `None` here — `Immediate` on a
                // streaming method *means* the author wrote a plain `fn`.
                StreamOpen::Immediate => {
                    sig.output = syn::parse_quote!(-> #stream);
                }
                // Fallible open: `async` is *retained* and the stream is
                // wrapped in the method's own `Result`, so the open can fail
                // before any item exists. The declared `E` serves both the
                // open failure and the per-item failure.
                StreamOpen::Awaited => {
                    sig.output = syn::parse_quote! {
                        -> ::std::result::Result<#stream, #error>
                    };
                }
            }
        }
    }
    sig
}

fn generate_descriptor(model: &ContractModel, support: &TokenStream) -> TokenStream {
    let trait_name = &model.trait_name;
    let trait_name_str = trait_name.to_string();
    let descriptor_name = format_ident!("{}_DESCRIPTOR", trait_name_str.to_shouty_snake_case());
    let gear = &model.gear;
    let version = &model.version;
    let vis = &model.vis;

    let method_descriptors: Vec<TokenStream> = model
        .methods
        .iter()
        .map(|m| {
            let name_str = m.name.to_string();
            let kind = method_kind_tokens(m.kind, support);
            let idempotency = idempotency_tokens(m.idempotency, support);
            let input_type_str = m
                .params
                .last()
                .map(|p| type_name_str(&p.ty))
                .unwrap_or_default();
            let output_type_str = type_name_str(&m.output_type);

            quote! {
                #support::descriptor::MethodDescriptor {
                    name: #name_str,
                    kind: #kind,
                    idempotency: #idempotency,
                    input_type: #input_type_str,
                    output_type: #output_type_str,
                }
            }
        })
        .collect();

    let kind = contract_kind_tokens(model.kind, support);
    let trait_doc = format!("Static descriptor for [`{trait_name_str}`].");
    quote! {
        #[doc = #trait_doc]
        #vis static #descriptor_name: #support::descriptor::ContractDescriptor =
            #support::descriptor::ContractDescriptor {
                gear: #gear,
                contract: #trait_name_str,
                service: #trait_name_str,
                version: #version,
                kind: #kind,
                methods: &[
                    #(#method_descriptors),*
                ],
            };
    }
}

fn contract_kind_tokens(kind: ContractKind, support: &TokenStream) -> TokenStream {
    match kind {
        ContractKind::Api => quote!(#support::descriptor::ContractKind::Api),
        ContractKind::Embedded => quote!(#support::descriptor::ContractKind::Embedded),
        ContractKind::Backend => quote!(#support::descriptor::ContractKind::Backend),
        ContractKind::Extension => quote!(#support::descriptor::ContractKind::Extension),
    }
}

fn generate_ir_function(model: &ContractModel, support: &TokenStream) -> TokenStream {
    let trait_name = &model.trait_name;
    let trait_name_str = trait_name.to_string();
    let fn_name = format_ident!("{}_ir", trait_name_str.to_snake_case());
    let gear = &model.gear;
    let version = &model.version;
    let vis = &model.vis;
    let method_irs: Vec<TokenStream> = model
        .methods
        .iter()
        .map(|m| generate_method_ir(m, support))
        .collect();

    let fn_doc = format!("Build the Contract IR for [`{trait_name_str}`].");
    quote! {
        #[doc = #fn_doc]
        #[must_use]
        #vis fn #fn_name() -> #support::ir::contract::ContractIr {
            #support::ir::contract::ContractIr {
                name: #trait_name_str.to_owned(),
                gear: #gear.to_owned(),
                version: #version.to_owned(),
                methods: vec![
                    #(#method_irs),*
                ],
            }
        }
    }
}

fn generate_method_ir(method: &MethodModel, support: &TokenStream) -> TokenStream {
    let name_str = method.name.to_string();
    let kind = method_kind_tokens(method.kind, support);
    let idempotency = idempotency_tokens(method.idempotency, support);

    let fields: Vec<TokenStream> = method
        .params
        .iter()
        .map(|p| {
            let p_name = p.name.to_string();
            let ty_ref = type_to_typeref(&p.ty, support);
            let is_optional = is_option_type(&p.ty);
            let role = param_role_tokens(p.role, support);
            quote! {
                #support::ir::contract::FieldIr {
                    name: #p_name.to_owned(),
                    ty: #ty_ref,
                    optional: #is_optional,
                    role: #role,
                }
            }
        })
        .collect();

    let output_ref = type_to_typeref(&method.output_type, support);
    let error_ref = type_to_typeref(&method.error_type, support);
    let optional = method.optional;

    quote! {
        #support::ir::contract::MethodIr {
            name: #name_str.to_owned(),
            kind: #kind,
            input: #support::ir::contract::InputShape {
                fields: vec![
                    #(#fields),*
                ],
            },
            output: #output_ref,
            error: Some(#error_ref),
            idempotency: #idempotency,
            optional: #optional,
        }
    }
}

fn generate_contract_impl(model: &ContractModel, support: &TokenStream) -> TokenStream {
    let trait_name = &model.trait_name;
    let trait_name_str = trait_name.to_string();
    let descriptor_name = format_ident!("{}_DESCRIPTOR", trait_name_str.to_shouty_snake_case());
    let fn_name = format_ident!("{}_ir", trait_name_str.to_snake_case());
    let version = &model.version;

    quote! {
        impl #support::contract::Contract for dyn #trait_name {
            fn descriptor() -> &'static #support::descriptor::ContractDescriptor {
                &#descriptor_name
            }

            fn contract_ir() -> #support::ir::contract::ContractIr {
                #fn_name()
            }
        }

        impl #support::contract::ContractVersion for dyn #trait_name {
            const VERSION: &'static str = #version;
        }
    }
}

fn method_kind_tokens(kind: MethodKind, support: &TokenStream) -> TokenStream {
    match kind {
        MethodKind::Unary => quote!(#support::ir::contract::MethodKind::Unary),
        MethodKind::ServerStreaming => quote!(#support::ir::contract::MethodKind::ServerStreaming),
    }
}

fn param_role_tokens(role: ParamRole, support: &TokenStream) -> TokenStream {
    match role {
        ParamRole::Wire => quote!(#support::ir::contract::FieldRole::Wire),
        ParamRole::SecurityContext => {
            quote!(#support::ir::contract::FieldRole::SecurityContext)
        }
    }
}

fn idempotency_tokens(idempotency: Idempotency, support: &TokenStream) -> TokenStream {
    match idempotency {
        Idempotency::SafeRead => quote!(#support::ir::contract::Idempotency::SafeRead),
        Idempotency::IdempotentWrite => {
            quote!(#support::ir::contract::Idempotency::IdempotentWrite)
        }
        Idempotency::NonIdempotentWrite => {
            quote!(#support::ir::contract::Idempotency::NonIdempotentWrite)
        }
    }
}

fn type_to_typeref(ty: &syn::Type, support: &TokenStream) -> TokenStream {
    if let syn::Type::Path(type_path) = ty
        && let Some(last_seg) = type_path.path.segments.last()
    {
        let ident_str = last_seg.ident.to_string();
        match ident_str.as_str() {
            "String" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::String));
            }
            "i32" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::I32));
            }
            "i64" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::I64));
            }
            "u64" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::U64));
            }
            "f64" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::F64));
            }
            "bool" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::Bool));
            }
            "Uuid" => {
                return quote!(#support::ir::contract::TypeRef::Primitive(#support::ir::contract::PrimitiveType::Uuid));
            }
            "Option" => {
                if let Some(inner) = extract_single_generic_arg(last_seg) {
                    let inner_ref = type_to_typeref(inner, support);
                    return quote!(#support::ir::contract::TypeRef::Optional(Box::new(#inner_ref)));
                }
            }
            "Vec" => {
                if let Some(inner) = extract_single_generic_arg(last_seg) {
                    let inner_ref = type_to_typeref(inner, support);
                    return quote!(#support::ir::contract::TypeRef::List(Box::new(#inner_ref)));
                }
            }
            other => {
                let name = (*other).to_owned();
                return quote!(#support::ir::contract::TypeRef::Named(#name.to_owned()));
            }
        }
    }

    let name = quote!(#ty).to_string();
    quote!(#support::ir::contract::TypeRef::Named(#name.to_owned()))
}

fn extract_single_generic_arg(seg: &syn::PathSegment) -> Option<&syn::Type> {
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    let first = args.args.first()?;
    let syn::GenericArgument::Type(ty) = first else {
        return None;
    };
    Some(ty)
}

fn is_option_type(ty: &syn::Type) -> bool {
    if let syn::Type::Path(type_path) = ty
        && let Some(last_seg) = type_path.path.segments.last()
    {
        return last_seg.ident == "Option";
    }
    false
}

fn type_name_str(ty: &syn::Type) -> String {
    if let syn::Type::Path(type_path) = ty
        && let Some(last_seg) = type_path.path.segments.last()
    {
        return last_seg.ident.to_string();
    }
    quote!(#ty).to_string()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod lazy_client_tests {
    use super::generate;
    use crate::parse::{ContractAttr, parse_trait};

    /// The expansion without whitespace. Parsing it proves it is valid Rust.
    fn expand(item: &str) -> String {
        let attr: ContractAttr = syn::parse_str(r#"gear = "billing", version = "v1""#).unwrap();
        let item: syn::ItemTrait = syn::parse_str(item).unwrap();
        let out = generate(&parse_trait(attr, &item).unwrap());
        syn::parse2::<syn::File>(out.clone()).expect("valid Rust");
        out.to_string().split_whitespace().collect()
    }

    const PAYMENTS: &str = r"
        pub trait PaymentApi: Send + Sync {
            async fn charge(&self, ctx: SecurityContext, req: Req) -> Result<Resp, CanonicalError>;
            async fn refund(&self, id: String) -> Result<(), RefundError>;
            fn currency(&self) -> Result<String, CanonicalError>;
            #[streaming]
            fn list(&self, filter: Filter) -> Result<Item, CanonicalError>;
            #[streaming(open = fallible)]
            async fn tail(&self, filter: Filter) -> Result<Item, CanonicalError>;
        }
    ";

    #[test]
    fn a_contract_gets_a_private_lazy_client() {
        let out = expand(PAYMENTS);
        assert!(
            out.contains("const_:()={struct__LazyClient<__R>(__R);"),
            "{out}"
        );
        assert!(
            out.contains("::contract::LazyContract<__R>fordynPaymentApi"),
            "{out}"
        );
        assert!(!out.contains("toolkit::binding"), "no runtime name: {out}");
    }

    /// One `From` bound per distinct error type, on each of the two impls.
    #[test]
    fn each_error_type_converts_from_the_resolver_error() {
        let out = expand(PAYMENTS);
        for error in ["CanonicalError", "RefundError"] {
            let bound = format!("{error}:::std::convert::From<<__Ras");
            assert_eq!(out.matches(&bound).count(), 2, "{error}: {out}");
        }
    }

    /// Only `async` methods take the path that may wait, and every method
    /// calls the provider once.
    #[test]
    fn async_methods_may_wait_and_sync_ones_do_not() {
        let out = expand(PAYMENTS);
        assert_eq!(
            out.matches("::resolve_async(&self.0).await?").count(),
            3,
            "{out}"
        );
        // And only they run through the resolver, which may let them wait.
        assert_eq!(out.matches("::call(&self.0,<dyn").count(), 3, "{out}");
        assert_eq!(out.matches("::resolve(&self.0)").count(), 2, "{out}");
        assert_eq!(out.matches("(&*__provider,").count(), 5, "{out}");
        assert!(
            out.contains("::error_stream(::std::convert::From::from(__err))"),
            "{out}"
        );
    }

    #[test]
    fn a_contract_the_adapter_cannot_forward_has_no_lazy_client() {
        for item in [
            "trait FooApi: Send + Sync + Debug { async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync + other::Send { async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync + other::std::marker::Sync { async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync<u8> { async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a(self: Arc<Self>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a(&mut self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a(&self) -> Result<(), E> where Self: Sized; }",
            "trait FooApi: Send + Sync { #[cfg(unix)] async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { #[cfg_attr(x, cfg(y))] fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { #[cfg_attr(x, cfg_attr(y, cfg(z)))] fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a(&self, #[cfg(x)] n: u8) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&self, s: &'a str) -> Result<(), E<'a>>; }",
            "trait FooApi: Send + Sync { fn a(&self) -> Result<(), Box<dyn Error + '_>>; }",
            "trait FooApi: Send + Sync { fn a(&self) -> Result<Vec<&str>, E>; }",
            "trait FooApi: Send + Sync { fn a(&self) -> Result<Cow<str>, E>; }",
            "trait FooApi: Send + Sync { async fn a<'a>(&'a self) -> Result<T<'a>, E>; }",
            "trait FooApi: Send + Sync { fn a<'a: 'b, 'b: 'c, 'c>(&'a self) -> Result<&'c str, E>; }",
            "trait FooApi: Send + Sync { fn a(&'static self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { #[streaming] fn a<'a>(&self, s: &'a str) -> Result<&'a str, E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: &mut Vec<&'a str>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a<'a>(&'a self, o: &mut Vec<&'a str>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: &Cell<&'a str>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: &mut dyn FnMut(&'a str)) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, f: fn(&'a str)) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, r: Req<'a>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, c: Cow<'a, [&'a str]>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a: 'b, 'b>(&'a self, o: &mut Vec<&'b str>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a, 'b>(&'a self, k: &'b &'a str) -> Result<&'b str, E>; }",
            "trait FooApi: Send + Sync { async fn a<'a, 'b>(&'a self, k: &'b &'a str) -> Result<&'b str, E>; }",
            "trait FooApi: Send + Sync { fn a<'a, 'b: 'c, 'c>(&'a self, k: &'b [&'a str]) -> Result<&'c str, E>; }",
            "trait FooApi: Send + Sync { fn a<'a, 'b>(&'a self, k: &'b &'a str, o: &mut Vec<&'b str>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, k: &'static &'a str) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: Option<&'a mut dyn W>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: (&'a mut dyn W, u8)) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a, 'b>(&'a self, o: &'b [&'a mut dyn W]) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a<'a>(&'a self, o: Option<&'a mut (dyn W + Send)>) -> Result<(), E>; }",
        ] {
            let out = expand(item);
            assert!(!out.contains("LazyClient"), "{item}: {out}");
            assert!(out.contains("traitFooApi"), "{item}: {out}");
        }
        for item in [
            "trait FooApi: Send + Sync + 'static { async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: std::marker::Send + ::core::marker::Sync { async fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a<'a>(&'a self, s: &'a str) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&self, s: &'a str) -> Result<&'a str, E>; }",
            "trait FooApi: Send + Sync { fn a<'a: 'b, 'b>(&'b self, s: &'a str) -> Result<&'a str, E>; }",
            "trait FooApi: Send + Sync { fn a(&self) -> Result<Cow<'static, str>, E<'static>>; }",
            "trait FooApi: Send + Sync { fn a(&self) -> Result<Box<dyn Fn(&str) -> &str>, E>; }",
            "trait FooApi: Send + Sync { fn a(&self) -> Result<for<'x> fn(&'x str) -> &'x str, E>; }",
            "trait FooApi: Send + Sync { #[streaming(open = fallible)] async fn a<'a>(&self, s: &'a str) -> Result<&'a str, E>; }",
            "trait FooApi: Send + Sync { #[cfg_attr(docsrs, doc(cfg(feature = \"x\")))] fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { #[cfg_attr(true, doc = \"x\", must_use)] fn a(&self) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: &'a mut Vec<String>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, o: &'a mut dyn W) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&self, o: Option<&'a mut dyn W>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { async fn a<'a>(&'a self, k: &[&'a str], n: Option<(&'a str, u8)>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&'a self, c: Cow<'a, str>, v: std::vec::Vec<Box<&'a str>>) -> Result<(), E>; }",
            "trait FooApi: Send + Sync { fn a<'a, 'b>(&'b self, k: &'b &'a str) -> Result<&'a str, E>; }",
            "trait FooApi: Send + Sync { fn a<'a>(&self, o: &mut Vec<&'a str>, r: Req<'a>) -> Result<&'a str, E>; }",
            "trait FooApi: Send + Sync { async fn a<'s, 'a>(&'s self, o: &mut Vec<&'a str>) -> Result<&'a str, E>; }",
        ] {
            assert!(expand(item).contains("LazyClient"), "{item}");
        }
    }
}
