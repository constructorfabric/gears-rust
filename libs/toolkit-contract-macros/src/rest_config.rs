//! Documentation and response settings of a generated REST server.
//!
//! Projection-wide keys sit next to `base_path`; `#[rest(...)]` on a method
//! overrides them for that method:
//!
//! | Projection | Method `#[rest(...)]` |
//! |---|---|
//! | `errors(400, 500)`, `error_set(name, 400, 409)` | `errors(404)` or `errors(name)` |
//! | `tag = ".."` | `tag = ".."` |
//! | `params(id = "..")` | `params(id = "..")` |
//! | `operation_id_prefix = ".."` | `operation_id = ".."` |
//! | `openapi_docs` | `summary = ".."`, `description = ".."` |
//! | | `response = ".."`, `request = ".."`, `status = 201`, `odata(...)` |
//! | | `response_type = T`: send and document `T`, built with `From` from the result |
//!
//! They describe generated handlers only. A manual server documents its own
//! operations, so these settings are rejected there.

use std::collections::BTreeMap;

use proc_macro2::Span;
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::{Ident, LitInt, LitStr, Token, Type};

use crate::projection::{is_security_context_type, type_path_ends_with};
use crate::rest_contract_parse::{HttpVerb, RestParam};

/// Problem statuses `OperationBuilder` has an `error_<status>` helper for.
const DOCUMENTED_ERROR_STATUSES: &[u16] = &[
    400, 401, 403, 404, 409, 413, 415, 422, 429, 500, 502, 503, 504,
];

/// `(name, text)` pairs, in declaration order.
pub type Descriptions = Vec<(String, String)>;

/// Projection-wide settings of the generated server.
#[derive(Default)]
pub struct ServerDocs {
    /// Operation ids are `<prefix><method>` instead of `<trait_snake>_<method>`.
    pub operation_id_prefix: Option<String>,
    /// `OpenAPI` tag of every operation.
    pub tag: Option<String>,
    /// The first two doc paragraphs of a method become its operation's summary
    /// and description. Opt-in, so a projection that predates the flag keeps
    /// its published document.
    pub openapi_docs: bool,
    /// Path-parameter descriptions by placeholder name.
    pub params: Descriptions,
    /// Problem statuses documented by default; `None` is `standard_errors`.
    pub errors: Option<Vec<u16>>,
    /// Lists a method selects with `errors(name)`.
    pub error_sets: BTreeMap<String, Vec<u16>>,
}

impl ServerDocs {
    /// Whether any setting was given.
    pub fn is_set(&self) -> bool {
        self.operation_id_prefix.is_some()
            || self.tag.is_some()
            || self.openapi_docs
            || !self.params.is_empty()
            || self.errors.is_some()
            || !self.error_sets.is_empty()
    }

