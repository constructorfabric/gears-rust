# Industry survey: how large API-centric projects expose Alpha and Beta APIs

**Status:** background research for the API ADRs [0007](0007-api-maturity-levels.md)–[0012](0012-api-deprecation-removal.md). Not a policy.
**Reference date:** 17 December 2026.
**Scope:** 30 projects: 13 vendor services and 17 open source projects with a REST (or REST-like) API.

For each project this document gives:

1. Vendor and service.
2. An Alpha or Beta API example: URL, OpenAPI marker, request headers, response headers.
3. How a consumer or an operator enables the Alpha or Beta API.

"None documented" means the vendor's public documentation names no such element. Placeholders such as `{project}` and `YYYY-MM-DD` mark values that vary per call.

<!-- toc -->

- [Summary](#summary)
- [Patterns](#patterns)
  - [Where the level lives](#where-the-level-lives)
  - [How access is enabled](#how-access-is-enabled)
  - [Standards](#standards)
  - [What this means for Gears](#what-this-means-for-gears)
- [Vendor services](#vendor-services)
  - [1. Google Cloud APIs](#1-google-cloud-apis)
  - [2. Google Gemini API](#2-google-gemini-api)
  - [3. Microsoft Azure Resource Manager](#3-microsoft-azure-resource-manager)
  - [4. Microsoft Graph](#4-microsoft-graph)
  - [5. Amazon Web Services](#5-amazon-web-services)
  - [6. Stripe](#6-stripe)
  - [7. GitHub REST API](#7-github-rest-api)
  - [8. Shopify Admin API](#8-shopify-admin-api)
  - [9. Twilio](#9-twilio)
  - [10. Atlassian Jira Cloud and Jira Service Management](#10-atlassian-jira-cloud-and-jira-service-management)
  - [11. Okta Management API](#11-okta-management-api)
  - [12. OpenAI API](#12-openai-api)
  - [13. Anthropic Claude API](#13-anthropic-claude-api)
- [Open source projects](#open-source-projects)
  - [14. Kubernetes](#14-kubernetes)
  - [15. Grafana](#15-grafana)
  - [16. Dapr](#16-dapr)
  - [17. OpenTelemetry (OTLP)](#17-opentelemetry-otlp)
  - [18. Elasticsearch](#18-elasticsearch)
  - [19. Keycloak](#19-keycloak)
  - [20. GitLab](#20-gitlab)
  - [21. Prometheus](#21-prometheus)
  - [22. Istio](#22-istio)
  - [23. Kubernetes Gateway API](#23-kubernetes-gateway-api)
  - [24. Envoy](#24-envoy)
  - [25. etcd](#25-etcd)
  - [26. OpenSearch](#26-opensearch)
  - [27. Apache Airflow](#27-apache-airflow)
  - [28. Matrix and Synapse](#28-matrix-and-synapse)
  - [29. Docker Engine (Moby)](#29-docker-engine-moby)
  - [30. Traefik](#30-traefik)
- [Summary by category](#summary-by-category)
- [Sources](#sources)

<!-- /toc -->

## Summary

| # | Project | Level names | Where the level lives | Who enables it, and how |
|---|---|---|---|---|
| 1 | Google Cloud APIs | Alpha, Beta, GA (Experimental, Preview) | Version in the path (`v1beta1`, `v1beta`) or a visibility label | Producer grants a visibility label to the project; client may send `X-Goog-Visibilities` |
| 2 | Google Gemini API | Beta (channel), Stable | Version in the path (`v1beta`) | Nobody: the client calls the URL |
| 3 | Azure Resource Manager | Preview, GA | `api-version` query value (`YYYY-MM-DD-preview`) | Subscription owner registers the preview feature (`az feature register`); some need approval |
| 4 | Microsoft Graph | Beta (preview), v1.0 | Path (`/beta`) | Nobody: the client calls the URL |
| 5 | AWS | Beta, Preview, GA | Not on the wire | Account sign-up or allow-list; legal Service Terms |
| 6 | Stripe | Private preview, Public preview, GA | `Stripe-Version` request header (`.preview`, `; feature_beta=v3`) | Client sends the header; private preview needs an invitation |
| 7 | GitHub REST | Public preview, GA | Docs label today; `Accept` preview media types in the past | Nobody today; the client chose a preview media type in the past |
| 8 | Shopify Admin API | unstable, release candidate, stable | Version in the path (`unstable`, `YYYY-MM`) | Client chooses the version; developer preview stores for unreleased features |
| 9 | Twilio | Preview, Beta, GA | OpenAPI `x-maturity` per operation; `preview.twilio.com` domain | Nobody for most; some products need account enablement |
| 10 | Atlassian Jira | Experimental, GA | OpenAPI `x-experimental: true` | Jira Service Management: client sends `X-ExperimentalApi: opt-in` |
| 11 | Okta | Beta, Early Access, GA | Docs icons | Org admin enables in Settings > Features or the Features API |
| 12 | OpenAI | Beta, GA | Request header `OpenAI-Beta` and SDK `beta` namespace | Client sends the header |
| 13 | Anthropic | Beta, GA | Request header `anthropic-beta` and SDK `beta` namespace | Client sends the header; some betas need organization access |
| 14 | Kubernetes | Alpha, Beta, GA | Version in the path (`v1alpha1`, `v1beta1`) | Cluster operator: `--runtime-config`, `--feature-gates` |
| 15 | Grafana | Alpha, Beta, GA | Version in the path (`/apis/<group>/v2beta1/...`) | Operator: feature toggles |
| 16 | Dapr | Alpha, Beta, Stable | Version in the path (`/v1.0-alpha1/`) | Operator: `Configuration` `spec.features` for preview features |
| 17 | OpenTelemetry OTLP | Development, Stable | Path and package (`v1development`) plus a request header | Client and server both implement the development version |
| 18 | Elasticsearch | Experimental / Technical preview, Beta, GA | OpenAPI `x-state`; spec `@availability ... stability=` | Mostly none; some behind a feature flag |
| 19 | Keycloak | Experimental, Preview, Supported | Versioned feature name (`client-admin-api:v2`) | Operator: `--features=...` at build time |
| 20 | GitLab | Experiment, Beta, Limited availability, GA | Docs status line, GraphQL schema text | Admin, group owner or user opts in; feature flags |
| 21 | Prometheus | Experimental, Stable | Docs only | Operator: `--enable-feature=...` |
| 22 | Istio | Experimental, Alpha, Beta, Stable | Version in the CRD path (`v1alpha3`, `v1beta1`, `v1`; `v1dev1` for Experimental) | Operator: explicit flag, config resource or install action for Alpha; Beta on by default |
| 23 | Kubernetes Gateway API | Experimental channel, Standard channel | Version in the path (`v1alpha2`, `v1beta1`, `v1`) and CRD channel annotation | Operator installs the experimental CRD bundle |
| 24 | Envoy | wip, alpha, stable | Proto annotations (`work_in_progress`), `v3alpha` packages, extension `status` | Nobody for WIP fields (warning only); contrib extensions need the contrib build |
| 25 | etcd | Alpha, Beta, GA | Path in the past (`/v3alpha`, `/v3beta`, `/v3`); feature gates today | Operator: `--feature-gates=...` |
| 26 | OpenSearch | Experimental, GA | Docs only | Operator: `opensearch.experimental.feature.<name>.enabled` at node start |
| 27 | Apache Airflow | Experimental (now Deprecated), Stable | Path (`/api/experimental/...`) | Operator: `[api] enable_experimental_api = True` |
| 28 | Matrix and Synapse | unstable, stable | Path (`/_matrix/client/unstable/<vendor.msc>/...`) and `unstable_features` in `/versions` | Operator: Synapse `experimental_features` |
| 29 | Docker Engine (Moby) | Experimental, Stable | Description text; `Docker-Experimental` response header on `/_ping` | Operator: `dockerd --experimental` or `"experimental": true` |
| 30 | Traefik | Experimental, Stable | Docs and config section only | Operator: `experimental.*` static configuration |

## Patterns

### Where the level lives

1. **In the version string of the path.** Kubernetes, Grafana, Dapr, Istio, Gateway API, Google Cloud (release-based `v1beta1` or channel-based `v1beta`), Gemini, Shopify (`unstable`), Microsoft Graph (`/beta`), OpenTelemetry (`v1development`), Matrix (`/unstable/<vendor.msc>`), Airflow (`/api/experimental`), and etcd in the past (`/v3alpha`, `/v3beta`). Promotion changes the URL, so clients migrate.
2. **In a version value sent elsewhere.** Azure puts it in the `api-version` query value (`-preview`). Stripe puts it in the `Stripe-Version` header (`.preview`). Promotion changes the value, so clients migrate.
3. **In a request header naming the feature.** OpenAI (`OpenAI-Beta`), Anthropic (`anthropic-beta`), Stripe (`; feature_beta=v3`), Atlassian JSM (`X-ExperimentalApi`), Google (`X-Goog-Visibilities`), OpenTelemetry (`OTLP-Profiles-Development-Version`). The URL stays the same; the client must name the preview it wants.
4. **Only in the API description or the docs.** Twilio (`x-maturity`), Atlassian Jira (`x-experimental`), Elasticsearch (`x-state`), Envoy (proto `work_in_progress` annotations), Gateway API (CRD `channel` annotation), Okta, GitLab, Prometheus, OpenSearch, Traefik, GitHub today. The URL and the request stay the same; promotion is a spec diff.

No project puts "RC" on an API. Shopify's release candidate and OpenTelemetry's RC stage refer to a coming stable version, not to a separate API level.

### How access is enabled

| Mechanism | Projects |
|---|---|
| None: any client can call it | Gemini `v1beta`, Microsoft Graph `/beta`, Twilio Beta, Elasticsearch Beta, Shopify `unstable` |
| The client names it in each request (header or version value) | OpenAI, Anthropic, Stripe, Atlassian JSM, Azure `api-version`, OpenTelemetry |
| The vendor enables it per customer (account, subscription, org, project) | Google visibility labels, Azure feature registration, AWS sign-up, Okta, Stripe private preview |
| The operator enables it in server configuration | Kubernetes, Grafana, Dapr, Prometheus, GitLab self-managed, Istio, etcd, OpenSearch, Airflow, Synapse, Docker, Traefik |
| The operator installs a different build or bundle | Keycloak (`kc.sh build --features`), Gateway API (experimental CRDs), Envoy (contrib build) |

Self-hosted open source projects gate in the server configuration, because the operator runs the server. SaaS vendors gate per customer, and many also make the client name the preview in each request.

### Standards

No standard defines API maturity levels or a maturity field in OpenAPI. The pieces that exist:

- [RFC 9745](https://www.rfc-editor.org/rfc/rfc9745), the `Deprecation` response header, and [RFC 8594](https://www.rfc-editor.org/rfc/rfc8594), the `Sunset` response header. GitHub sends both when an API version is closing down.
- OpenAPI `deprecated: true` on an operation or a field.
- Vendor guidelines that others reuse: Google [AIP-181](https://google.aip.dev/181) and [AIP-185](https://google.aip.dev/185), and the [Microsoft REST API guidelines](https://github.com/microsoft/api-guidelines/blob/vNext/azure/Guidelines.md).
- De facto OpenAPI extensions: `x-stability-level` (oasdiff), `x-maturity` (Twilio), `x-experimental` (Atlassian), `x-state` (Elastic).

### What this means for Gears

Gears keeps the major in the path (`/billing/v2`), marks each operation with `x-stability-level`, and lets the deployment enable Beta through configuration ([ADR 0008](0008-api-version-identifier.md), [ADR 0010](0010-api-maturity-markers.md), [ADR 0011](0011-api-non-stable-access.md)).

- **The marker** matches patterns 4 (Twilio, Atlassian, Elastic) and Google's visibility-based model.
- **The opt-in** matches the self-hosted projects (Kubernetes, Grafana, Dapr, Prometheus, etcd, Synapse and others): the operator decides in server configuration. Gears' compile-time Alpha matches Keycloak's build-time features and Envoy's contrib build.
- **What Gears lacks** is any signal in the request or the response. Every SaaS vendor with a header model makes the client name the preview, and Google's visibility model accepts a request header too. Kubernetes warns in the response when an API is deprecated (a `Warning` header). A Gears response header for Beta and Alpha operations, and the RFC 9745 `Deprecation` header for deprecated Stable operations, would close that gap without changing the path.

## Vendor services

### 1. Google Cloud APIs

1. **Vendor, service:** Google, Google Cloud APIs, for example Google Kubernetes Engine.
2. **Example:**
   - **URL:** release-based `https://container.googleapis.com/v1beta1/projects/{project}/locations/{location}/clusters`. Channel-based services use `v1beta`.
   - **OpenAPI:** none. Google publishes protobuf and discovery documents per version; the level is in the version name. Visibility-based services label proto elements (for example `PREVIEW`) instead.
   - **Request headers:** for visibility-based services, an optional `X-Goog-Visibilities: PREVIEW`. A request may name at most one label.
   - **Response headers:** none documented.
3. **How to enable:**
   - For `v1beta1` or `v1beta` URLs, the client calls the URL. The CLI uses `gcloud beta ...` or `gcloud alpha ...`.
   - For visibility-based features, Google grants the label to the consumer project. "Each label is an allow-list" that the producer grants. Unlabelled elements are public.
   - AIP-181: Alpha users are a small group Google can contact one by one. Beta may break only after a deprecation period set when it is marked Beta.

### 2. Google Gemini API

1. **Vendor, service:** Google, Gemini API (`generativelanguage.googleapis.com`).
2. **Example:**
   - **URL:** `POST https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent`, next to `/v1/...`.
   - **OpenAPI:** none; the level is the channel in the path.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** nothing to enable. The client calls `/v1beta`. This is AIP-185's channel-based strategy: one `v1beta` channel, updated in place.

### 3. Microsoft Azure Resource Manager

1. **Vendor, service:** Microsoft, Azure Resource Manager (all `management.azure.com` resource providers).
2. **Example:**
   - **URL:** `PUT https://management.azure.com/subscriptions/{id}/resourceGroups/{rg}/providers/Microsoft.ContainerService/managedClusters/{name}?api-version=YYYY-MM-DD-preview`.
   - **OpenAPI:** each `api-version` is a separate spec in the `azure-rest-api-specs` repository, under a `preview/` or `stable/` folder.
   - **Request headers:** none for the level; the level is in `api-version`.
   - **Response headers:** `azure-deprecating: <description> will retire on <date> (<url>)` when an operation will stop working. An unknown `api-version` returns `400` with `UnsupportedApiVersionValue`.
3. **How to enable:**
   - The client selects a `-preview` `api-version`.
   - Many preview features also need the subscription to register them: `az feature register --name <feature> --namespace <provider>`, then `az provider register --namespace <provider>`. The REST resource is `Microsoft.Features/providers/{provider}/features/{feature}`.
   - Some registrations stay `Pending` until the product team approves them.
   - The guidelines require a preview to go GA or be removed within one year.

### 4. Microsoft Graph

1. **Vendor, service:** Microsoft, Microsoft Graph.
2. **Example:**
   - **URL:** `GET https://graph.microsoft.com/beta/{resource}`, next to `https://graph.microsoft.com/v1.0/{resource}`.
   - **OpenAPI:** separate metadata and OpenAPI descriptions per endpoint (`beta`, `v1.0`). Docs label beta-only behaviour "(preview)".
   - **Request headers:** none for the level.
   - **Response headers:** none documented for the level.
3. **How to enable:** nothing to enable. Microsoft says to "Expect breaking changes and deprecation of APIs in the beta version" and that beta use in production is not supported.

### 5. Amazon Web Services

1. **Vendor, service:** Amazon, all AWS services.
2. **Example:**
   - **URL:** the service endpoint is unchanged. AWS API versions are dates and carry no level.
   - **OpenAPI:** none; AWS publishes Smithy service models. The level is not part of the protocol.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the account signs up for the preview, or AWS allow-lists it. The AWS Service Terms (§2) cover anything labelled "beta", "preview", "pre-release" or "experimental": AWS may change or end it at any time, SLAs do not apply, and access ends automatically at GA.

### 6. Stripe

1. **Vendor, service:** Stripe, Stripe API.
2. **Example:**
   - **URL:** unchanged, for example `https://api.stripe.com/v1/...`.
   - **OpenAPI:** Stripe publishes separate preview specs and preview SDK builds (`-beta.N` for public preview, `-alpha.N` for private preview).
   - **Request headers:** `Stripe-Version: YYYY-MM-DD.preview` selects the public preview channel. Some previews also need a feature name and version, for example `Stripe-Version: YYYY-MM-DD.preview; feature_beta=v3`.
   - **Response headers:** none documented for the level.
3. **How to enable:**
   - Public preview: the client sends the preview `Stripe-Version`, usually through a preview SDK.
   - Private preview: Stripe must invite the account first; "access to specific private preview API features may require separate approval."

### 7. GitHub REST API

1. **Vendor, service:** GitHub, REST API.
2. **Example:**
   - **URL:** unchanged, `https://api.github.com/...`.
   - **OpenAPI:** the public GitHub OpenAPI description marks operations with an `x-github` extension. Preview status is shown in the REST docs as "public preview".
   - **Request headers:** `X-GitHub-Api-Version: YYYY-MM-DD` selects the API version. Before date-based versions, previews were selected with media types such as `Accept: application/vnd.github.<name>-preview+json`.
   - **Response headers:** `Deprecation` and `Sunset` while an API version is closing down. A retired version returns `410 Gone`.
3. **How to enable:** today, nothing: public preview endpoints are callable and labelled in the docs. Previously the client opted in with the preview media type.

### 8. Shopify Admin API

1. **Vendor, service:** Shopify, Admin GraphQL and REST APIs.
2. **Example:**
   - **URL:** `https://{shop}.myshopify.com/admin/api/unstable/graphql.json`, next to `.../admin/api/YYYY-MM/graphql.json`.
   - **OpenAPI:** none; the level is the version name.
   - **Request headers:** none for the level.
   - **Response headers:** `X-Shopify-API-Version` reports the version that served the request, which may differ from the requested one if Shopify fell forward.
3. **How to enable:** the client selects `unstable` ("Features can be added or removed at any time") or the release candidate, which "may include backwards-incompatible changes." Stable versions ship quarterly.

### 9. Twilio

1. **Vendor, service:** Twilio, REST APIs (Messaging, Verify and others).
2. **Example:**
   - **URL:** unchanged within a product version, for example `https://verify.twilio.com/v2/...`. Some early products live on the `preview.twilio.com` domain.
   - **OpenAPI** (abridged, twilio-oai):

     ```yaml
     paths:
       /v3/ShortCodes/{IsoCountryCode}/{ShortCode}:
         get:
           x-maturity:
             - Beta    # changed to GA in October 2026
     ```

   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** nothing, for most Beta operations. Promotion is a spec change ("maturity changed from beta to ga"). Some private betas are enabled per account.

### 10. Atlassian Jira Cloud and Jira Service Management

1. **Vendor, service:** Atlassian, Jira Cloud platform REST API v3 and Jira Service Management REST API.
2. **Example:**
   - **URL:** unchanged, for example `https://{site}.atlassian.net/rest/api/3/task/{taskId}`.
   - **OpenAPI** (abridged, Jira Cloud platform spec):

     ```json
     "/rest/api/3/project/{projectIdOrKey}/delete": {
       "post": { "x-experimental": true, "x-atlassian-connect-scope": "PROJECT_ADMIN" }
     }
     ```

   - **Request headers:** Jira Service Management requires `X-ExperimentalApi: opt-in` for experimental operations; without it "the request will not be processed."
   - **Response headers:** none documented.
3. **How to enable:** Jira platform experimental operations are callable without a flag, and "may change without notice." Jira Service Management experimental operations need the request header; once an operation leaves the experimental phase the header is no longer checked.

### 11. Okta Management API

1. **Vendor, service:** Okta, Management API.
2. **Example:**
   - **URL:** unchanged, `https://{org}.okta.com/api/v1/...`.
   - **OpenAPI:** no lifecycle extension documented. The docs mark Beta and Early Access APIs with icons.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:**
   - Beta is available only in preview orgs, never in production orgs.
   - Early Access is opted into per org: Admin Console **Settings > Features**, the Features API (`POST /api/v1/features/{featureId}/{lifecycle}`), or Okta Support.
   - Open Betas can be enabled through the API; closed Betas need Support.

### 12. OpenAI API

1. **Vendor, service:** OpenAI, OpenAI API (Assistants API v2, now deprecated).
2. **Example:**
   - **URL:** `POST https://api.openai.com/v1/assistants`.
   - **OpenAPI:** beta operations sit under the SDK's `beta` namespace; the public OpenAPI spec has no separate level field.
   - **Request headers:** `OpenAI-Beta: assistants=v2`, required on every Assistants, Threads and Runs call.
   - **Response headers:** none documented for the level.
3. **How to enable:** the client sends the header. The official SDKs add it automatically in `client.beta.*`.

### 13. Anthropic Claude API

1. **Vendor, service:** Anthropic, Claude API.
2. **Example:**
   - **URL:** `POST https://api.anthropic.com/v1/messages`.
   - **OpenAPI:** beta operations and fields sit under the SDK's `beta` namespace.
   - **Request headers:** `anthropic-version: YYYY-MM-DD` plus `anthropic-beta: <feature-name-YYYY-MM-DD>`. Several betas are comma-separated, or the header is repeated. Some endpoints need an endpoint-specific beta header on every request.
   - **Response headers:** none documented for the level. An unknown beta name, or one the organization has no access to, returns `400 invalid_request_error`.
3. **How to enable:** the client sends the header, usually through `client.beta.*` in the SDK. Betas "may have breaking changes with notice" and can be removed.

## Open source projects

### 14. Kubernetes

1. **Vendor, service:** CNCF, Kubernetes API server.
2. **Example:**
   - **URL:** `GET /apis/batch/v2alpha1/...` or `GET /apis/storage.k8s.io/v1beta1/csistoragecapacities`.
   - **OpenAPI:** one schema per group and version; no maturity extension. The level is in the version name.
   - **Request headers:** none for the level.
   - **Response headers:** a deprecated API version returns a `Warning: 299 - "<group>/<version> <Kind> is deprecated in vX.Y+, unavailable in vX.Z+; use <replacement>"` header.
3. **How to enable:** the cluster operator. Alpha and Beta API versions "must be explicitly enabled in the kube-apiserver configuration": `--runtime-config=batch/v2alpha1` or `--runtime-config=storage.k8s.io/v1beta1/csistoragecapacities`, then restart the API server and controller manager. Alpha and Beta behaviour inside an API uses `--feature-gates=<Gate>=true`. Beta APIs introduced before 1.22 stayed on by default.

### 15. Grafana

1. **Vendor, service:** Grafana Labs, Grafana app-platform HTTP API (`/apis`).
2. **Example:**
   - **URL:** `PUT /apis/dashboard.grafana.app/v2beta1/namespaces/default/dashboards/{uid}`. The pattern is `/apis/<group>/<version>/namespaces/<namespace>/<resource>`, Kubernetes style.
   - **OpenAPI:** one schema per group and version, Kubernetes style.
   - **Request headers:** none for the level.
   - **Response headers:** none documented for the level. The legacy `/api/dashboards/db` route logs a deprecation warning.
3. **How to enable:** the operator, through feature toggles in `grafana.ini` (`[feature_toggles] enable = ...`). "Alpha versions should not be served unless explicitly enabled by a feature flag." Beta versions avoid schema breaks; a schema break needs a new Beta version (`v1beta2`). Grafana 13.2 serves `v2` next to `v2beta1`, `v2alpha1`, `v1`, `v1beta1` and `v0alpha1`.

### 16. Dapr

1. **Vendor, service:** CNCF, Dapr sidecar HTTP API.
2. **Example:**
   - **URL:** `POST http://localhost:3500/v1.0-alpha1/lock/{storeName}`, next to stable `/v1.0/...`. Beta APIs use `/v1.0-beta1/`.
   - **OpenAPI:** none; the level is in the path.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the alpha endpoints listed on the Alpha and Beta APIs page document no flag. Preview features are enabled per application by the operator in a `Configuration` resource:

   ```yaml
   apiVersion: dapr.io/v1alpha1
   kind: Configuration
   spec:
     features:
       - name: <PreviewFeature>
         enabled: true
   ```

   `GET /v1.0/metadata` lists the enabled features.

### 17. OpenTelemetry (OTLP)

1. **Vendor, service:** CNCF, OpenTelemetry Protocol, Profiles signal.
2. **Example:**
   - **URL:** `POST /v1development/profiles` (OTLP/HTTP). Protobuf package `opentelemetry.proto.collector.profiles.v1development`.
   - **OpenAPI:** none; OTLP is defined in protobuf.
   - **Request headers:** `OTLP-Profiles-Development-Version: <version>` (OTLP/HTTP) or `otlp-profiles-development-version` metadata (OTLP/gRPC). It "MUST be removed when switching from v1development to v1."
   - **Response headers:** none documented.
3. **How to enable:** the client and the server both implement the development package. New signals "MUST reside in a v1development package" until release candidate, when `v1` appears.

### 18. Elasticsearch

1. **Vendor, service:** Elastic, Elasticsearch REST API.
2. **Example:**
   - **URL:** unchanged, `https://{host}:9200/...`.
   - **OpenAPI:** the published OpenAPI marks operations with `x-state`, for example `x-state: "Experimental; Added in 2.3.0"`. The source specification uses `@availability stack since=9.7.0 stability=tech_preview` (values `stable`, `beta`, `experimental`, `tech_preview`).
   - **Request headers:** none for the level.
   - **Response headers:** none documented for the level.
3. **How to enable:** mostly nothing; the operation is callable and labelled. Some operations are behind a feature flag (`visibility=feature_flag feature_flag=<name>` in the spec).

### 19. Keycloak

1. **Vendor, service:** CNCF, Keycloak server and Admin REST API.
2. **Example:**
   - **URL:** the Admin REST API under `/admin/realms/...`. The preview feature `client-admin-api:v2` adds Client Admin API v2.
   - **OpenAPI:** none documented for the level.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the operator at build time: `bin/kc.sh build --features="client-admin-api:v2"`, or `--features=preview` for all preview features. A versioned name such as `token-exchange:v1` pins that feature version. Preview features are off by default and "not recommended for use in production."

### 20. GitLab

1. **Vendor, service:** GitLab, REST API v4 and GraphQL API.
2. **Example:**
   - **URL:** REST `https://{host}/api/v4/...`; GraphQL `https://{host}/api/graphql`.
   - **OpenAPI:** none for the level. The GraphQL reference shows experimental fields as "Introduced in GitLab X.Y. **Status**: Experiment."
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** Experiment and Beta "must be disabled by default and require explicit opt-in" by an instance administrator, group owner or user. On self-managed instances, administrators toggle feature flags, for example through the Features API (`POST /api/v4/features/{name}`).

### 21. Prometheus

1. **Vendor, service:** CNCF, Prometheus HTTP API.
2. **Example:**
   - **URL:** `/api/v1/...`. The `search-api` feature adds experimental search endpoints. `metadata-default-time-range` changes `/api/v1/series` and `/api/v1/labels` to apply a 1h default range.
   - **OpenAPI:** none; the HTTP API docs label experimental endpoints.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the operator: `prometheus --enable-feature=search-api,metadata-default-time-range`. Experimental features are off by default.

### 22. Istio

1. **Vendor, service:** CNCF, Istio custom resources served by the Kubernetes API.
2. **Example:**
   - **URL:** `GET /apis/networking.istio.io/v1alpha3/namespaces/{ns}/envoyfilters`, next to `/apis/networking.istio.io/v1/...`. Experimental versions contain `dev` (`v1dev1`).
   - **OpenAPI:** one CRD schema per version; no maturity field. The level is in the version name.
   - **Request headers:** none for the level.
   - **Response headers:** none specific to Istio; Kubernetes' deprecation `Warning` applies.
3. **How to enable:** the operator. Alpha "requires explicit user action to use": a flag, a config resource, an install action or an API call. Experimental needs "an explicit flag to enable" and may not ship in a release at all. Beta is "Enabled by default".

### 23. Kubernetes Gateway API

1. **Vendor, service:** Kubernetes SIG Network, Gateway API custom resources.
2. **Example:**
   - **URL:** `GET /apis/gateway.networking.k8s.io/v1alpha2/namespaces/{ns}/tlsroutes`, next to `/apis/gateway.networking.k8s.io/v1/...`.
   - **API description:** each CRD carries `gateway.networking.k8s.io/channel: standard|experimental` and `gateway.networking.k8s.io/bundle-version`. Experimental fields carry a `+experimental` marker in Go and are left out of the standard CRDs.
   - **Request headers:** none for the level.
   - **Response headers:** none specific; Kubernetes' deprecation `Warning` applies.
3. **How to enable:** the operator installs `experimental-install.yaml` instead of `standard-install.yaml`. The Experimental channel contains everything in Standard "plus Alpha level API resources and experimental fields". A `safe-upgrades` admission policy blocks installing experimental CRDs over standard ones by accident.

### 24. Envoy

1. **Vendor, service:** CNCF, Envoy xDS and admin APIs (protobuf).
2. **Example:**
   - **URL:** the admin API `http://{host}:9901/...` and xDS packages such as `envoy.admin.v3alpha`. Breaking changes are allowed in any `vNalpha` package.
   - **API description:** `option (xds.annotations.v3.file_status).work_in_progress = true;` on a file, with `message_status` and `field_status` for messages and fields. Each extension also has a `status` of `stable`, `alpha` or `wip` in `extensions_metadata.yaml`.
   - **Request headers:** none for the level.
   - **Response headers:** none. Envoy logs a warning when a configuration uses a work-in-progress file, message or field.
3. **How to enable:** WIP fields need no flag; they are accepted with a warning. Contrib extensions, which "generally should use v3alpha", ship only in the separate contrib build of Envoy.

### 25. etcd

1. **Vendor, service:** CNCF, etcd gRPC API and its gRPC gateway (JSON over HTTP).
2. **Example:**
   - **URL:** the gateway moved from `/v3alpha/*` (3.2 and earlier) to `/v3beta/*` (3.3) to `/v3/*` (3.4). From 3.5, "gRPC gateway only supports /v3 endpoint".
   - **OpenAPI:** the gateway swagger per version; no maturity field.
   - **Request headers:** none for the level.
   - **Response headers:** none documented. During 3.3, `/v3alpha` requests were redirected to `/v3beta`.
3. **How to enable:** today, server features rather than endpoints carry the level. Since 3.6 the operator uses `--feature-gates=<Gate>=true` or `feature-gates:` in the config file; `AllAlpha` and `AllBeta` default to false. These gates replace the old `--experimental-*` flags.

### 26. OpenSearch

1. **Vendor, service:** OpenSearch Software Foundation, OpenSearch REST API.
2. **Example:**
   - **URL:** unchanged, `https://{host}:9200/...`.
   - **OpenAPI:** none documented for the level.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the operator, at node start: `opensearch.experimental.feature.<feature_name>.enabled: true` in `opensearch.yml`, or `-Dopensearch.experimental.feature.<feature_name>.enabled=true` in `OPENSEARCH_JAVA_OPTS`. Some features also need a dynamic cluster setting afterwards. Experimental features are "not recommended for use in a production environment".

### 27. Apache Airflow

1. **Vendor, service:** Apache Software Foundation, Airflow REST API.
2. **Example:**
   - **URL:** `POST /api/experimental/dags/{dag_id}/dag_runs`, next to the stable `/api/v1/...`.
   - **OpenAPI:** the stable API has one; the experimental API had none.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the operator. Since Airflow 2.0 the experimental API "is disabled by default"; set `[api] enable_experimental_api = True` (or `AIRFLOW__API__ENABLE_EXPERIMENTAL_API`). Once the stable API existed, Airflow renamed it the "Deprecated REST API": the experimental API was never promoted, only replaced.

### 28. Matrix and Synapse

1. **Vendor, service:** The Matrix.org Foundation, Matrix Client-Server API; Element, Synapse homeserver.
2. **Example:**
   - **URL:** `GET /_matrix/client/unstable/org.matrix.msc1763/retention/configuration`, next to stable `/_matrix/client/v3/...`. The spec says unstable endpoints "MUST use /unstable as the endpoint version and a vendor prefix".
   - **API description:** each unstable feature belongs to a spec change proposal (MSC). `GET /_matrix/client/versions` lists enabled ones in its body: `"unstable_features": {"org.matrix.msc1763": true}`.
   - **Request headers:** none for the level.
   - **Response headers:** none; discovery is in the `/versions` body.
3. **How to enable:** the operator, in Synapse's `experimental_features` configuration, for example `msc1763_enabled: true`. Synapse experimental features "are disabled by default and must be explicitly enabled". Stable endpoints may not be used before the proposal is accepted.

### 29. Docker Engine (Moby)

1. **Vendor, service:** Docker, Docker Engine API (Moby).
2. **Example:**
   - **URL:** `/v{api-version}/...`, for example `/v1.47/containers/json`. The version is the API version, not a level.
   - **OpenAPI:** `api/swagger.yaml`; experimental parameters are flagged only in their description text ("Experimental release only").
   - **Request headers:** none for the level.
   - **Response headers:** `GET /_ping` returns `Docker-Experimental: true|false` and `API-Version`, so a client can detect experimental mode.
3. **How to enable:** the operator: `dockerd --experimental` or `"experimental": true` in `daemon.json`. Before Docker 1.13, experimental features needed a separate experimental build.

### 30. Traefik

1. **Vendor, service:** Traefik Labs, Traefik Proxy.
2. **Example:**
   - **URL:** the API and dashboard under `/api/...` are unchanged; experimental features are providers and plugins, not endpoints.
   - **OpenAPI:** none for the level.
   - **Request headers:** none for the level.
   - **Response headers:** none documented.
3. **How to enable:** the operator, in the static configuration's `experimental` section, for example `experimental.fastproxy`, `experimental.otlplogs`, `experimental.knative` or `experimental.plugins.<name>`. All default to off.

## Summary by category

"Of" counts only the projects where the category can apply:

- Rows 1–4 apply to all 30 projects.
- Rows 5–8 apply to the 16 projects that customers run themselves: 14–16 and 18–30. SaaS-only vendors (1–13) and the OTLP protocol (17) have no build or configuration for the customer to change.
- Experimental, Development and "unstable" levels count as Alpha; Preview counts as Beta.

| # | Category | How many | Example #1 | Example #2 | Example #3 |
|---|---|---|---|---|---|
| 1 | Mark Alpha/Beta in the OpenAPI (or proto/CRD) spec | 6 of 30 | Twilio (`x-maturity: [Beta]`) | Atlassian Jira (`x-experimental: true`) | Elasticsearch (`x-state: "Experimental; ..."`) |
| 2 | Encode maturity in the URL (path, version segment or query) | 14 of 30 | Kubernetes (`/apis/batch/v2alpha1/...`) | Microsoft Graph (`/beta/...`) | Azure (`?api-version=YYYY-MM-DD-preview`) |
| 3 | Require a custom request header to access the API | 5 of 30 | Anthropic (`anthropic-beta: <feature>`) | OpenAI (`OpenAI-Beta: assistants=v2`) | Atlassian JSM (`X-ExperimentalApi: opt-in`) |
| 4 | Send specific response headers | 5 of 30 | Kubernetes (`Warning: 299 - "... is deprecated ..."`) | Shopify (`X-Shopify-API-Version`) | Docker (`Docker-Experimental` on `/_ping`) |
| 5 | Alpha is not built in (needs a different build, image or bundle) | 4 of 16 | Keycloak (`kc.sh build --features=...`) | Gateway API (`experimental-install.yaml`) | Envoy (contrib build) |
| 6 | Beta is not built in (needs a different build, image or bundle) | 1 of 16 | Keycloak (preview features need `kc.sh build`) | none | none |
| 7 | Alpha requires a config option | 12 of 16 | Kubernetes (`--runtime-config`, `--feature-gates`) | Prometheus (`--enable-feature=...`) | Synapse (`experimental_features`) |
| 8 | Beta requires a config option | 3 of 16 | Kubernetes (new Beta APIs off by default, KEP-3136) | Grafana (Beta versions off by default) | GitLab (Beta needs explicit opt-in) |

Counted projects:

1. **Spec marker:** Google Cloud (visibility labels), Twilio, Atlassian Jira, Elasticsearch, Envoy, Gateway API.
2. **URL:** Google Cloud, Gemini, Azure, Microsoft Graph, Shopify, Kubernetes, Grafana, Dapr, OpenTelemetry, Istio, Gateway API, etcd (before 3.5), Airflow, Matrix.
3. **Request header required:** Stripe, Atlassian JSM, OpenAI, Anthropic, OpenTelemetry. GitHub required preview media types in the past. Google accepts `X-Goog-Visibilities` but grants access per project, so it is not counted.
4. **Response headers:** Kubernetes, Shopify, Docker, Azure (`azure-deprecating`), GitHub (`Deprecation`, `Sunset`). Only Docker's header is about an experimental level; the others signal versions or deprecation. Matrix reports unstable features in the `/versions` body instead.
5. **Alpha not built in:** Keycloak, Gateway API, Envoy (contrib), Istio (Experimental may not ship). Docker belonged here before 1.13.
6. **Beta not built in:** Keycloak.
7. **Alpha config option:** Kubernetes, Grafana, Dapr (preview features), Prometheus, GitLab, Istio, etcd, OpenSearch, Airflow, Synapse, Docker, Traefik.
8. **Beta config option:** Kubernetes, Grafana, GitLab.

One more category matters for SaaS vendors: **the vendor enables the API per customer** (account, subscription, org or project). That applies to 7 of the 13 vendor services: Google Cloud, Azure, AWS, Okta, Stripe (private preview), Twilio (private betas), Anthropic (some betas).

## Sources

- Google: [AIP-181](https://google.aip.dev/181), [AIP-185](https://google.aip.dev/185)
- Microsoft: [Azure REST API guidelines](https://github.com/microsoft/api-guidelines/blob/vNext/azure/Guidelines.md), [Azure preview features](https://learn.microsoft.com/en-us/azure/azure-resource-manager/management/preview-features), [Microsoft Graph versioning](https://learn.microsoft.com/en-us/graph/versioning-and-support)
- AWS: [AWS Service Terms §2](https://aws.amazon.com/service-terms/)
- Stripe: [SDK versioning and preview channels](https://docs.stripe.com/sdks/versioning), [stripe-python README](https://github.com/stripe/stripe-python)
- GitHub: [API versions](https://docs.github.com/en/rest/about-the-rest-api/api-versions)
- Shopify: [API versioning](https://shopify.dev/docs/api/usage/versioning)
- Twilio: [twilio-oai](https://github.com/twilio/twilio-oai), [twilio-cli-core#340](https://github.com/twilio/twilio-cli-core/pull/340)
- Atlassian: [JSM Cloud REST API](https://developer.atlassian.com/cloud/jira/service-desk/rest/intro/), [x-experimental analysis](https://github.com/alchemy-run/distilled/pull/1540), [spec example](https://github.com/abap-openapi/abap-openapi/issues/245)
- Okta: [Release lifecycle](https://developer.okta.com/docs/api/openapi/okta-management/guides/release-lifecycle), [Feature lifecycle management](https://developer.okta.com/docs/concepts/feature-lifecycle-management/), [Enable self-service features](https://help.okta.com/en-us/Content/Topics/Security/manage-EA-and-beta-features.htm)
- OpenAI: [Create assistant](https://developers.openai.com/api/reference/resources/beta/subresources/assistants/methods/create/)
- Anthropic: [Beta headers](https://platform.claude.com/docs/en/api/beta-headers)
- Kubernetes: [API overview and versioning](https://kubernetes.io/docs/reference/using-api/), [Deprecation policy](https://kubernetes.io/docs/reference/using-api/deprecation-policy/)
- Grafana: [App-platform HTTP API](https://grafana.com/docs/grafana/latest/developer-resources/api-reference/http-api/apis/), [Feature toggles](https://grafana.com/docs/grafana/latest/setup-grafana/configure-grafana/feature-toggles/), [Dashboard HTTP API](https://grafana.com/docs/grafana-cloud/learn-and-build/developer-resources/api-reference/http-api/dashboard/)
- Dapr: [Alpha and Beta APIs](https://docs.dapr.io/operations/support/alpha-beta-apis/), [Preview features](https://docs.dapr.io/operations/configuration/preview-features/)
- OpenTelemetry: [OTLP specification](https://opentelemetry.io/docs/specs/otlp/), [opentelemetry-proto CONTRIBUTING](https://raw.githubusercontent.com/open-telemetry/opentelemetry-proto/HEAD/CONTRIBUTING.md)
- Elastic: [Adding a new API to the specification](https://github.com/elastic/elasticsearch-specification/blob/main/docs/add-new-api.md), [Beta and Experimental operations](https://github.com/alchemy-run/distilled/pull/1536)
- Keycloak: [Enabling and disabling features](https://www.keycloak.org/server/features)
- GitLab: [Development stages support](https://docs.gitlab.com/policy/development_stages_support/), [GraphQL queries reference](https://docs.gitlab.com/api/graphql/reference/queries/)
- Prometheus: [Feature flags](https://prometheus.io/docs/prometheus/latest/feature_flags/)
- Istio: [Feature stages](https://istio.io/latest/docs/releases/feature-stages/)
- Gateway API: [Versioning](https://gateway-api.sigs.k8s.io/docs/concepts/versioning/), [GEP-922](https://gateway-api.sigs.k8s.io/geps/gep-922/)
- Envoy: [API versioning](https://github.com/envoyproxy/envoy/blob/main/api/API_VERSIONING.md), [Extension policy](https://github.com/envoyproxy/envoy/blob/main/EXTENSION_POLICY.md)
- etcd: [Why gRPC gateway](https://etcd.io/docs/v3.5/dev-guide/api_grpc_gateway/), [Upgrade 3.4 to 3.5](https://etcd.io/docs/v3.3/upgrades/upgrade_3_5/), [Feature gates](https://etcd.io/docs/v3.6/feature-gates/)
- OpenSearch: [Experimental feature flags](https://docs.opensearch.org/latest/install-and-configure/configuring-opensearch/experimental/)
- Airflow: [Deprecated REST API](https://airflow.apache.org/docs/apache-airflow/2.9.3/deprecated-rest-api-ref.html)
- Matrix: [Spec change proposals](https://spec.matrix.org/proposals/), [Synapse experimental features](https://matrix-org.github.io/synapse/latest/development/experimental_features.html), [Synapse changelog](https://github.com/element-hq/synapse/blob/develop/CHANGES.md)
- Docker: [dockerd reference](https://docs.docker.com/reference/cli/dockerd/)
- Traefik: [Configuration options](https://doc.traefik.io/traefik/reference/install-configuration/configuration-options/)
- Standards: [RFC 9745](https://www.rfc-editor.org/rfc/rfc9745), [RFC 8594](https://www.rfc-editor.org/rfc/rfc8594)
