#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

use proc_macro::TokenStream;
use syn::parse_macro_input;

/// Code generation for the `#[contract]` trait expansion.
mod codegen;
/// `#[contract(rest(...))]`: the base trait and its REST projection in one item.
mod combined;
mod consumes;
mod contract_error;
mod grpc_contract;
mod grpc_contract_parse;
/// Code generation for `#[derive(ContractError)]`.
mod model;
/// Code generation for the `#[grpc_contract]` projection.
mod parse;
mod projection;
mod proto_bridge;
mod provides;
mod query_params;
/// Documentation and response settings of generated REST routes.
mod rest_config;
mod rest_contract;
mod rest_contract_parse;
mod stream_attr;
mod support;

/// `#[toolkit::contract(gear = "...", version = "...")]`: a transport-free
/// contract trait with its descriptor and IR.
///
/// With `rest(base_path = "...", ...)` the same item also declares the REST
/// projection `<Trait>Rest`. Each method then carries its HTTP mapping:
///
/// ```ignore
/// #[toolkit::contract(
///     gear = "payments", version = "v1",
///     rest(base_path = "/payments/v1", require_full_coverage, openapi_docs,
///          errors(400, 404, 500), error_set(write, 400, 409, 500)),
/// )]
/// pub trait PaymentApi: Send + Sync {
///     /// Charge a payment
///     #[idempotency(IdempotentWrite)]
///     #[post("/charges")]
///     #[retryable]
///     #[rest(errors(write))]
///     async fn charge(&self, ctx: SecurityContext, req: Charge) -> Result<Receipt, CanonicalError>;
/// }
/// ```
///
/// - `rest(...)` takes the arguments of [`macro@rest_contract`], and the
///   generated items have the same names as a hand-written `<Trait>Rest`.
/// - A unary `SafeRead` is retried by the client unless it says `#[no_retry]`;
///   an `IdempotentWrite` needs `#[retryable]`; other methods reject it.
/// - Routes are generated for every method, or for none with
///   `server = manual`. `#[server_manual]` is rejected, and a streaming method
///   needs `server = manual`. That mode takes no setting of a generated route:
///   documentation, `visibility`, `#[exposed]`, `#[internal]`, `#[anonymous]`.
/// - With the SDK's `rest-server` feature, or with `unconditional`, a generated
///   server implements `toolkit::api::RestRegistrar`, which
///   `#[toolkit::provides(expose = [rest])]` mounts.
#[proc_macro_attribute]
pub fn contract(attr: TokenStream, item: TokenStream) -> TokenStream {
    let contract_attr = parse_macro_input!(attr as parse::ContractAttr);
    let item_trait = parse_macro_input!(item as syn::ItemTrait);

    match expand_contract(contract_attr, &item_trait) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn expand_contract(
    mut attr: parse::ContractAttr,
    item: &syn::ItemTrait,
) -> syn::Result<proc_macro2::TokenStream> {
    let Some(args) = attr.rest.take() else {
        combined::reject_rest_attrs(item)?;
        return Ok(codegen::generate(&parse::parse_trait(attr, item)?));
    };
    let (base, projection) = combined::split(args.0, item)?;
    let mut tokens = codegen::generate(&parse::parse_trait(attr, &base)?);
    tokens.extend(rest_contract::generate(&projection));
    Ok(tokens)
}

/// `#[toolkit::rest_contract(base_path = "...")]` — a REST projection written
/// as its own trait: `pub trait PaymentApiRest: PaymentApi`.
///
/// The client is behind the `rest-client` feature of the declaring crate and
/// the routes behind `rest-server`. With `unconditional` both are always
/// emitted, so that crate needs `toolkit-contract` with `rest-client` and
/// `rest-server`, plus the crates the generated code names (`toolkit-http`,
/// `axum`, ...), as plain dependencies.
///
/// The client converts every failure with `From<TransportError>` of the
/// method's error type, so an `unconditional` projection needs an ungated
/// conversion: `CanonicalError`, or a typed error with a hand-written
/// `From<TransportError>`. The one `#[derive(ContractError)]` generates for
/// a `fallback` variant stays behind `rest-client` or `grpc-client`.
///
/// Other arguments: `require_full_coverage`, `visibility = "exposed"`,
/// `server = manual`, and the documentation of generated routes
/// (`operation_id_prefix`, `tag`, `openapi_docs`, `params(...)`,
/// `errors(...)`, `error_set(...)`). Retry stays explicit here: only
/// `#[retryable]` methods are retried.
///
/// `#[rest(...)]` on a method takes `operation_id`, `status`, `tag`,
/// `summary`, `description`, `response`, `request`, `params(...)`,
/// `errors(...)`, and `odata(...)`, which types the query:
/// `odata(filter = F, orderby = F, select, limit = "..", cursor = "..",
/// params(...))`.
#[proc_macro_attribute]
pub fn rest_contract(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr = parse_macro_input!(attr as rest_contract_parse::RestContractAttr);
    let item = parse_macro_input!(item as syn::ItemTrait);

    match rest_contract_parse::parse(attr, item, rest_contract_parse::ProjectionForm::Standalone) {
        Ok(model) => rest_contract::generate(&model).into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// `#[toolkit::grpc_contract(package = "...", service = "...", stubs_module = "...")]`
/// — the gRPC projection of a base contract trait.
///
/// Generates client-side code only (servers are hand-written): the binding IR
/// (`<trait>_grpc_binding()`), `<BASE>_GRPC_SERVICE` (the `package.Service`
/// name), the `<base>_grpc_schemas` visitor for protogen, a compile-time check
/// that a `vN` package matches the contract's major version, and, under
/// `grpc-client`, `<Trait>Client` (`new`, `connect`, `connect_lazy`) and
/// `<Trait>ResolvingClient`, both implementing the base trait. Methods take
/// `#[rpc(name = "...")]`, `#[idempotency_level(...)]`, and optionally
/// `#[streaming]`, `#[retryable]` and `#[circuit_breaker(skip)]`.
#[proc_macro_attribute]
pub fn grpc_contract(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr = parse_macro_input!(attr as grpc_contract_parse::GrpcContractAttr);
    let item = parse_macro_input!(item as syn::ItemTrait);

    match grpc_contract_parse::parse(attr, item) {
        Ok(model) => grpc_contract::generate(&model).into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// `#[toolkit::provides(contract = ..., local = ..., transports = [...])]` —
/// auto-wire a generated contract client into the host `ClientHub`.
///
/// Applied on a module struct in the provider crate; generates an inherent
/// `wire_<contract_snake>` async method that validates the contract IR,
/// reads typed wiring config, and registers the appropriate Local/REST/gRPC
/// client. `contract = [sdk::Api(local = ...), sdk::OtherApi(...)]` provides
/// several contracts from one attribute. See `toolkit_contract_macros::provides`
/// for the full attribute surface.
///
/// Use `local = self.build_local` for a method that needs the gear instance
/// or `local = Self::build_local` for an associated function. Both receive
/// `&GearCtx` and `Arc<PolicyStack>` as arguments.
///
/// `expose = [rest]`, for the whole list or one entry, makes the host mount
/// the contract's HTTP routes over the in-process implementation, without an
/// `impl RestApiCapability`. `wire_<contract_snake>` still has to run in
/// `init`. The routes come from the contract's `rest(...)` declaration; for a
/// manual server or a standalone projection name them with `rest_registrar`,
/// a `fn(&GearCtx, Router, &dyn OpenApiRegistry, Arc<dyn Contract>) ->
/// anyhow::Result<Router>` that registers every operation of the projection.
#[proc_macro_attribute]
pub fn provides(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr = parse_macro_input!(attr as provides::ProvidesAttr);
    let item = parse_macro_input!(item as syn::ItemStruct);
    match provides::generate(&attr, &item) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// `#[toolkit::consumes(contract = ..., from = "gear")]` — declare a contract
/// dependency wired via eventual-readiness directory discovery.
///
/// Applied on the gear struct (alongside `#[toolkit::gear]`). Emits a
/// `ConsumerRegistration` that the runtime's
/// proxy-wiring phase replays: a compile-time local impl wins, otherwise a
/// directory-resolving client is registered — `<Contract>RestResolvingClient`
/// by default, `<Contract>GrpcResolvingClient` with `transport = grpc` (top
/// level or per entry).
/// `contract = [sdk::Api, sdk::OtherApi(from = "other")]` consumes several
/// contracts from one attribute. Does NOT inject a topo-sort dependency — see
/// `toolkit_contract_macros::consumes` docs.
#[proc_macro_attribute]
pub fn consumes(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr = parse_macro_input!(attr as consumes::ConsumesAttr);
    let item = parse_macro_input!(item as syn::ItemStruct);
    match consumes::generate(&attr, &item) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[proc_macro_derive(ProtoBridge, attributes(proto_bridge))]
pub fn derive_proto_bridge(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    match proto_bridge::generate(&input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// `#[derive(QueryParams)]` — mark a struct as a REST query parameter.
///
/// Generates `impl QueryParams`, whose `openapi_params()` describes each field
/// for the `OpenAPI` document. The generated route registers those parameters, so
/// the spec is derived from the same declaration that determines the wire
/// format instead of being inferred separately.
///
/// Field rules, both enforced at compile time:
/// - every field's leaf type must implement
///   [`QueryScalar`](toolkit_contract::query::QueryScalar) — scalars,
///   `Option<scalar>`, and `Vec<scalar>`. Nested structs are rejected: a query
///   string is a flat key/value list and cannot represent them unambiguously.
/// - a `Vec<..>` field must carry `#[serde(default)]`, since an empty vector
///   emits no key and would otherwise fail to deserialize.
///
/// `#[serde(rename = "...")]` and `#[serde(skip)]` are honoured so the spec
/// matches what serde actually puts on the wire. A scalar with a
/// `#[serde(default)]` is still documented as required; only a route with
/// `#[rest(odata(...))]` documents it as optional.
#[proc_macro_derive(QueryParams)]
pub fn derive_query_params(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    match query_params::generate(&input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// `#[derive(ContractError)]` — wire a typed Rust error enum into the
/// PRD #1536 RFC 9457 envelope.
///
/// Per-variant attributes:
/// - `#[error_code("INSUFFICIENT_FUNDS")]` (required)
/// - `#[error_domain("billing.v1")]` (required, or set once on the enum)
/// - `#[canonical(FailedPrecondition)]` (required — one of the 16
///   `ProblemCategory` variants)
///
/// Generates `From<MyError> for Problem` (server-side) and
/// `TryFrom<Problem> for MyError` (client-side); unknown
/// `error_code`/`error_domain` pairs round-trip back as the original
/// `Problem` so callers can still handle them as generic envelopes.
///
/// Mark exactly one variant `#[contract_error(fallback)]` (unit, or a single
/// named field receiving the original `Problem`) to additionally generate a
/// **total** `From<TransportError> for MyError`, gated on the SDK having either
/// the `rest-client` or the `grpc-client` feature. Both generated clients call
/// that conversion on every failure, and they use it to reconstruct typed
/// variants from an RFC 9457 envelope — the response body over HTTP, the
/// `x-toolkit-problem-bin` trailer over gRPC — and to route
/// un-reconstructable transport/protocol failures into the fallback variant.
/// An `unconditional` REST projection needs the conversion in every build: mark
/// no fallback variant and write `From<TransportError>` by hand.
///
/// **Declare a `ContractError` enum as a contract method's error type whenever
/// the caller branches on a typed variant's payload.** `CanonicalError` cannot
/// carry one: it has no field for `error_code`, `error_domain` or
/// `context["data"]`, so converting through it strips the domain identity in
/// both directions, and for the categories whose context type has required
/// fields (`FailedPrecondition`, `ResourceExhausted`, `InvalidArgument`,
/// `Aborted`) it also loses or corrupts the *category*.
///
/// The fallback field may be `Problem` **or** `Box<Problem>`. Prefer the boxed
/// form: a `Problem` is ~208 bytes and the fallback variant sets the size of
/// the whole enum, hence of every `Result<_, MyError>` the contract returns,
/// which trips `clippy::result_large_err` on each generated method.
#[proc_macro_derive(
    ContractError,
    attributes(error_code, error_domain, canonical, contract_error)
)]
pub fn derive_contract_error(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    match contract_error::generate(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}