    /// Parse the setting named `key`, positioned after the key. `Ok(false)`
    /// means the key is not one of these settings.
    pub fn parse_key(&mut self, key: &Ident, input: ParseStream<'_>) -> syn::Result<bool> {
        match key.to_string().as_str() {
            "operation_id_prefix" => {
                set_once(&mut self.operation_id_prefix, key, assigned_text(input)?)?;
            }
            "tag" => set_once(&mut self.tag, key, assigned_text(input)?)?,
            "openapi_docs" => {
                if self.openapi_docs {
                    return Err(duplicate(key));
                }
                self.openapi_docs = true;
            }
            "params" => {
                if !self.params.is_empty() {
                    return Err(duplicate(key));
                }
                self.params = parse_descriptions(input)?;
            }
            "errors" => {
                let content;
                syn::parenthesized!(content in input);
                set_once(&mut self.errors, key, parse_statuses(&content)?)?;
            }
            "error_set" => {
                let content;
                syn::parenthesized!(content in input);
                let name: Ident = content.parse()?;
                let _: Token![,] = content.parse()?;
                let statuses = parse_statuses(&content)?;
                if self.error_sets.insert(name.to_string(), statuses).is_some() {
                    return Err(syn::Error::new(
                        name.span(),
                        format!("error set `{name}` is declared more than once"),
                    ));
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// `#[rest(...)]` of one projection method.
#[derive(Default)]
pub struct RestMethodConfig {
    /// Published operation id.
    pub operation_id: Option<String>,
    /// Success status: 200 when absent, else 200, 201 or 204.
    pub status: Option<u16>,
    /// `OpenAPI` tag.
    pub tag: Option<String>,
    /// Operation summary, whether or not the projection sets `openapi_docs`.
    pub summary: Option<String>,
    /// Operation description, whether or not the projection sets
    /// `openapi_docs`.
    pub description: Option<String>,
    /// Description of the success response.
    pub response: Option<String>,
    /// Type the route sends and documents in place of the method's success
    /// type; see [`served_type`].
    pub response_type: Option<Type>,
    /// Description of the request body.
    pub request: Option<String>,
    /// Path-parameter descriptions by placeholder name.
    pub params: Descriptions,
    /// Documented Problem statuses; `None` inherits the projection's.
    pub errors: Option<Vec<u16>>,
    /// Typed `OData` description of the query parameter.
    pub odata: Option<ODataConfig>,
}

/// `odata(filter = F, orderby = O, select, limit = "..", cursor = "..",
/// params(name = ".."))`: how a generated route decodes and documents its query.
#[derive(Default)]
pub struct ODataConfig {
    /// `FilterField` type listing the `$filter` fields.
    pub filter: Option<Type>,
    /// `FilterField` type listing the `$orderby` fields.
    pub orderby: Option<Type>,
    /// The handler applies `$select` to the response and documents it.
    pub select: bool,
    /// Description of `limit`.
    pub limit: Option<String>,
    /// Description of `cursor`.
    pub cursor: Option<String>,
    /// Descriptions of the query struct's own parameters.
    pub params: Descriptions,
}

fn duplicate(key: &Ident) -> syn::Error {
    syn::Error::new(key.span(), format!("duplicate `{key}`"))
}

fn set_once<T>(slot: &mut Option<T>, key: &Ident, value: T) -> syn::Result<()> {
    if slot.replace(value).is_some() {
        return Err(duplicate(key));
    }
    Ok(())
}

/// `= "text"`.
fn assigned_text(input: ParseStream<'_>) -> syn::Result<String> {
    let _: Token![=] = input.parse()?;
    Ok(input.parse::<LitStr>()?.value())
}

fn comma(input: ParseStream<'_>) -> syn::Result<()> {
    if !input.is_empty() {
        let _: Token![,] = input.parse()?;
    }
    Ok(())
}

/// `(name = "text", ...)`.
fn parse_descriptions(input: ParseStream<'_>) -> syn::Result<Descriptions> {
    let content;
    syn::parenthesized!(content in input);
    let mut out = Descriptions::new();
    while !content.is_empty() {
        let name: Ident = content.parse()?;
        let text = assigned_text(&content)?;
        if out.iter().any(|(known, _)| name == known) {
            return Err(duplicate(&name));
        }
        out.push((name.to_string(), text));
        comma(&content)?;
    }
    Ok(out)
}

/// `400, 404, ...`; a repeated status is documented once.
fn parse_statuses(content: ParseStream<'_>) -> syn::Result<Vec<u16>> {
    let mut out = Vec::new();
    for literal in Punctuated::<LitInt, Token![,]>::parse_terminated(content)? {
        let status: u16 = literal.base10_parse()?;
        if !DOCUMENTED_ERROR_STATUSES.contains(&status) {
            return Err(syn::Error::new(
                literal.span(),
                format!(
                    "unsupported error status {status}; expected one of \
                     {DOCUMENTED_ERROR_STATUSES:?}"
                ),
            ));
        }
        if !out.contains(&status) {
            out.push(status);
        }
    }
    Ok(out)
}

/// Parse one `#[rest(...)]` attribute; `error_sets` are the projection's.
pub fn parse_method_config(
    attr: &syn::Attribute,
    error_sets: &BTreeMap<String, Vec<u16>>,
) -> syn::Result<RestMethodConfig> {
    attr.parse_args_with(|input: ParseStream<'_>| {
        let mut config = RestMethodConfig::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            match key.to_string().as_str() {
                "operation_id" => {
                    let id = assigned_text(input)?;
                    if id.trim().is_empty() {
                        return Err(syn::Error::new(
                            key.span(),
                            "`operation_id` cannot be empty",
                        ));
                    }
                    set_once(&mut config.operation_id, &key, id)?;
                }
                "status" => {
                    let _: Token![=] = input.parse()?;
                    let status = input.parse::<LitInt>()?.base10_parse()?;
                    set_once(&mut config.status, &key, status)?;
                }
                "tag" => set_once(&mut config.tag, &key, assigned_text(input)?)?,
                "summary" => set_once(&mut config.summary, &key, assigned_text(input)?)?,
                "description" => set_once(&mut config.description, &key, assigned_text(input)?)?,
                "response" => set_once(&mut config.response, &key, assigned_text(input)?)?,
                "response_type" => {
                    let _: Token![=] = input.parse()?;
                    set_once(&mut config.response_type, &key, input.parse()?)?;
                }
                "request" => set_once(&mut config.request, &key, assigned_text(input)?)?,
                "params" => {
                    if !config.params.is_empty() {
                        return Err(duplicate(&key));
                    }
                    config.params = parse_descriptions(input)?;
                }
                "errors" => {
                    let content;
                    syn::parenthesized!(content in input);
                    let statuses = if content.peek(Ident) {
                        let name: Ident = content.parse()?;
                        if !content.is_empty() {
                            return Err(
                                content.error("expected one error set name or a list of statuses")
                            );
                        }
                        error_sets.get(&name.to_string()).cloned().ok_or_else(|| {
                            syn::Error::new(
                                name.span(),
                                format!(
                                    "unknown error set `{name}`; declare \
                                     `error_set({name}, ...)` on the projection"
                                ),
                            )
                        })?
                    } else {
                        parse_statuses(&content)?
                    };
                    set_once(&mut config.errors, &key, statuses)?;
                }
                "odata" => set_once(&mut config.odata, &key, parse_odata(input)?)?,
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown `#[rest(...)]` key `{key}`; expected operation_id, status, \
                             tag, summary, description, response, response_type, request, \
                             params(...), errors(...) or odata(...)"
                        ),
                    ));
                }
            }
            comma(input)?;
        }
        Ok(config)
    })
}

