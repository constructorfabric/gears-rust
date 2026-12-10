# Implementation Plan: AuthN Resolver — contracts, SDK cache, out-of-process (V1)

Source spec: `gears/system/authn-resolver/docs/SPEC.md`
Task details: `gears/system/authn-resolver/docs/todo.md`
Status: draft for review. Tracked with SPEC.md; changes go in their own docs commits.

## Overview

Move AuthN Resolver to `#[toolkit::contract]` (`AuthNResolverApi` + `AuthNResolverPluginBackend`), make
rejections results instead of errors, add a REST projection so the gear works out of process, and put a
bounded cache (inbound + S2S with refresh ahead of expiry) into the SDK's remote client. Plugins set reuse
policy through `CachePolicy`. All consumers and test doubles move to the new contract and a shared
`MockAuthNResolver`.

Five tasks. No task writes code that a later task replaces: every piece is written once in its final form. Task 5
is the recorded exception: it corrects S2S caching from Tasks 2–3 after the 2026-12-09 review, before merge.
Each task ends with the workspace building, its tests green, and a review with the user.

## Delivery

One PR (decided 2026-12-08), five tasks = five review checkpoints, commits crate by crate.

## Architecture Decisions

Decisions taken from the spec are not repeated here; these are the ones the plan adds or that the code
survey forced.

1. **Ordering rule: write once.** Plugins get their final policy in the same task as the contract (Task 2);
   the resolving client is created together with its cache (Task 3); the bearer bridge helper is written in
   Task 2 and reused by the remote bootstrap in Task 4. No shims, legacy adapters or placeholder behaviour.
   Cargo features and docs appear in the task that gives them working behaviour.
2. **`#[consumes]` lands with REST.** `#[consumes]` generates a call to
   `authn_resolver_sdk::AuthNResolverApiRestResolvingClient::new`, so consumer `consumes` declarations,
   `gear.gdl` `consume(...)` entries and the `rest-client` feature on consumer SDK deps are added in Task 3.
   In Task 2 consumers already use the new contract via ClientHub (with `deps = [authn_resolver]`, as today);
   Task 3 only adds declarations (plus the api-contracts gRPC gear, which also reads AuthN from its Hub view).
3. **`x-secctx-bin` v1 needs a DTO first.** Today `bin_codec` postcard-encodes `SecurityContext` itself, so
   adding `expires_at` would change the bytes. Task 1 captures golden bytes from `main`, introduces a private
   v1 DTO, and only then adds the field.
4. **Hashing through `toolkit_security::crypto`.** SHA-256 (`crypto::hash`) and HMAC-SHA-256 (`crypto::mac`)
   come from the FIPS-routed facade; `sha2`/`hmac` are banned by lint DE0708. No new external dependencies
   (`time`, `rand`, `humantime-serde`, `proptest`, `tracing-test` are workspace deps).
5. **Root-exported resolving client.** `#[rest_contract]` generates `rest::AuthNResolverApiRestResolvingClient`;
   the crate root exports a hand-written struct of the same name (`new(resolver, from, tuning)`,
   `with_options(..)`) = `CachedAuthNResolver` over the generated one — the types-registry pattern. No consumer
   needs `resolving_client = …`.
6. **REST routes served by a gear-owned `LocalClient`.** The resolver retains its `Service` in the existing
   `OnceLock<Arc<Service>>`. The `#[provides]` local factory is called without `self`, so the service reaches it
   through a Hub entry held only during wiring (types-registry `held_while`); `register_rest` reads the retained
   field (not `hub.get` as authz-resolver does). A `clients.provides` REST wiring for its own contract is refused at boot (copy of types-registry
   `refuse_remote_wiring`).
6a. **Remote errors are normalised by category in the SDK.** The generated client turns a non-Problem response
   into a `CanonicalError` carrying up to 200 bytes of the body, and by then it is indistinguishable from a
   canonical Problem. The SDK keeps the generated clients crate-private and exports sanitised wrappers under the
   conventional names (fixed-endpoint `AuthNResolverApiRestClient` for `#[provides]`, resolving client for
   `#[consumes]`); both rebuild every returned error from its category (and `retry_after`) with fixed text.
   No framework change. The resolver `Service` normalises backend errors too (allowlisted categories, else
   `Internal`), so in-process callers and the server's own logs get the same guarantee.
