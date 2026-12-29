//! `#[derive(Projection)]`: a consumer's struct as a typed `$select`.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error, Fields, Path, Result};

/// Expands `#[derive(Projection)]` into an impl of `toolkit_odata::Projection`.
pub fn expand_derive_projection(input: &DeriveInput) -> Result<TokenStream> {
    let name = &input.ident;
    let source = source(input)?;
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &input.generics,
            "Projection cannot be derived for a generic struct",
        ));
    }
    let named = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) if !fields.named.is_empty() => &fields.named,
            _ => {
                return Err(Error::new_spanned(
                    name,
                    "Projection needs at least one named field: an empty $select is invalid",
                ));
            }
        },
        _ => {
            return Err(Error::new_spanned(
                name,
                "Projection can only be derived for a struct",
            ));
        }
    };

    let idents: Vec<_> = named.iter().filter_map(|f| f.ident.as_ref()).collect();
    // A descriptor call has the span of the field name, and its result the span
    // of the field type, so an unknown name and another type are reported there.
    let read = named.iter().map(|field| {
        let (ident, ty) = (&field.ident, &field.ty);
        let value = quote_spanned! { ident.span() => <#source>::#ident().read(row) };
        quote_spanned! { ty.span() => { let value: #ty = #value; value } }
    });

    Ok(quote! {
        #[automatically_derived]
        impl ::toolkit_odata::Projection for #name {
            type Fields = #source;

            const SELECT: &'static [&'static str] = &[#(<#source>::#idents().path()),*];

            fn project(row: &<#source as ::toolkit_odata::SelectableFields>::Row) -> Self {
                Self { #(#idents: #read),* }
            }

            fn decode(
                item: &::toolkit_odata::projection::PartialItem,
            ) -> ::core::result::Result<Self, ::toolkit_odata::ProjectionError> {
                ::core::result::Result::Ok(Self {
                    #(#idents: <#source>::#idents().decode(item)?),*
                })
            }
        }
    })
}

/// The path in `#[projection(of = path)]`.
fn source(input: &DeriveInput) -> Result<Path> {
    let mut source = None;
    for attr in &input.attrs {
        if !attr.path().is_ident("projection") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("of") || source.is_some() {
                return Err(meta.error("expected one `of = <selectable fields>`"));
            }
            source = Some(meta.value()?.parse()?);
            Ok(())
        })?;
    }
    source.ok_or_else(|| {
        Error::new_spanned(
            &input.ident,
            "Projection needs `#[projection(of = <selectable fields>)]`",
        )
    })
}
