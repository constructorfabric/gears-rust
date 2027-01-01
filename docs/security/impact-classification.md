# Component Impact Classification

Every shipped component of CF/Gears carries an impact class that decides which changes count as
high risk and which components need threat models and design reviews. This document defines the
scale, classifies every shipped component with an owner and a one-line rationale, and records how
the classification is kept in use. The repo's security architecture that these classes build on is
described in [SECURITY.md](SECURITY.md).

## Table of Contents

- [Scope: what counts as shipped](#scope-what-counts-as-shipped)
- [Impact scale](#impact-scale)
- [Classification tables](#classification-tables)
  - [Applications](#applications)
  - [Core gears](#core-gears)
  - [Service gears](#service-gears)
  - [Toolkit libraries](#toolkit-libraries)
  - [Deployment profiles](#deployment-profiles)
  - [Examples, tools and testing](#examples-tools-and-testing)
  - [Specified but not shipped](#specified-but-not-shipped)
- [Using the classification](#using-the-classification)
- [Document control and record](#document-control-and-record)
- [Sources](#sources)

## Scope: what counts as shipped

The repository organizes its code into three tiers — the toolkit (`libs/`), core gears
(`gears/system/`) and service gears (`gears/`) — see
[ARCHITECTURE_MANIFEST.md, §3.2](../ARCHITECTURE_MANIFEST.md#32-three-tier-gear-hierarchy).
A component counts as **shipped** when it reaches a consumer through one of these channels:

- **crates.io** — every workspace crate under `gears/**` and `libs/**` that Cargo allows to
  publish is published automatically by release-plz; publishing is controlled by the crate
  manifests alone ([RELEASING.md](../RELEASING.md#what-gets-published)), which also states that
  `apps/**`, `examples/**` and `tools/**` are configured `publish = false`.
- **Container images and Helm charts** — the artifacts listed in
  [`deploy/components.yaml`](../../deploy/components.yaml), published by the image + chart
  pipeline ([deploy/README.md](../../deploy/README.md)).
- **Deployment profiles** — the three named profiles of
  [docs/arch/toolkit-oop/ADR/0001](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md)
  and the build profiles in [Deployment profiles](#deployment-profiles).

Everything else in the workspace — examples, tools, test harnesses — is internal and classified
in [Examples, tools and testing](#examples-tools-and-testing).
Each detailed row links the component's directory or document. Use the
[High default](#classification-tables) for any workspace crate the detailed rows do not cover.
Rationales state the component's role and link the source they summarize: [SECURITY.md](SECURITY.md),
[ARCHITECTURE_MANIFEST.md](../ARCHITECTURE_MANIFEST.md), [GEARS.md](../GEARS.md),
[docs/arch/](../arch/), the component's code, configuration, README, PRD or manifest description.

## Impact scale

| Class | A component is High when it… | What the class obliges |
|---|---|---|
| **High** | (a) makes or enforces access, identity, tenancy, admission or policy decisions ([SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture)); or (b) stores or transmits credentials, secrets or keys ([SECURITY.md §4](SECURITY.md#4-credentials-storage-architecture)); or (c) terminates or initiates transport across a trust boundary (ingress, egress, TLS, crypto — [SECURITY.md §5](SECURITY.md#5-outbound-api-gateway-oagw), [§9](SECURITY.md#9-cryptographic-stack--fips-140-3)); or (d) moves money or entitlements; or (e) implements the platform's data-isolation mechanics ([SECURITY.md §2](SECURITY.md#2-compile-time-tenant-scoping-secure-orm)). | Changes to it are **high-risk changes**: they need a threat model and a design review before they land, the component owner reviews them, and the PR names the security-relevant behavior touched. |
| **Medium** | Stores or moves tenant or product data, drives platform behavior or availability, or ingests external content, but sits behind the boundary so a defect is contained by the default controls of the security data path ([ARCHITECTURE_MANIFEST.md §3.1.1](../ARCHITECTURE_MANIFEST.md#311-secure-by-default-data-path)). | Normal review by the component owner; changes must not bypass or weaken the default controls. |
| **Low** | Has no production data path and no role in the security boundary: developer experience, examples, tooling, test harnesses. | Normal review. |

Decision rules:

- A component takes the **highest** class any of its roles matches.
- Use the [High default](#classification-tables) for a missing row or a change of role.
- When a role is ambiguous, classify up and say so in the rationale.
- Using a shared control is not a High role by itself. A component is Medium when it only applies
  the shared policy check to its own resources, sends a token through a shared client, reads its
  own service or database credential from configuration, or validates its own input.

## Classification tables

The tables record the inventory as of 2026-12-29. Use the current
[CODEOWNERS](../../.github/CODEOWNERS) rules for ownership.
Components without a specific entry are assigned by this document to the gears-rust maintainers
team (@constructorfabric/gears-rust-maintainers), which acts as the platform's default owner.

| Component | Class | Owner | Rationale |
|---|---|---|---|
| Any component missing from the inventory or whose role has changed since review | **High** | Current CODEOWNERS match or the default team above | The previous assessment does not cover the current responsibilities. |

### Applications

| Component | Paths | Kind | Class | Owner | Rationale |
|---|---|---|---|---|---|
| Flight Control | [`apps/cf-gears-flight-control`](../../apps/cf-gears-flight-control) | application · interface | **High** | @constructorfabric/gears-rust-maintainers | The control-plane deployment unit for distributed deployments: directory, transport, edge, GTS catalogue and edge JWT validation ([README](../../apps/cf-gears-flight-control/README.md)); shipped as image and chart ([deploy/components.yaml](../../deploy/components.yaml)), the crate under `publish = false` ([manifest](../../apps/cf-gears-flight-control/Cargo.toml), [RELEASING.md](../RELEASING.md#what-gets-published)). Criteria (a), (c). |
| Example server | [`apps/cf-gears-example-server`](../../apps/cf-gears-example-server) | application | Low | @constructorfabric/gears-rust-maintainers | Reference embedded host that links every gear into a single Profile 1 process ([Flight Control README](../../apps/cf-gears-flight-control/README.md), [ADR-0001](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md#profile-1-embedded)); under `publish = false` per [RELEASING.md](../RELEASING.md#what-gets-published). |

### Core gears

Core gears are all gears under `gears/system/`, including their plugins
([GEARS.md](../GEARS.md#gears-categories)). A gear's row includes its `-sdk` crate (the gear's
client interface) and its plugins unless a plugin has its own row.

| Component | Paths | Kind | Class | Owner | Rationale |
|---|---|---|---|---|---|
| API Gateway | [`gears/system/api-gateway`](../../gears/system/api-gateway) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | The public ingress: enforces authentication and injects the `SecurityContext` on all external HTTP ([SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture)). Criterion (a), (c). |
| Account Management | [`gears/system/account-management`](../../gears/system/account-management) (`account-management`, `account-management-sdk`, `plugins/static-idp-plugin`, `plugins/keycloak-idp-plugin`) | gear · interface | **High** | @diffora | Identity provider gear: account lifecycle and credential verification through IdP plugins ([SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture), [docs/PRD.md](../../gears/system/account-management/docs/PRD.md)). Criteria (a), (b). |
| AuthN Resolver | [`gears/system/authn-resolver/authn-resolver`](../../gears/system/authn-resolver), [`authn-resolver-sdk`](../../gears/system/authn-resolver/authn-resolver-sdk) | gear · interface | **High** | @aviator5 | Validates every request's bearer token and produces the `SecurityContext` in the authentication step of the security data path ([README](../../gears/system/authn-resolver/README.md), [SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture)). Criteria (a), (c). |
| AuthN plugins (static, Firebase) | [`gears/system/authn-resolver/plugins/static-authn-plugin`](../../gears/system/authn-resolver/plugins), `plugins/firebase-authn-plugin` | gear | **High** | @constructorfabric/gears-rust-maintainers | Authentication backend plugins of the AuthN Resolver ([plugins](../../gears/system/authn-resolver/plugins)); no specific CODEOWNERS entry, so owned per this document's assignment. Criteria (a), (c). |
| OIDC AuthN plugin | [`gears/system/authn-resolver/plugins/oidc-authn-plugin`](../../gears/system/authn-resolver/plugins/oidc-authn-plugin) | gear | **High** | @fluiderson | OIDC identity-provider integration for the AuthN Resolver; published to crates.io with its own changelog and GitHub Release like every `gears/**` crate ([RELEASING.md](../RELEASING.md#what-gets-a-changelog-and-a-github-release)). Criteria (a), (c). |
| AuthZ Resolver | [`gears/system/authz-resolver`](../../gears/system/authz-resolver) (`authz-resolver`, `authz-resolver-sdk`, `plugins/static-authz-plugin`, `plugins/tr-authz-plugin`) | gear · interface | **High** | @aviator5 | The policy decision point: AuthZEN decisions with row-level constraints that become the `AccessScope` ([SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture)). Criteria (a), (e). |
| Tenant Resolver | [`gears/system/tenant-resolver`](../../gears/system/tenant-resolver) (`tenant-resolver`, `tenant-resolver-sdk`, `plugins/static-tr-plugin`, `plugins/single-tenant-tr-plugin`, `plugins/rg-tr-plugin`) | gear · interface | **High** | @aviator5 | Tenant hierarchy and information resolution for the multi-tenancy layer ([README](../../gears/system/tenant-resolver/README.md), [SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture)). Criteria (a), (e). |
| Policy Engine | [`gears/system/policy-engine`](../../gears/system/policy-engine) (`policy-engine`, `policy-engine-sdk`) | gear | **High** | @constructorfabric/gears-rust-maintainers | Configured built-in policies and versioned Rego deny-rule bundles assigned to tenants, evaluated as the default admission-control engine plugin ([docs/PRD.md](../../gears/system/policy-engine/docs/PRD.md)). Criterion (a). |
| Admission Control | [`gears/system/admission-control`](../../gears/system/admission-control) (`admission-control`, `admission-control-sdk`) | gear | **High** | @constructorfabric/gears-rust-maintainers | The platform's single admission gate: an enforcing gear describes one intended operation and receives one answer, admitted or refused; at most one pluggable admission engine makes the policy decision, `policy-engine` the default ([docs/PRD.md](../../gears/system/admission-control/docs/PRD.md)). Criterion (a). |
| Credstore | [`gears/credstore`](../../gears/credstore) (`credstore`, `credstore-sdk`, `plugins/static-credstore-plugin`, `plugins/vault-credstore-plugin`) | gear · interface | **High** | @diffora | Credentials storage: secret material handling, scoping model and plugin isolation ([SECURITY.md §4](SECURITY.md#4-credentials-storage-architecture), [docs/PRD.md](../../gears/credstore/docs/PRD.md)). Criterion (b). |
| OAGW | [`gears/system/oagw`](../../gears/system/oagw) (`oagw`, `oagw-sdk`, `plugins/oci-registry-auth-plugin`) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | Outbound API gateway: the platform PEP for egress — credential injection, credential isolation and request hardening ([SECURITY.md §5](SECURITY.md#5-outbound-api-gateway-oagw), [docs/PRD.md](../../gears/system/oagw/docs/PRD.md)). Criteria (b), (c). |
| Resource Group | [`gears/system/resource-group`](../../gears/system/resource-group) (`resource-group`, `resource-group-sdk`) | gear · interface | **High** | @ffedoroff | Tenant-scoped resource grouping acting as a PIP in the authorization chain ([SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture), "Resource Groups", [docs/PRD.md](../../gears/system/resource-group/docs/PRD.md)). Criterion (a). |
| Types Registry | [`gears/system/types-registry`](../../gears/system/types-registry) (`types-registry`, `types-registry-sdk`) | gear · interface | **High** | @aviator5 | System gear ([ARCHITECTURE_MANIFEST.md §3.2](../ARCHITECTURE_MANIFEST.md#32-three-tier-gear-hierarchy)): GTS schema storage service other gears query ([README](../../gears/system/types-registry/README.md)); resolves the GTS types that access decisions refer to ([SECURITY.md §3](SECURITY.md#gts-based-attribute-access-control-abac), "GTS-Based Attribute Access Control"). Criterion (a). |
| Service Discovery | [`gears/system/service-discovery`](../../gears/system/service-discovery) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | System gear for service discovery; checks the peer's identity before it accepts a registration ([README](../../gears/system/service-discovery/README.md), [ARCHITECTURE_MANIFEST.md §3.2](../ARCHITECTURE_MANIFEST.md#32-three-tier-gear-hierarchy)). Criterion (a). |
| gRPC Hub | [`gears/system/grpc-hub`](../../gears/system/grpc-hub) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | System gear hosting the process's single gRPC server and validating platform-plane participants on inbound RPCs per [ADR-0006](../arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md) ([README](../../gears/system/grpc-hub/README.md)). Criterion (a). |
| Cluster | [`gears/system/cluster`](../../gears/system/cluster) (`cluster`, `cluster-sdk`, `cluster-conformance`, `plugins/standalone-cluster-plugin`, `plugins/postgres-cluster-plugin`, `plugins/redis-cluster-plugin`, `plugins/k8s-cluster-plugin`) | gear | **High** | @constructorfabric/gears-rust-maintainers | System gear: the cluster coordination capability — distributed cache, leader election and locks against operator-selected backends ([docs/PRD.md](../../gears/system/cluster/docs/PRD.md)). The shipped server ([deploy/components.yaml](../../deploy/components.yaml)) authenticates the calling workload ([docs/DESIGN.md](../../gears/system/cluster/docs/DESIGN.md)). Criterion (a). |
| Event Broker | [`gears/system/event-broker`](../../gears/system/event-broker) (`event-broker`, `event-broker-sdk`, `plugins/memory-event-broker-plugin`, `plugins/postgres-event-broker-plugin`, `plugins/sqlite-event-broker-plugin`, `plugins/mysql-event-broker-plugin`, `plugins/kafka-event-broker-plugin`, `event-broker-server`, `event-broker-cli`, `plugins/event-broker-backend-conformance`, `plugins/event-broker-backend-bench`) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | Event distribution between gears with a backend plugin per store ([docs](../../gears/system/event-broker/docs)); the server and CLI crates are marked `publish = false` ([server manifest](../../gears/system/event-broker/event-broker-server/Cargo.toml), [CLI manifest](../../gears/system/event-broker/event-broker-cli/Cargo.toml)). The server is shipped as an image ([deploy/components.yaml](../../deploy/components.yaml)) and authenticates tenant JWTs and platform workloads at its own listener ([configuration](../../config/oop-event-broker.yaml)). Criteria (a), (c). |
| Nodes Registry | [`gears/system/nodes-registry`](../../gears/system/nodes-registry) (`nodes-registry`, `nodes-registry-sdk`) | gear · interface | Medium | @constructorfabric/gears-rust-maintainers | Node inventory and node system information ([README](../../gears/system/nodes-registry/README.md)). |
| License Resolver | [`gears/system/license-resolver`](../../gears/system/license-resolver) (`license-resolver`, `license-resolver-sdk`, `plugins/static-license-plugin`) | gear | **High** | @constructorfabric/gears-rust-maintainers | Answers whether a resource is licensed to a subject right now, delegated to a backend plugin ([docs/PRD.md](../../gears/system/license-resolver/docs/PRD.md)); licensing is a core platform service per [GEARS.md](../GEARS.md#gears-categories). Criterion (a). |
| License Enforcement | [`gears/system/license-enforcement`](../../gears/system/license-enforcement) (`license-enforcement`, `license-enforcement-sdk`, `plugins/default-evaluator`, `plugins/issue-admission-plugin`) | gear | **High** | @constructorfabric/gears-rust-maintainers | Gates gear operation on license state ([docs/PRD.md](../../gears/system/license-enforcement/docs/PRD.md)); commercial control, no tenant data or credentials. Criterion (a). |
| Quota Resolver | [`gears/system/quota-resolver`](../../gears/system/quota-resolver) (`quota-resolver`, `quota-resolver-sdk`) | gear | **High** | @constructorfabric/gears-rust-maintainers | One quota debit, lease, return and state contract for platform services, delegated to a quota backend plugin; callers act on its allowed or denied decision ([docs/PRD.md](../../gears/system/quota-resolver/docs/PRD.md)). Criterion (a). |
| Quota Enforcement | [`gears/system/quota-enforcement`](../../gears/system/quota-enforcement) (`quota-enforcement`, `quota-enforcement-sdk`, `plugins/quota-enforcement-storage-plugin`, `plugins/quota-enforcement-engine-most-restrictive`, `plugins/quota-enforcement-engine-cel`) | gear | **High** | @constructorfabric/gears-rust-maintainers | Enforces resource quotas: its engines admit or refuse an operation ([docs/PRD.md](../../gears/system/quota-enforcement/docs/PRD.md)); quotas are core platform functionality per [GEARS.md](../GEARS.md#gears-categories). Criterion (a). |
| Usage Collector | [`gears/system/usage-collector`](../../gears/system/usage-collector) (`usage-collector`, `usage-collector-sdk`, `plugins/noop-usage-collector-plugin`, `plugins/timescaledb-usage-collector-plugin`, `plugins/clickhouse-usage-collector-plugin`) | gear | Medium | @capybutler | Collects and sinks usage and metering records to the configured store ([docs/PRD.md](../../gears/system/usage-collector/docs/PRD.md)). |

### Service gears

Service gears are the business gears outside `gears/system/`
([ARCHITECTURE_MANIFEST.md §3.2](../ARCHITECTURE_MANIFEST.md#32-three-tier-gear-hierarchy)).
The BSS (Business Support System) gears handle monetization
([GEARS.md](../GEARS.md#gears-categories)), so their money-related rows are High by criterion (d).

| Component | Paths | Kind | Class | Owner | Rationale |
|---|---|---|---|---|---|
| BSS money | [`gears/bss/libs/money`](../../gears/bss/libs/money) | library | **High** | @diffora | One money representation for the BSS gears: a validated decimal in major units ([README](../../gears/bss/libs/money/README.md)). Criterion (d). |
| BSS ledger | [`gears/bss/ledger`](../../gears/bss/ledger) (`ledger`, `ledger-sdk`) | gear · interface | **High** | @diffora | Billing ledger and balances ([docs/PRD.md](../../gears/bss/ledger/docs/PRD.md)). Criterion (d). |
| BSS pricing | [`gears/bss/pricing`](../../gears/bss/pricing) (`pricing`, `pricing-sdk`) | gear · interface | **High** | @diffora | PriceBook: priced offers for orders and rating ([docs/PRD.md](../../gears/bss/pricing/docs/PRD.md)). Criterion (d). |
| BSS rate provider | [`gears/bss/rate-provider`](../../gears/bss/rate-provider) (`rate-provider`, `rate-provider-sdk`, `plugins/ecb-plugin`, `plugins/http-json-plugin`) | gear · interface | **High** | @diffora | FX rate provider adapter gear: external exchange-rate sources feeding money conversion ([docs/PRD.md](../../gears/bss/rate-provider/docs/PRD.md)). Criterion (d). |
| BSS orders | [`gears/bss/orders`](../../gears/bss/orders) (`orders`, `orders-sdk`, `orders-capability-tests`, `test-authz-plugin`) | gear · interface | **High** | @diffora | Order transactions: the commercial workflow over products and pricing ([docs/PRD.md](../../gears/bss/orders/docs/PRD.md)). Criterion (d). |
| BSS approvals | [`gears/bss/approvals`](../../gears/bss/approvals) (`approvals`, `approvals-sdk`) | gear · interface | **High** | @diffora | The BSS approvals inbox gating commercial operations ([docs/PRD.md](../../gears/bss/approvals/docs/PRD.md)). Criterion (d). |
| BSS products | [`gears/bss/products`](../../gears/bss/products) (`products`, `products-sdk`) | gear · interface | Medium | @diffora | Product catalog (SKU registry) consumed by pricing and orders ([docs/PRD.md](../../gears/bss/products/docs/PRD.md)). |
| BSS support libraries | [`gears/bss/libs/coord`](../../gears/bss/libs/coord), [`gears/bss/libs/approval`](../../gears/bss/libs/approval), `gears/bss/libs/rest` | library | **High** | @diffora | Shared BSS coordination primitives ([coord README](../../gears/bss/libs/coord/README.md)) and shared approval models and rules, which decide who may approve a change and when it is approved ([approval README](../../gears/bss/libs/approval/README.md)). Criterion (a). |
| File Storage | [`gears/file-storage`](../../gears/file-storage) (`file-storage`, `file-storage-sdk`) | gear · interface | **High** | @ffedoroff | Stores and serves uploaded files; signs the short-lived URLs that authorize access to their content ([docs/PRD.md](../../gears/file-storage/docs/PRD.md)). Criteria (a), (b). |
| File Parser | [`gears/file-parser`](../../gears/file-parser) (`file-parser`, `file-parser-sdk`) | gear | Medium | @constructorfabric/gears-rust-maintainers | Parses user-supplied documents into structured content ([docs/PRD.md](../../gears/file-parser/docs/PRD.md)). |
| Graph Storage | [`gears/graph-storage`](../../gears/graph-storage) (`graph-storage`, `graph-storage-sdk`, `onnx-embedding-plugin`, `remote-embedding-plugin`) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | Graph and vector storage with pluggable embedding backends ([docs/PRD.md](../../gears/graph-storage/docs/PRD.md)); the remote backend sends text and an API key directly to an external endpoint ([plugin README](../../gears/graph-storage/remote-embedding-plugin/README.md)). Criteria (b), (c). |
| GitHub Mirror | [`gears/github-mirror`](../../gears/github-mirror) (`github-mirror`, `github-mirror-sdk`, `github-mirror-cli`) | gear | **High** | @constructorfabric/gears-rust-maintainers | Mirrors external GitHub content into the platform; a sync runs with the tenant's own GitHub credential over TLS egress to the GitHub API ([docs/PRD.md, §4.3](../../gears/github-mirror/docs/PRD.md#43-increment-scope-current-state)). Criteria (b), (c). |
| Chat Engine | [`gears/chat-engine`](../../gears/chat-engine) (`chat-engine`, `chat-engine-sdk`) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | GenAI chat orchestration over models and tools ([docs/PRD.md](../../gears/chat-engine/docs/PRD.md)); issues and checks the share tokens that open a chat to a recipient ([docs/DESIGN.md §3.5.8](../../gears/chat-engine/docs/DESIGN.md#358-shared-read-capability-url-security-boundary)). Criteria (a), (b). |
| LLM Gateway SDK | [`gears/llm-gateway/llm-gateway-sdk`](../../gears/llm-gateway/llm-gateway-sdk) | library · interface | Medium | @constructorfabric/gears-rust-maintainers | SDK contract of the LLM gateway gear — a unified, stateless interface for LLM inference across providers ([gear README](../../gears/llm-gateway/README.md)); the gear's only workspace crate ([workspace members](../../Cargo.toml)). |
| Model Registry | [`gears/model-registry`](../../gears/model-registry) (`model-registry`, `model-registry-sdk`) | gear · interface | Medium | @constructorfabric/gears-rust-maintainers | Tenant-aware catalog of AI providers and models that consumer gears resolve ([README](../../gears/model-registry/README.md)). |
| Settings Service | [`gears/settings-service`](../../gears/settings-service) (`settings-service`, `settings-service-sdk`) | gear · interface | **High** | @constructorfabric/gears-rust-maintainers | Tenant settings storage with a per-tenant access model; its machine-only path checks authorization per setting and resolves secrets through Credstore ([docs/PRD.md](../../gears/settings-service/docs/PRD.md)). Criteria (a), (b). |
| Simple User Settings | [`gears/simple-user-settings`](../../gears/simple-user-settings) (`simple-user-settings`, `simple-user-settings-sdk`) | gear · interface | Medium | @constructorfabric/gears-rust-maintainers | Per-user settings storage ([docs/PRD.md](../../gears/simple-user-settings/docs/PRD.md)). |
| Construct | [`gears/construct`](../../gears/construct) (`construct`, `construct-sdk`) | gear · interface | Medium | @constructorfabric/gears-rust-maintainers | Keeps a living profile of a person or entity: connector records arrive under GTS contracts and are checked, admitted and stored as a graph ([README](../../gears/construct/README.md), [QUICKSTART.md](../../gears/construct/QUICKSTART.md)). |
| Mini Chat | [`gears/mini-chat`](../../gears/mini-chat) (`mini-chat`, `mini-chat-sdk`) | gear · interface | Medium | @MikeFalcon77 | AI chat gear: REST API for chats and messages with SSE streaming, attachments and quota status ([README](../../gears/mini-chat/README.md)). |

### Toolkit libraries

The toolkit (`libs/`) is the framework substrate tier
([ARCHITECTURE_MANIFEST.md §3.2](../ARCHITECTURE_MANIFEST.md#32-three-tier-gear-hierarchy)).
Where a rationale summarizes a crate's manifest description, the linked manifest is the source.

| Component | Paths | Kind | Class | Owner | Rationale |
|---|---|---|---|---|---|
| Toolkit DB | [`libs/toolkit-db`](../../libs/toolkit-db), `libs/toolkit-db-macros` | library | **High** | @MikeFalcon77 | The secure ORM: applies the `AccessScope` as automatic row-level scoping on every query ([SECURITY.md §2](SECURITY.md#2-compile-time-tenant-scoping-secure-orm)). Criterion (e). |
| Toolkit Security | [`libs/toolkit-security`](../../libs/toolkit-security) | library | **High** | @MikeFalcon77 | Security context and authorization primitives ([README](../../libs/toolkit-security/README.md), [SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture)). Criteria (a), (c). |
| Toolkit Auth | [`libs/toolkit-auth`](../../libs/toolkit-auth) | library | **High** | @MikeFalcon77 | Authentication infrastructure for the platform planes ([README](../../libs/toolkit-auth/README.md)). Criterion (a). |
| Toolkit HTTP middleware | [`libs/toolkit-http-middleware`](../../libs/toolkit-http-middleware) | library | **High** | @MikeFalcon77 | Server-side HTTP middleware with two-plane authentication and request extractors ([manifest](../../libs/toolkit-http-middleware/Cargo.toml)). Criterion (a), (c). |
| Toolkit K8s auth | [`libs/toolkit-k8s-auth`](../../libs/toolkit-k8s-auth) | library | **High** | @MikeFalcon77 | Kubernetes `TokenReview`-based platform-plane authenticator for internal traffic ([README](../../libs/toolkit-k8s-auth/README.md)). Criterion (a). |
| Toolkit HTTP proxy | [`libs/toolkit-http-proxy`](../../libs/toolkit-http-proxy) | library | **High** | @MikeFalcon77 | Upstream proxy engine over rustls with ALPN, load balancing and health checks, for the ToolKit gateways ([manifest](../../libs/toolkit-http-proxy/Cargo.toml)). Criterion (c). |
| Toolkit GTS | [`libs/toolkit-gts`](../../libs/toolkit-gts), [`toolkit-gts-macros`](../../libs/toolkit-gts-macros) | library | **High** | @aviator5 | GTS schema and instance inventory and platform base types behind attribute-based access control ([SECURITY.md §3](SECURITY.md#3-authentication--authorization-architecture), "GTS-Based Attribute Access Control", [README](../../libs/toolkit-gts/README.md)). Criteria (a), (e). |
| rustls corecrypto provider | [`libs/rustls-corecrypto-provider`](../../libs/rustls-corecrypto-provider) | library | **High** | @MikeFalcon77 | rustls `CryptoProvider` on Apple corecrypto for the FIPS profile ([README](../../libs/rustls-corecrypto-provider/README.md), [SECURITY.md §9](SECURITY.md#9-cryptographic-stack--fips-140-3), [fips ADR-0001](fips/adrs/0001-macos-fips-via-corecrypto-provider.md)). Criterion (c). |
| rustls FIPS shim | [`libs/rustls-fips-shim`](../../libs/rustls-fips-shim) | library | **High** | @MikeFalcon77 | Feature-target shim routing TLS primitives to validated modules under `--features fips` ([SECURITY.md §9](SECURITY.md#9-cryptographic-stack--fips-140-3), [fips ADR-0002](fips/adrs/0002-fips-feature-target-conditional-shim.md)). Criterion (c). |
| Toolkit policy evaluation | [`libs/toolkit-policy-evaluation`](../../libs/toolkit-policy-evaluation) | library | **High** | @MikeFalcon77 | Shared policy evaluation facility: sandboxed, bounded policy-language backends ([manifest](../../libs/toolkit-policy-evaluation/Cargo.toml)). Criterion (a). |
| Toolkit | [`libs/toolkit`](../../libs/toolkit) | library | **High** | @MikeFalcon77 | Declarative gear system and common runtime utilities used across CF/Gears ([README](../../libs/toolkit/README.md)); runs the HTTP listener of an out-of-process gear and authenticates both planes there ([ADR-0008](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)). Criteria (a), (c). |
| Toolkit SDK | [`libs/toolkit-sdk`](../../libs/toolkit-sdk) | library · interface | Medium | @MikeFalcon77 | Client-side SDK: security-context scoping and typed OData query building for gear clients ([README](../../libs/toolkit-sdk/README.md)). |
| System SDKs | [`libs/system-sdks`](../../libs/system-sdks), [`sdks/directory`](../../libs/system-sdks/sdks/directory) | library · interface | **High** | @MikeFalcon77 | Collection crate for the system gears' SDKs ([README](../../libs/system-sdks/README.md)); its Directory SDK attaches the internal token and opens the connection to Service Discovery. Criteria (b), (c). |
| Toolkit Contract | [`libs/toolkit-contract`](../../libs/toolkit-contract), `libs/toolkit-contract-macros`, `libs/toolkit-contract-protogen`, `libs/toolkit-contract-macros-tests` | library · interface | **High** | @MikeFalcon77 | Contract definitions, transport bindings and generated-client runtime support for gear interfaces ([README](../../libs/toolkit-contract/README.md)); the generated clients open the connections between gears and attach the tokens of both planes ([ADR-0008](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)). Criteria (b), (c). |
| Toolkit macro model | [`libs/toolkit-macro-model`](../../libs/toolkit-macro-model) | library | Medium | @MikeFalcon77 | Typed models of the gear and contract attributes; the Toolkit macros and the Toolkit Contract macros parse their input with them ([README](../../libs/toolkit-macro-model/README.md)). Works at build time only and handles no credential or connection. |
| Toolkit Gateway | [`libs/toolkit-gateway`](../../libs/toolkit-gateway) | library · interface | **High** | @MikeFalcon77 | The gateway-provider abstraction for ToolKit OoP edge routing ([README](../../libs/toolkit-gateway/README.md), [docs/arch/toolkit-oop/ADR/0003](../arch/toolkit-oop/ADR/0003-cpt-cf-adr-gateway-abstraction.md)); forwards edge requests with the caller's bearer token ([ADR-0008](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)). Criteria (b), (c). |
| Toolkit transport gRPC | [`libs/toolkit-transport-grpc`](../../libs/toolkit-transport-grpc) | library · interface | **High** | @MikeFalcon77 | gRPC transport helpers between gears ([README](../../libs/toolkit-transport-grpc/README.md)); attaches the platform credential to outgoing calls and validates it on incoming ones ([ADR-0006](../arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md)). Criteria (a), (b), (c). |
| Toolkit HTTP | [`libs/toolkit-http`](../../libs/toolkit-http) | library | **High** | @MikeFalcon77 | HTTP client library: opens TLS connections, attaches credentials and controls sensitive headers on redirects ([README](../../libs/toolkit-http/README.md)). Criteria (b), (c). |
| Toolkit OData | [`libs/toolkit-odata`](../../libs/toolkit-odata), `libs/toolkit-odata-macros` | library | Medium | @MikeFalcon77 | OData query building and parsing utilities ([README](../../libs/toolkit-odata/README.md)). |
| Toolkit resilience | [`libs/toolkit-resilience`](../../libs/toolkit-resilience) | library | Medium | @MikeFalcon77 | Client-side resilience for calls a gear makes to remote dependencies ([README](../../libs/toolkit-resilience/README.md)). |
| Toolkit durable execution | [`libs/toolkit-durable-execution`](../../libs/toolkit-durable-execution) | library | Medium | @MikeFalcon77 | Typed durable workflows that a gear embeds: checkpoints, fan-out, retries, compensation ([README](../../libs/toolkit-durable-execution/README.md)). |
| Toolkit Taskward | [`libs/toolkit-taskward`](../../libs/toolkit-taskward) | library | Medium | @MikeFalcon77 | Runtime for a gear's long-lived background workers ([README](../../libs/toolkit-taskward/README.md)). |
| Toolkit ONNX runtime | [`libs/ai/toolkit-onnx-runtime`](../../libs/ai/toolkit-onnx-runtime) | library | Medium | @MikeFalcon77 | Runs an ONNX model in the gear's process with a pinned `ort` ([README](../../libs/ai/toolkit-onnx-runtime/README.md), [manifest](../../libs/ai/toolkit-onnx-runtime/Cargo.toml)). |
| Toolkit macros | [`libs/toolkit-macros`](../../libs/toolkit-macros), `libs/toolkit-macros-tests` | library | Medium | @MikeFalcon77 | The proc-macros used by `toolkit`, and their UI tests ([README](../../libs/toolkit-macros/README.md)). The generated registration, readiness and shutdown code runs in every gear. |
| Toolkit canonical errors | [`libs/toolkit-canonical-errors`](../../libs/toolkit-canonical-errors), `libs/toolkit-canonical-errors-macro` | library | Medium | @MikeFalcon77 | Canonical error types based on the [Google AIP-193](https://google.aip.dev/193) error model ([README](../../libs/toolkit-canonical-errors/README.md)). They shape the error answers of production requests. |
| Toolkit sea-orm-pgq | [`libs/toolkit-sea-orm-pgq`](../../libs/toolkit-sea-orm-pgq) | library | Medium | @MikeFalcon77 | SQL/PGQ (`GRAPH_TABLE`) typed AST for `sea_query`, security-agnostic by design ([README](../../libs/toolkit-sea-orm-pgq/README.md)). Renders graph queries on the production data path; Toolkit DB adds their security scope. |
| Toolkit trace context | [`libs/toolkit-trace-context`](../../libs/toolkit-trace-context) | library | Medium | @MikeFalcon77 | [W3C Trace Context](https://www.w3.org/TR/trace-context/) propagation shared across CF/Gears crates ([README](../../libs/toolkit-trace-context/README.md)). Reads and writes trace and request IDs on production requests. |
| Toolkit node info | [`libs/toolkit-node-info`](../../libs/toolkit-node-info) | library | Medium | @MikeFalcon77 | Collects system information about the current node ([README](../../libs/toolkit-node-info/README.md)) for Nodes Registry. |
| Toolkit stable hash | [`libs/toolkit-stable-hash`](../../libs/toolkit-stable-hash) | library | Medium | @MikeFalcon77 | Stable non-cryptographic hash implementations ([README](../../libs/toolkit-stable-hash/README.md)). Event Broker partitions events with them. |
| Toolkit utils | [`libs/toolkit-utils`](../../libs/toolkit-utils) | library | **High** | @MikeFalcon77 | Small utility helpers used by Gears / ToolKit ([README](../../libs/toolkit-utils/README.md)); its [`SecretString`](../../libs/toolkit-utils/src/secret_string.rs) keeps secrets out of logs and clears them from memory. Criterion (b). |
| Test containers | [`libs/test-containers`](../../libs/test-containers) | library | Low | @MikeFalcon77 | Pinned database container images for the workspace's integration tests ([manifest](../../libs/test-containers/Cargo.toml)). |

### Deployment profiles

The three named deployment profiles are defined in
[docs/arch/toolkit-oop/ADR/0001](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md).

| Component | Paths | Kind | Class | Owner | Rationale |
|---|---|---|---|---|---|
| Profile 1: Embedded | all gears in one `HostRuntime` process | profile | **High** | @constructorfabric/gears-rust-maintainers | Single-process deployment; the boundary is the process edge; the current default ([ADR-0001, Profile 1](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md#profile-1-embedded)). The API Gateway in the process takes the ingress and authenticates callers. Criteria (a), (c). |
| Profile 2: Self-Hosted | Flight Control + OoP workers over UDS or TCP+mTLS | profile | **High** | @constructorfabric/gears-rust-maintainers | Multi-process: crosses host boundaries with mTLS and runs the control plane as a separate unit ([ADR-0001, Profile 2](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md#profile-2-self-hosted-formerly-host--workers)). Criterion (c). |
| Profile 3: K8s Native | gear pods, external gateway, service-account tokens | profile | **High** | @constructorfabric/gears-rust-maintainers | Distributed production profile: public ingress via an external gateway, platform-plane identity via service-account tokens ([ADR-0001, Profile 3](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md#profile-3-k8s-native)). Criterion (c). |
| Toolkit-platform chart | [`deploy/helm/toolkit-platform`](../../deploy/helm/toolkit-platform) | profile | **High** | @constructorfabric/gears-rust-maintainers | Umbrella chart installing the whole platform ([deploy/README.md](../../deploy/README.md)); published via workflow_dispatch ([deploy/components.yaml](../../deploy/components.yaml)). Criterion (c). |
| OoP gear image | [`deploy/docker/oop-gear.Dockerfile`](../../deploy/docker/oop-gear.Dockerfile) | profile | **High** | @constructorfabric/gears-rust-maintainers | Shared recipe that packages any gear as an out-of-process container ([deploy/components.yaml](../../deploy/components.yaml)); it builds the Event Broker and Cluster images with their listener and authentication configuration. Criteria (a), (c). |
| FIPS build | `--features fips` build; [fips/PRD.md](fips/PRD.md) | profile | **High** | @constructorfabric/gears-rust-maintainers | Cryptographic posture profile: routes TLS primitives through CMVP-validated modules ([SECURITY.md §9](SECURITY.md#9-cryptographic-stack--fips-140-3), [fips/PRD.md](fips/PRD.md)). Criterion (c). |
| Example gear images | [`examples/toolkit/hello/hello`](../../examples/toolkit/hello/hello), [`examples/toolkit/api-contracts`](../../examples/toolkit/api-contracts) (`api-contracts`, `api-contracts-sdk`, `api-contracts-consumer`, `api-contracts-grpc-consumer`) | example · profile | Low | @constructorfabric/gears-rust-maintainers | Example gears published as images and charts via [deploy/components.yaml](../../deploy/components.yaml). |

### Examples, tools and testing

Internal code with no production data path; classified for completeness.

| Component | Paths | Kind | Class | Owner | Rationale |
|---|---|---|---|---|---|
| Toolkit examples | [`examples/toolkit/users-info`](../../examples/toolkit/users-info), [`examples/toolkit/model-registry-select`](../../examples/toolkit/model-registry-select), [`examples/oop-gears/calculator`](../../examples/oop-gears/calculator), [`examples/oop-gears/calculator-gateway`](../../examples/oop-gears/calculator-gateway), [`examples/event-broker-expense-reports`](../../examples/event-broker-expense-reports), [`examples/cf-gears-fips-probe`](../../examples/cf-gears-fips-probe) | example | Low | @constructorfabric/gears-rust-maintainers | Reference implementations and the FIPS linkage probe; under `publish = false` per [RELEASING.md](../RELEASING.md#what-gets-published). |
| Repo tools | [`tools/gts-analyze`](../../tools/gts-analyze), [`tools/xtask`](../../tools/xtask), `tools/fuzz` | tool | Low | @constructorfabric/gears-rust-maintainers | Analysis CLI, task runner and fuzz harness; `tools/fuzz` is excluded from the workspace ([workspace manifest](../../Cargo.toml)). |
| E2E harness | [`testing/e2e/test-flight-control`](../../testing/e2e/test-flight-control) | test harness | Low | @constructorfabric/gears-rust-maintainers | End-to-end test harness for Flight Control ([workspace members](../../Cargo.toml)). |
| REST contract parity | [`testing/rest-contract-parity`](../../testing/rest-contract-parity) | test harness | Low | @constructorfabric/gears-rust-maintainers | Compares REST projections declared with `#[toolkit::contract(rest(...))]` with the standalone ones they replace; `publish = false` ([manifest](../../testing/rest-contract-parity/Cargo.toml)). |

### Specified but not shipped

These directories hold specifications and design docs but no workspace crate at this pin (the
[workspace member list](../../Cargo.toml) is the inventory). They are listed so the tables
answer for every gear directory; a crate that joins the workspace from one of them takes the
[High default](#classification-tables) until the next review.

`gears/api-key`, `gears/approval-service`, `gears/graph-analytics`,
`gears/infrastructure-resource-manager`, `gears/serverless-runtime`,
`gears/simple-resource-registry`, `gears/task-engine`,
`gears/bss/{accounts,contracts,entitlements,rating,subscriptions,orders-changes,orders-workflow}`

## Using the classification

- **High-risk changes.** A change to a High component is a high-risk change: it needs a threat
  model and a design review before it lands, and the component owner reviews it. The PR
  description names the component and its class.
- **Between reviews.** Reviewers check the component's role against the table as part of the
  change. For a missing row or a changed role, apply the High default before merge and record
  the owner and rationale in the PR. The default stays in force until the quarterly review
  records a class and rationale.
- **Re-classification.** At the quarterly review, apply the [impact scale](#impact-scale) and
  document the reason for any change in class.
- **Consumers.** The High classes feed the platform's security work: which components need threat
  models and design reviews, which changes count as high risk in release review, and the priority
  order for security review and scanning triage.

## Document control and record

| Field | Record |
|---|---|
| Document owner | Architecture maintainers (the gears-rust maintainers team) |
| Author and maintainer of record | @ainetx |
| First adopted | 2026-12-15 |
| Acknowledgement | Review and approval of the adopting pull request by the architecture maintainers is the recorded acknowledgement; the merge commit carries its date. |
| Review cadence | Once a quarter, next by 2027-03-31, architecture maintainers reconcile the full tables with the [shipping channels](#scope-what-counts-as-shipped), [workspace members](../../Cargo.toml) and [CODEOWNERS](../../.github/CODEOWNERS). Review additions, removals and role changes since the last review and date the revised inventory. |
| Frameworks | [OWASP SAMM 2.2, Threat Assessment stream A — Application Risk Profile](https://owaspsamm.org/model/design/threat-assessment/stream-a/), Level 1; [NIST SSDF 1.1, PW.1.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=20) |

## Sources

Every factual statement above links its source inline: the component's directory, code, configuration, README,
`docs/PRD.md` or manifest description for role claims, and the repository's security and
architecture documents for the scale criteria. The sources behind the tables:

- Repository security and architecture: [SECURITY.md](SECURITY.md) (§2 secure ORM scoping, §3
  authn/authz/tenancy chain incl. Resource Groups and GTS ABAC, §4 credstore, §5 OAGW, §9 FIPS
  stack), [ARCHITECTURE_MANIFEST.md](../ARCHITECTURE_MANIFEST.md) (§3.1.1 security data path,
  §3.2 three tiers and the system gear group), [GEARS.md](../GEARS.md#gears-categories) (gear
  categories), [docs/arch/toolkit-oop/ADR/0001](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md)
  (deployment profiles), [ADR/0003](../arch/toolkit-oop/ADR/0003-cpt-cf-adr-gateway-abstraction.md)
  (gateway abstraction), [ADR/0006](../arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md)
  (platform-plane auth), [fips/PRD.md](fips/PRD.md) and the [fips ADRs](fips/adrs/0001-macos-fips-via-corecrypto-provider.md).
- Shipping channels: [RELEASING.md](../RELEASING.md#what-gets-published) (crates.io publishing,
  `publish = false` for `apps/**`, `examples/**`, `tools/**`; per-gear changelog and release
  rules), [deploy/README.md](../../deploy/README.md) and
  [deploy/components.yaml](../../deploy/components.yaml) (published images and charts).
- Owners: [.github/CODEOWNERS](../../.github/CODEOWNERS); the default owner for entries without
  a specific rule is this document's assignment (the Classification tables preamble).
- Crate inventory: the [workspace member list](../../Cargo.toml). The tables' completeness
  (every workspace crate in exactly one row) is checked against that list at each review.
- Standards and vendor documentation: [OWASP SAMM 2.2, D-TA-A — Application Risk
  Profile](https://owaspsamm.org/model/design/threat-assessment/stream-a/); [NIST SP 800-218
  (SSDF 1.1), PW.1.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=20);
  [Google AIP-193](https://google.aip.dev/193) (error model);
  [W3C Trace Context](https://www.w3.org/TR/trace-context/).