6b. **Rejections are logged as their own secret-free event.** Today denials surface as the resolver's
   `authn_resolver call failed` error event, which the event-broker cutover test matches on; Task 2 replaces it
   with a rejection event (operation + reason) and updates that test.
7. **`Cache-Control: no-store` through a sub-router layer.** Routes are registered into `axum::Router::new()`,
   layered, then merged. The OoP route policy comes from the operation specs, not the router; verified on the
   final OoP listener.
8. **Remote bootstrap placement (spec Open Question 7).** The only point after consumer-proxy wiring and before
   the middleware is attached is a gear lifecycle hook (`post_init`/`start`); composition factories and
   `RunOptions::with_clients` run before any gear. So the SDK provides `bearer::publish_bearer_authenticator(hub)`
   (also used by the resolver's own `init`), and the binary adds a small bridge gear with
   `#[consumes(AuthNResolverApi, from = "authn-resolver")]` that calls it in `post_init` (precedent:
   `test-flight-control-authn`). Register-if-absent keeps an explicitly injected authenticator first. Which
   binary hosts it: decided 2026-12-08 — a test worker variant of `cf-api-contracts-consumer` exercised by the new
   `authn_resolver` e2e suite (types-registry style), against the resolver in its own OoP process (`authn-resolver-oop`); production binaries unchanged (Task 4).
9. **Consumer acquisition.** settings-service is already lazy; mini-chat moves to lazy acquisition. api-gateway
   and orders keep acquisition in `init` (§7 exception, note in code): api-gateway fails fast at startup, and
   orders refuses startup when commercial identities are configured without a resolver — a tested guarantee.
   The local provider is guaranteed by `deps = [authn_resolver]`. `deps` lists are not changed. `gear.gdl`
   `consume(...)` entries go where a `gear.gdl` exists (orders has none).

## Dependency Graph

```
Task 1  ToolKit foundations
        (expires_at + bin v1 frozen, Timeout→DeadlineExceeded, neutral JSON rejections)
            │
            ▼
Task 2  Contract, plugins, consumers — in-process, final semantics, old API removed
            │
            ▼
Task 3  Out-of-process with the SDK cache
        (REST projection + hosting + HTTP surface, CachedAuthNResolver inbound + S2S,
         resolving client, consumer #[consumes])
            │
            ▼
Task 4  Remote topology, docs, final gate
        (bootstrap bridge, remote + equivalence suites, architecture docs)
            │
            ▼
Task 5  S2S cache by token digest
        (replace_token_sha256, optional plugin cache, no substitution on failure, margin on expiry only)
```

Inside Task 3, the REST part and the cache part are independent until the resolving client joins them;
they can be done in either order or by two sessions.

## Task List

Full task bodies (steps, acceptance criteria, verification, files) are in `todo.md`.

- [x] Task 1: ToolKit foundations
- [ ] Task 2: Contract, plugins, consumers (in-process, final semantics)
- [ ] Task 3: Out-of-process with the SDK cache
- [ ] Task 4: Remote topology, docs, final gate
- [ ] Task 5: S2S cache by token digest

Checkpoint after every task: `make check && make test` + review with the user. After Task 2 the contract and
model shapes are frozen before they go over the wire.

## Risks and Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Task 2 is large (~10 crates) and only its end state builds | High | Commit crate by crate (SDK → resolver → plugins → consumers); consumer tests keep their scenarios, only the double changes |
| Task 3 combines two hard parts (REST surface, cache state machine) | High | Independent until the resolving client; cache tested on a paused clock against the mock before wiring; port proven internals from `c62bc192f` by hunk |
| Generated REST routes cannot document `415`/`422`/`501`/`503` (only `standard_errors` + `413`) | Med | Decided: extend `toolkit` + `toolkit-contract-macros` in Task 1 |
| Gearbox `main` cannot load gears whose `#[toolkit::gear]` has `gts_publication(...)` (GBX0102), incl. the resolver and all AuthN plugins | Med | Decided: no Gearbox work now; those four gears are listed in the PR as not GDL-validated; consumers are checked against the baseline |
| Every embedded resolver would be advertised as `authn-resolver` once it serves REST (flight-control's is `accept_all`) | High | `rest.enabled` (default `false`) gates both routes and `advertised_in_directory()`; only the dedicated instance enables it; remote-role test in Task 3 |
| The new suite adds two binaries and several minutes; its process helpers duplicate `oop/conftest.py` | Low | Same pattern as the api-contracts OoP binaries; scenarios limited to the remote-only seams; copy kept, `oop` untouched |
| `Timeout` → `DeadlineExceeded` and neutral rejection text affect every contract / every route | Med | Task 1, before anything builds on them; workspace-wide test run and grep for old expectations |
| Sub-router `no-store` layer is new in the repo | Med | Tests on the final OoP listener with middleware, incl. `401` |
| OIDC exchange today caches before validating; retry helper retries `429`/`5xx` and drops bodies | Med | Task 2 moves the whole exchange under one per-key flight and gives the token POST its own retry rule |

## Decisions (2026-12-08)

- **OpenAPI statuses:** extend the framework — per-operation extra Problem statuses in `RestRouteOptions`
  (`toolkit`) and their use in the `#[rest_contract]` server codegen (`toolkit-contract-macros`); Task 1.
- **GDL validation:** Gearbox (`gearbox validate --root .`, installed from `~/dev/gearbox`). Acceptance: no
  diagnostics for the AuthN gears and the AuthN consumers beyond the recorded baseline (30 errors / 13 warnings on
  `7ff69dfc4`, none from this work). Gearbox `main` rejects `gts_publication(...)` in `#[toolkit::gear]` (GBX0102,
  25 gears incl. the resolver and all AuthN plugins), so those gears are covered only once gearbox parses it.
  Useful today: GBX0215 (ClientHub lookup without `#[consumes]`), GBX0211 (two-gear api-contracts package needs
  `attr = "..."`).
- **Remote bootstrap and e2e:** committed e2e in a new self-managed suite `authn_resolver`, written in the
  types-registry style (scenario docs with IDs, scenario-bound tests, whole-response assertions) — the resolver in its own OoP process
  (`authn-resolver-oop` bin in `cf-gears-authn-resolver`) and a worker variant of `cf-api-contracts-consumer` without
  a local resolver, using the bridge gear; the broker and other production binaries are unchanged.
- **Delivery:** one PR.
- **`SecurityContext.expires_at`:** `Option<time::UtcDateTime>`; the builder setter takes `UtcDateTime` and stays
  infallible; callers convert (`checked_to_utc()`, `UtcDateTime::from_unix_timestamp()`) where the value arises;
  `SecurityContextBuildError` becomes `#[non_exhaustive]` with a new variant for a year outside `0..=9999`
  (checked in `build()`; review round 2). SPEC §2 updated.
- **JSON rejections:** `body` + failure kind for every data error; no field names, paths or input values. Naming
  declared fields is a separate ToolKit improvement. SPEC §3/§6.1 updated.
- **Wire result shape:** the security-context DTO is `WireSecurityContext`, wire field `security_context`
  (`principal` stays reserved for ADR-0005 `VerifiedPrincipal`, not implemented yet); `cache.max_age_ms` kept.
  SPEC §2/§6.1 updated.
- **`access_token` on `AuthenticationResult`:** optional, from day one, for future API keys exchanged by the
  plugin; downstream uses it instead of the presented token. Current plugins return `None`. SPEC §2/§6.1 updated.
- **S2S helper:** `ClientCredentialsConfig` + `ServiceCredentials::security_context()` in the SDK (Task 2);
  callers exchange on every use and keep no token; mini-chat migrates to it; README guidance in Task 3.
  SPEC §2 updated.
- **Downstream `401` on an S2S token:** compare-and-refresh instead of a time window (review round 3):
  `ClientCredentialsRequest.rejected_access_token` + `ServiceCredentials::refreshed_security_context(&rejected)`;
  the SDK cache and the OIDC cache return a distinct live token or issue (bound as in SPEC §2: one issuance per
  rejected token while a distinct successful replacement remains current and reusable); plain `fresh`
  always issues. One retry, only for a bearer rejection on that hop. No production adopter in this change
  (mini-chat keeps Deferred). SPEC §2/§4/§5/§6.1 updated.
- **S2S background refresh is a plain call** — superseded by the next item. (2026-12-09; main production topology = remote resolver serving many
  pods): the SDK background refresh sends `fresh=false`, and the OIDC token cache serves plain calls only before an
  entry's refresh point (70–80% of its stored lifetime), past it issuing one shared replacement. With `fresh=true`
  every consumer issued its own token each cycle and the plugin cache was shared only on a cold start. Cache levels,
  the contract and compare-and-refresh are unchanged. SPEC §4/§5/tests/acceptance 4 updated.
- **S2S cache by token digest** (2026-12-09, after three codex reviews; supersedes the previous item; Task 5).
  Main production topology: a remote resolver (a few replicas) serving tens of consumer pods; a plugin may have no
  cache and no background work. Defects of the plain-call design: the SDK window and the plugin refresh point are
  independent, so short-lived tokens cause repeated resolver calls; OIDC handed out the old token for a failed
  issuance, masking errors; `rejected_access_token` put a bearer on the wire where a digest suffices. Decision: one
  wire predicate `replace_token_sha256` (SHA-256 of the exact bearer bytes, 43 unpadded base64url characters) means
  "issue a new token if this one is still current"; the SDK sends it for background refresh and for the `401` path
  (`.replacing(&token)` replaces `.after_rejection`); the OIDC cache drops its refresh point, compares digests under
  the per-key lock, keeps the entry on an error and removes it on `Rejected`; the plugin cache is optional and
  `CachePolicy` is permission to reuse; the SDK margin applies to `expires_at` only. Rejected: S2S cache only in
  `ServiceCredentials` (no cross-pod sharing), plugin-owned renewal (breaks the cacheless-plugin rule), a
  `min_validity` floor (leaks into every hit, conflicts with compare-and-refresh), a plugin-issued opaque tag (not
  recoverable from the bearer after a `401`, differs across replicas). Deferred: issuance rate limit, cold-pod floor
  for short-lived tokens. SPEC §2/§3/§4/§5/§6.1/tests/criteria 3–4/Deferred updated.
- **settings-service:** declares `#[consumes]` (option a); without a local provider its readiness requires directory
  resolution of an `authn-resolver` endpoint (an embedded `rest.enabled: false` resolver still satisfies the local binding),
  documented in its DESIGN/README.

## Codex review round 2 (2026-12-08) — agreed

- Remote AuthN role is explicit: `rest.enabled` (default `false`) gates routes and directory advertisement; e2e
  resolves through the directory (no static pin) and covers `/readyz` before first resolution.
- OIDC exchange keeps the existing S2S mapper for identity and scopes; the response `scope` override is dropped;
  first-party narrowing documented as unsupported (Deferred).
- Error normalisation at both boundaries: resolver `Service` (allowlist, else `Internal`) and SDK (every remote
  error rebuilt from category + retry hint).
- Nil subject/tenant UUID in a success → `Internal`; `expires_at` year range checked in `build()`; unrepresentable
  `exp` → `Rejected(invalid)` inbound, `Internal` on exchange.
- Inbound cache: storage full → deliver without storing; refuse only when in-flight capacity is exhausted.
- JSON data errors share one fixed description; signing-key removal window documented per operation.
- Step-up refuses results with `access_token`; mini-chat keeps `${VAR}` expansion; e2e worker route reports its
  own context, run guards prevent an all-skipped pass.

## Decisions after review round 2 (2026-12-08)

- **Gateway proxy forwards the effective bearer:** yes, in Task 2 (ToolKit change in `libs/toolkit-gateway`).
- **Contract-client redirects:** left as they are (no ToolKit change). The SPEC keeps the narrowed guarantee: one
  SDK attempt per call; a single HTTP POST only where redirects are disabled (the OIDC token client).
- **Gearbox:** nothing for now. The resolver and its three plugins are recorded in the PR as not GDL-validated
  (Gearbox cannot load `gts_publication(...)` gears); consumers are still checked against the baseline.

## Open Questions

None.