fn parse_odata(input: ParseStream<'_>) -> syn::Result<ODataConfig> {
    let content;
    syn::parenthesized!(content in input);
    let mut odata = ODataConfig::default();
    while !content.is_empty() {
        let key: Ident = content.parse()?;
        match key.to_string().as_str() {
            "filter" => {
                let _: Token![=] = content.parse()?;
                set_once(&mut odata.filter, &key, content.parse()?)?;
            }
            "orderby" => {
                let _: Token![=] = content.parse()?;
                set_once(&mut odata.orderby, &key, content.parse()?)?;
            }
            "select" => {
                if odata.select {
                    return Err(duplicate(&key));
                }
                odata.select = true;
            }
            "limit" => set_once(&mut odata.limit, &key, assigned_text(&content)?)?,
            "cursor" => set_once(&mut odata.cursor, &key, assigned_text(&content)?)?,
            "params" => {
                if !odata.params.is_empty() {
                    return Err(duplicate(&key));
                }
                odata.params = parse_descriptions(&content)?;
            }
            _ => {
                return Err(syn::Error::new(
                    key.span(),
                    format!(
                        "unknown `odata(...)` key `{key}`; expected filter, orderby, select, \
                         limit, cursor or params(...)"
                    ),
                ));
            }
        }
        comma(&content)?;
    }
    Ok(odata)
}

/// The parts of a method that its `#[rest(...)]` must agree with.
pub struct ConfigTarget<'a> {
    /// HTTP verb, which decides whether a parameter can be the body.
    pub verb: HttpVerb,
    /// Path template relative to the base path.
    pub path_template: &'a str,
    /// Method parameters.
    pub params: &'a [RestParam],
    /// Success type.
    pub ok_ty: &'a Type,
}

/// Cross-check `#[rest(...)]` against the method it decorates.
pub fn validate_method_config(
    config: &RestMethodConfig,
    span: Span,
    target: &ConfigTarget<'_>,
) -> syn::Result<()> {
    let err = |message: String| Err(syn::Error::new(span, message));

    let placeholders = extract_path_param_names(target.path_template);
    if let Some((name, _)) = config
        .params
        .iter()
        .find(|(name, _)| !placeholders.contains(name))
    {
        return err(format!(
            "`params({name} = ...)`: `{{{name}}}` is not a placeholder of `{}`",
            target.path_template
        ));
    }

    let classified = classify_method_params(target.params, target.verb, target.path_template);
    let query = classified
        .iter()
        .find(|(_, class)| *class == FieldClass::Query)
        .map(|(param, _)| *param);
    if config.request.is_some() && !classified.iter().any(|(_, c)| *c == FieldClass::Body) {
        return err("`request` describes a request body; this method has none".to_owned());
    }
    if let Some(odata) = &config.odata {
        let Some(query) = query else {
            return err(
                "`odata(...)` describes a query parameter; this method has none \
                 (the first non-path parameter of a POST, PUT or PATCH is the body)"
                    .to_owned(),
            );
        };
        if !odata.params.is_empty() && is_odata_query_type(&query.ty) {
            return err(
                "`odata(params(...))` describes the parameters a query struct adds to OData; \
                 `ODataQuery` has none"
                    .to_owned(),
            );
        }
        if odata.select && (is_unit_type(target.ok_ty) || config.status.is_some_and(|s| s != 200)) {
            return err("`odata(select)` needs a 200 response with a body".to_owned());
        }
    }

    let unit = is_unit_type(target.ok_ty);
    if unit && config.response_type.is_some() {
        return err("`response_type` needs a response body; the method returns `()`".to_owned());
    }
    match config.status {
        None | Some(200) => Ok(()),
        Some(201) if !unit => Ok(()),
        Some(204) if unit => Ok(()),
        Some(201) => {
            err("`status = 201` needs a response body; the method returns `()`".to_owned())
        }
        Some(204) => {
            err("`status = 204` has no response body; the method must return `()`".to_owned())
        }
        Some(other) => err(format!(
            "unsupported `status = {other}`; expected 200, 201 or 204"
        )),
    }
}

