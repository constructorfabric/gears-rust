---
description: "For Gears: gate Alpha APIs at compile time and serve Alpha and Beta APIs only when the deployer opts in."
status: proposed
date: 2026-12-17
---

# Gate Alpha at build time and serve non-Stable APIs only on opt-in


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Why Alpha and Beta are off by default](#why-alpha-and-beta-are-off-by-default)
  - [1. Serving operations below Stable](#1-serving-operations-below-stable)
  - [2. Alpha SDK items behind a keyed cfg](#2-alpha-sdk-items-behind-a-keyed-cfg)
  - [3. Summary of gates per level](#3-summary-of-gates-per-level)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Compile-time cfg for Alpha, deployment configuration for Alpha and Beta](#a-compile-time-cfg-for-alpha-deployment-configuration-for-alpha-and-beta)
  - [B. Cargo features for Alpha](#b-cargo-features-for-alpha)
  - [C. Deployment configuration only](#c-deployment-configuration-only)
  - [D. A request header per call](#d-a-request-header-per-call)
  - [E. Beta on by default](#e-beta-on-by-default)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-non-stable-access`

## Context and Problem Statement

[ADR 0007](0007-api-maturity-levels.md) says Alpha and Beta APIs are not available by default. Who turns them on, where, and at what granularity, for REST and gRPC clients and for Rust SDK users?

## Decision Drivers

- Production deployments serve only what their operator chose.
- An SDK consumer cannot use Alpha items by accident, including through a dependency.
- Cargo's SemVer resolution keeps meaning what consumers expect.
- A typo in configuration cannot silently enable or disable an API.
- Promotion to Stable needs no client change.

## Considered Options

* **A. Compile-time cfg for Alpha, deployment configuration for Alpha and Beta**
* **B. Cargo features for Alpha**
* **C. Deployment configuration only**
* **D. A request header per call**
* **E. Beta on by default**

## Decision Outcome

Chosen option: "A. Compile-time cfg for Alpha, deployment configuration for Alpha and Beta", because only the binary's builder can compile Alpha code in, only the operator can serve non-Stable operations, and a promoted contract becomes available everywhere with no change to its path, package or SDK trait.

### Why Alpha and Beta are off by default

Industry practice is split, and Gears takes the stricter side. In the [CNCF industry overview](cncf-rust-industry-overview.md), 31 of 38 projects with a stable release ship non-stable APIs inside it: 21 leave at least some of them on by default, 10 require an opt-in. Projects that gate deliberately keep Alpha off until someone chooses it, while Beta is often left on. The [API maturity industry survey](api-maturity-industry-survey.md#summary-by-category) shows the same: 12 of 16 self-hosted projects need a config option for Alpha, only 3 of 16 for Beta:

- **Kubernetes**, since 1.24 ([KEP-3136](https://github.com/kubernetes/enhancements/tree/master/keps/sig-architecture/3136-beta-apis-off-by-default)), no longer enables new beta APIs by default. Beta-on-by-default had let clusters depend on beta APIs without anyone deciding to. This applies to new beta REST APIs, not to beta feature gates, which stay on by default.
- **Prometheus** (`--enable-feature`), **Keycloak** (`--features` for preview and experimental) and **Helm** (`HELM_EXPERIMENTAL_*`) require an explicit opt-in for everything below stable.
- **etcd** and **Crossplane** keep Alpha off and Beta on. etcd follows the Kubernetes feature-gate defaults. Crossplane names its flags by stage (`EnableAlpha*`, `EnableBeta*`) so a deployer can see what is turned on. Kubernetes moved away from Beta-on only for new beta REST APIs.
- **Rust libraries** (kube-rs `unstable-*`, Cedar `experimental`, OpenTelemetry-Rust `experimental_*`) ship non-stable APIs only behind an opt-in switch.

Gears gates Beta more strictly than most projects. It accepts this because its Beta is a temporary preview, likely replaced in the next major. Whether Beta-off reduces accidental production dependence outside Kubernetes is a judgement; the samples do not measure it.

### 1. Serving operations below Stable

Serving is decided per gear at runtime, in the gear's existing section of the deployment configuration. Stable operations are always served. Beta and Alpha operations are served only when the deployer opts in.

The unlevelled operations of a Sandbox gear are neither Alpha nor Beta ([ADR 0007](0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)). Deploying the gear is the opt-in, so they are always compiled and served, with no `cfg` and no `api` keys. An operation a Sandbox gear marks Alpha or Beta is gated as usual.

```yaml
api:                        # process-wide default, optional
  maturity: stable          # lowest level served by every gear: stable | beta | alpha

gears:
  billing:
    config:
      api:
        maturity: stable    # overrides the process default for this gear
        contracts:          # per-contract-major overrides, optional
          v2: beta          # serve Beta /billing/v2 here, keep the rest of billing at Stable
        operations:         # per-operation overrides, optional
          payment_api_v2_rest_split_charge: alpha
```

Resolution rules:

- The effective level for an operation is the most specific entry that exists: operation, then contract major, then gear, then the process default. The built-in default is `stable`.
- An operation is served when its declared level is at or above the effective level, where Stable > Beta > Alpha.
- An override can only lower the floor to admit more operations. It never hides a Stable operation.
- Keys are validated at start-up against the gear's declared contracts and `operationId`s. An unknown key, or a level name outside the three values, fails start-up instead of being ignored.
- The generated `register_<trait>_routes()` reads the resolved level. An operation that is not served returns `404`, as if it did not exist.
- gRPC RPCs follow the same configuration.
- Alpha operations also need the matching compile-time `cfg` (§2). Start-up fails when the configuration asks for Alpha operations in a gear whose binary was built without its `cfg`.

Example configurations:

- **`config/e2e-*.yaml` and `config/*-dev.yaml`** set `api.maturity: alpha` at the top level, so tests and local development exercise everything.
- **Production configurations** keep the default and opt in per gear or per contract.

### 2. Alpha SDK items behind a keyed cfg

Beta items are always compiled. They follow Cargo SemVer ([ADR 0009](0009-api-compatibility.md)), so no compile-time gate is needed.

Alpha items are gated by one keyed `cfg`, with one value per gear:

```rust
// generated by #[toolkit::maturity(alpha)] in the billing gear's SDK
#[cfg(any(gears_alpha_api = "all", gears_alpha_api = "billing"))]
#[cfg_attr(docsrs, doc(cfg(gears_alpha_api = "billing")))]
async fn split_charge(/* … */) -> Result<Vec<Payment>, PaymentError> { /* default */ }
```

```bash
# Alpha API of one gear
RUSTFLAGS='--cfg gears_alpha_api="billing"' cargo build
# two gears (a cfg key may be set several times)
RUSTFLAGS='--cfg gears_alpha_api="billing" --cfg gears_alpha_api="chat-engine"' cargo build
# every gear: e2e, local development, `make openapi`
RUSTFLAGS='--cfg gears_alpha_api="all"' cargo build
```

- **The value is the gear name.** This is the same kebab-case name the configuration uses under `gears:` (for example `chat-engine`), taken from the `gear = "…"` argument of `#[toolkit::contract]` or `#[toolkit::maturity(alpha, gear = "…")]`. The macro emits it. Authors write the `cfg` by hand only on the statement that registers a hand-written Alpha route ([ADR 0010](0010-api-maturity-markers.md#7-introduce-a-new-alpha-or-beta-api)).
- **It is a `cfg`, not a Cargo feature.** Cargo unifies features across the dependency graph. If any crate in the tree turned on an opt-in feature, every crate would see the Alpha API without the binary's author choosing that. A `cfg` set by the top-level build is a choice only the binary's builder can make. Tokio uses the same mechanism (`tokio_unstable`).
- **This differs from most CNCF Rust libraries.** kube-rs (`unstable-*`), Cedar (`experimental`), OpenTelemetry-Rust (`experimental_*`) and Spin use Cargo features. Gears accepts the extra build friction because a gear SDK is shared by many independent gears and plugins in one graph. In that setting, feature unification would let any one of them enable another gear's Alpha API for everyone.
- **A single key per workspace.** Register it once in `[workspace.lints.rust]`, replacing the current entry:
  ```toml
  unexpected_cfgs = { level = "warn", check-cfg = ['cfg(coverage_nightly)', 'cfg(gears_alpha_api, values(any()))'] }
  ```
  `values(any())` accepts any gear name. A test in the ToolKit macro crate checks that each emitted value matches a gear declared in the workspace. A misspelled value would otherwise compile to "never enabled".
- **The name avoids `unstable`,** which [ADR 0013](0013-gts-maturity.md) uses for schemas.
- **Changing `RUSTFLAGS` rebuilds the whole graph.** Keep one cached profile per combination that CI actually uses: none, and `"all"`. Do not create one profile per gear.
- **docs.rs.** Publishable SDK crates add `rustc-args` and `rustdoc-args` with `["--cfg", "gears_alpha_api=\"<gear>\""]` to `[package.metadata.docs.rs]`, so docs.rs shows Alpha items with their banner.

### 3. Summary of gates per level

| Level | SDK compile gate | Served by default | Deployer switch |
|---|---|---|---|
| Stable | none | yes | none |
| Beta | none | no | `api.maturity` / `contracts.<vN>` / `operations.<id>` = `beta` |
| Alpha | `--cfg gears_alpha_api="<gear>"` or `="all"` | no | the same keys = `alpha`, plus the compile gate |

A client never sends anything extra. Once an operation is served, any client may call it.

### Consequences

- Beta and Alpha operations are served only where a deployer opted in. Existing deployments that serve no Beta contracts see no change.
- On promotion to Stable, an operation becomes available everywhere, with no change to its path, package or SDK trait.
- Alpha SDK items need `--cfg gears_alpha_api="<gear>"` (or `"all"`) in each build that uses them, including CI jobs and Docker images. That friction is deliberate.
- ToolKit work: the keyed `cfg` emission, the per-gear `api` configuration with start-up validation, and route gating.

### Confirmation

- CI builds the workspace once without the `cfg` and once with `--cfg gears_alpha_api="all"`. A unit test checks that the gear name in each emitted `cfg` value is a declared gear.
- A configuration test checks the resolution order (operation > contract > gear > process default), and checks that an unknown key or an Alpha floor without the compiled `cfg` fails start-up.
- An integration test checks that Beta and Alpha routes return `404` unless the gear's `api` configuration admits them.

## Pros and Cons of the Options

### A. Compile-time cfg for Alpha, deployment configuration for Alpha and Beta

* Good, because no dependency can turn on Alpha for the binary.
* Good, because the operator decides what production serves, per gear, contract major or operation.
* Good, because promotion needs no client change.
* Bad, because Alpha needs a rebuild with a `RUSTFLAGS` value, which costs CI cache space.
* Bad, because it is stricter on Beta than most projects in the survey.

### B. Cargo features for Alpha

Used by kube-rs, Cedar, OpenTelemetry-Rust and Spin.

* Good, because it is the usual Rust pattern and works with `cargo add --features`.
* Bad, because feature unification lets any crate in the graph enable another gear's Alpha API for everyone.

### C. Deployment configuration only

Alpha code is always compiled and only the configuration gates it.

* Good, because no rebuild is needed to try an Alpha API.
* Bad, because Alpha SDK items would be covered by Cargo SemVer, which contradicts their "no promise" level.

### D. A request header per call

Used by SaaS vendors: Anthropic (`anthropic-beta`), OpenAI (`OpenAI-Beta`), Stripe (`Stripe-Version` with `feature_beta`) and Atlassian (`X-ExperimentalApi: opt-in`). The self-hosted projects in the [API maturity industry survey](api-maturity-industry-survey.md#how-access-is-enabled), such as Kubernetes, Grafana, Dapr, Prometheus, etcd and Istio, instead let the operator decide in server configuration, with nothing from the client.

* Good, because each client chooses per call and cannot use a preview by accident.
* Bad, because promotion changes what clients send, which [ADR 0008](0008-api-version-identifier.md) avoids for the path.
* Bad, because in a self-hosted product the operator, not each client, decides what production serves.

### E. Beta on by default

Used by Crossplane, and by Kubernetes before 1.24.

* Good, because more clients try Beta and give feedback.
* Bad, because deployments come to depend on Beta without anyone deciding to, the problem KEP-3136 fixed.

## More Information

[KEP-3136: Beta APIs off by default](https://github.com/kubernetes/enhancements/tree/master/keps/sig-architecture/3136-beta-apis-off-by-default) · [Tokio unstable features](https://docs.rs/tokio/latest/tokio/#unstable-features) · [Cargo feature unification](https://doc.rust-lang.org/cargo/reference/features.html#feature-unification) · [API maturity industry survey](api-maturity-industry-survey.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [api maturity levels](0007-api-maturity-levels.md) · [api maturity markers](0010-api-maturity-markers.md) · [api compatibility](0009-api-compatibility.md).