/// Whether `ty` is (a reference to) `toolkit_odata::ODataQuery`.
pub fn is_odata_query_type(ty: &Type) -> bool {
    type_path_ends_with(ty, "ODataQuery")
}

/// True for the unit type `()`, which has no response schema.
pub fn is_unit_type(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(t) if t.elems.is_empty())
}

/// What a route with `response_type = wire` sends for a method returning
/// `ok_ty`: `Page<wire>` for a page, whose items are converted one by one, and
/// `wire` for any other result.
pub fn served_type(ok_ty: &Type, wire: &Type) -> Type {
    let mut page = ok_ty.clone();
    match page_item_mut(&mut page) {
        Some(item) => {
            *item = wire.clone();
            page
        }
        None => wire.clone(),
    }
}

/// Whether `ty` is spelled `Page<Item>`.
pub fn is_page_of_items(ty: &Type) -> bool {
    page_item_mut(&mut ty.clone()).is_some()
}

fn page_item_mut(ty: &mut Type) -> Option<&mut Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last_mut()?;
    if segment.ident != "Page" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &mut segment.arguments else {
        return None;
    };
    args.args.iter_mut().find_map(|arg| match arg {
        syn::GenericArgument::Type(item) => Some(item),
        _ => None,
    })
}

/// Where a method parameter is carried in the HTTP request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FieldClass {
    /// A `{placeholder}` of the path template.
    Path,
    /// The JSON request body.
    Body,
    /// The query string.
    Query,
}

/// Classify each non-`self`, non-security-context parameter of a method into
/// its HTTP carrier. This is the **single source of truth** for path/body/query
/// binding: the client IR, the server route generator and the `#[rest(...)]`
/// checks all consume it, so they can never disagree on the wire shape
/// (ADR-0003 single-IR intent).
///
/// Rule: a param whose name matches a `{param}` in the path template is `Path`;
/// otherwise the first remaining param on a body-carrying verb (POST/PUT/PATCH)
/// is the `Body`; all others are `Query`.
pub fn classify_method_params<'a>(
    params: &'a [RestParam],
    verb: HttpVerb,
    path_template: &str,
) -> Vec<(&'a RestParam, FieldClass)> {
    let path_params = extract_path_param_names(path_template);
    let mut out = Vec::new();
    let mut body_assigned = false;
    for param in params {
        if param.ident == "self" || is_security_context_type(&param.ty) {
            continue;
        }
        let name = param.ident.to_string();
        let class = if path_params.contains(&name) {
            FieldClass::Path
        } else if verb.allows_body() && !body_assigned {
            body_assigned = true;
            FieldClass::Body
        } else {
            FieldClass::Query
        };
        out.push((param, class));
    }
    out
}

/// The `{placeholder}` names of a path template, in template order.
pub fn extract_path_param_names(template: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        if let Some(end) = rest[start..].find('}') {
            let inner = &rest[start + 1..start + end];
            if !inner.is_empty() {
                names.push(inner.to_owned());
            }
            rest = &rest[start + end + 1..];
        } else {
            break;
        }
    }
    names
}

/// The published part of a method's rustdoc: its first paragraph (operation
/// summary) and second paragraph (description). It ends early at a heading or
/// a code fence; the rest is for Rust readers.
pub fn published_doc(attrs: &[syn::Attribute]) -> (Option<String>, Option<String>) {
    let mut head = doc_paragraphs(attrs)
        .into_iter()
        .take(2)
        .take_while(|p| !p.starts_with('#') && !p.starts_with("```"));
    (head.next(), head.next())
}

/// The paragraphs of a `///` comment, each joined onto one line.
fn doc_paragraphs(attrs: &[syn::Attribute]) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("doc")) {
        let syn::Meta::NameValue(syn::MetaNameValue {
            value:
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(text),
                    ..
                }),
            ..
        }) = &attr.meta
        else {
            continue;
        };
        // `split`, not `lines`: a blank `///` line is `#[doc = ""]`.
        for line in text.value().split('\n').map(str::trim) {
            if !line.is_empty() {
                current.push(line.to_owned());
            } else if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current).join(" "));
            }
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_config_tests.rs"]
mod tests;
