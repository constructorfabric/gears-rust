# Control-to-test map

This map lists, for **authentication**, **authorization**, **input validation**, **output
encoding** and **encryption**, the tests that verify each control and the CI trigger that
runs them when the related code changes. The controls themselves are described in
[SECURITY.md](SECURITY.md); this page answers which tests prove each control and when
those tests run.

Every test in the map is change-triggered: the **Runs when** column names the workflow and
the change-detection filter that gates it. A row's tests run on exactly the changes its
filter selects — the section below explains how those filters are declared, so each row
can be checked against the workflow that carries it. The rows name controls and tests;
they make no claim beyond what the linked test asserts.

## How triggers are decided

Two mechanisms decide whether a test runs for a change:

- **Path filters.** The [CI workflow](../../.github/workflows/ci.yml) declares a
  change-detection job that classifies the changed paths into filter keys — among them
  `rust` (any `*.rs` source, manifest, lockfile or build file), `fips` (the cryptographic
  and FIPS-consumer crates the FIPS matrix builds and tests), `magika` (the file-parser
  gear), `deps` (manifests and the lockfile) and `ci` (the workflow and action
  definitions themselves) — and gates each job on those keys. A workflow-level
  `paths-ignore` skips the whole CI workflow for changes that touch only `**/*.md` and
  `docs/**`.
- **Workflow triggers.** The [E2E workflow](../../.github/workflows/e2e.yml) runs its
  suite steps on every pull request whose paths are not all inside its `paths-ignore`
  (`**/*.md`, `docs/**`, `guidelines/**`), and again nightly on `main`; its Docker-image
  lane runs nightly, on dispatch, and on pull requests that touch the Docker lane or the
  workspace pins. [CodeQL](../../.github/workflows/codeql.yml)
  runs on every pull request and nightly; [ClusterFuzzLite](../../.github/workflows/clusterfuzzlite.yml)
  and the [API contract checks](../../.github/workflows/api_contracts.yml) run on pull
  requests whose paths match their own filters.

In the tables below, a CI job named with a filter key (for example `Test Suite` on
`rust`) means the job in [ci.yml](../../.github/workflows/ci.yml) gated on that
change-detection key; `e2e` means the suite steps of the E2E workflow's `e2e` job, which
run the same target on pull requests and on the nightly run.

## Authentication

| Control | Verified by | Runs when |
| --- | --- | --- |
| Verified inbound tokens (signature and claim policy enforced through the facade) | the tests in [`jwt_tests.rs`](../../libs/toolkit-security/src/jwt_tests.rs) against [`jwt.rs`](../../libs/toolkit-security/src/jwt.rs) | CI `Test Suite` on `rust` · the same tests against the FIPS backend in the `FIPS verification` matrix on `fips`, `deps` |
| Verified OAuth2/OIDC token validation (claim and issuer validation; JWKS provider tests in the FIPS lane) | the test module in [`validation.rs`](../../libs/toolkit-auth/src/validation.rs); [`oauth2_integration.rs`](../../libs/toolkit-auth/tests/oauth2_integration.rs), [`oauth2_lazy.rs`](../../libs/toolkit-auth/tests/oauth2_lazy.rs), [`integration_test.rs`](../../libs/toolkit-auth/tests/integration_test.rs); token-watcher lifecycle in [`token_watcher_lifecycle_tests.rs`](../../libs/toolkit-auth/src/oauth2/token_watcher_lifecycle_tests.rs) | CI `Test Suite` on `rust` · JWKS provider tests in the `FIPS verification` matrix on `fips`, `deps` |
| Kubernetes TokenReview authenticator construction (service-account principal parsing; builder and backend-error cases) | the test module in [`lib.rs`](../../libs/toolkit-k8s-auth/src/lib.rs) | CI `Test Suite` on `rust` |
| Authenticated service-to-service calls (internal auth and its cache; shared-secret strength rules) | the test modules in [`internal_auth.rs`](../../libs/toolkit-security/src/internal_auth.rs), [`internal_auth_cache.rs`](../../libs/toolkit-security/src/internal_auth_cache.rs) and [`shared_secret.rs`](../../libs/toolkit-security/src/shared_secret.rs) | CI `Test Suite` on `rust` |
| Inbound request authentication (inbound authenticator) | the test module in [`inbound_authenticator.rs`](../../libs/toolkit-security/src/inbound_authenticator.rs) | CI `Test Suite` on `rust` |
| Credential-context round-trip through binary transport | [`bin_codec.rs`](../../libs/toolkit-security/tests/bin_codec.rs) | CI `Test Suite` on `rust` |
| Gateway authentication flows, end to end (auth-header injection cases, OAuth2, private-key JWT, AWS SigV4) | e2e suite [`test_auth_injection.py`](../../testing/e2e/suites/oagw/test_auth_injection.py), [`test_oauth2_auth.py`](../../testing/e2e/suites/oagw/test_oauth2_auth.py), [`test_oauth2_private_key_jwt.py`](../../testing/e2e/suites/oagw/test_oauth2_private_key_jwt.py), [`test_aws_sigv4_auth.py`](../../testing/e2e/suites/oagw/test_aws_sigv4_auth.py) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |

## Authorization

| Control | Verified by | Runs when |
| --- | --- | --- |
| Tenant-scoped access decisions (`AccessScope`) | the test module in [`access_scope.rs`](../../libs/toolkit-security/src/access_scope.rs) | CI `Test Suite` on `rust` |
| SecurityContext requires subject and tenant identity (builder validation) | the test module in [`context.rs`](../../libs/toolkit-security/src/context.rs) | CI `Test Suite` on `rust` |
| Policy evaluation (AuthZEN PDP with constraint extensions) | [`rego_tests.rs`](../../libs/toolkit-policy-evaluation/src/rego_tests.rs), [`budget_tests.rs`](../../libs/toolkit-policy-evaluation/src/budget_tests.rs), [`catalog_tests.rs`](../../libs/toolkit-policy-evaluation/src/catalog_tests.rs) | CI `Test Suite` on `rust` |
| Gateway authorization, end to end (route authorization, management-API authorization, tenant isolation) | e2e suite [`test_authz.py`](../../testing/e2e/suites/oagw/test_authz.py), [`test_management_authz.py`](../../testing/e2e/suites/oagw/test_management_authz.py), [`test_tenant_isolation.py`](../../testing/e2e/suites/oagw/test_tenant_isolation.py) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| Gateway scope enforcement, end to end (the suite asserts a 403 for a token without the route's required scope) | e2e suite [`test_scope_enforcement.py`](../../testing/e2e/suites/scope_enforcement/test_scope_enforcement.py), run by the `Run scope-enforcement E2E tests` step of [`e2e.yml`](../../.github/workflows/e2e.yml) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| AuthZ → tenant-resolver → resource-group chain across gears | the e2e profile run by the `Run RG + AuthZ E2E tests` step ([`e2e.yml`](../../.github/workflows/e2e.yml); target `e2e-tr-authz` in [`gears-rust.mk`](../../gears-rust.mk)) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| Gear-level role isolation and authorization storage proofs | [`roles.rs`](../../gears/bss/orders/orders/src/infra/storage/tests/roles.rs) and [`authz.rs`](../../gears/bss/orders/orders/src/infra/storage/tests/authz.rs) in the orders gear's Postgres tier | CI `Integration tests` on `rust` (`orders-pg` lane) |

## Input validation

| Control | Verified by | Runs when |
| --- | --- | --- |
| Strict deserialization at configuration and contract boundaries (`deny_unknown_fields` at the crate level) | each crate's config test modules — for example `test_deny_unknown_fields` in [`config_tests.rs`](../../libs/toolkit-db/tests/config_tests.rs) | CI `Test Suite` and `Integration tests` on `rust` (the macro crates' suites run in the `Integration tests` job) |
| OData queries parsed within limits (filters, ordering, cursors) | [`odata_parse_tests.rs`](../../libs/toolkit-odata/src/odata_parse_tests.rs); fuzz targets [`fuzz_odata_filter.rs`](../../tools/fuzz/fuzz_targets/fuzz_odata_filter.rs), [`fuzz_odata_orderby.rs`](../../tools/fuzz/fuzz_targets/fuzz_odata_orderby.rs), [`fuzz_odata_cursor.rs`](../../tools/fuzz/fuzz_targets/fuzz_odata_cursor.rs) | CI `Test Suite` on `rust` · fuzz targets on `ClusterFuzzLite` for pull requests touching sources or [`tools/fuzz/`](../../tools/fuzz/) |
| Gateway request hardening, end to end (the suite asserts rejections for malformed paths, headers, bodies, and the size limits) | [`proxy_request_rejections.rs`](../../gears/system/oagw/oagw/tests/proxy_request_rejections.rs); e2e suite [`test_body_validation.py`](../../testing/e2e/suites/oagw/test_body_validation.py), [`test_write_validation.py`](../../testing/e2e/suites/oagw/test_write_validation.py), [`test_ssrf.py`](../../testing/e2e/suites/oagw/test_ssrf.py), [`test_rate_limiting.py`](../../testing/e2e/suites/oagw/test_rate_limiting.py) | CI `Test Suite` on `rust` · `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| Request-header sanitization before proxying (framing, control and hop-by-hop headers dropped) | [`sanitize_tests.rs`](../../libs/toolkit-http-proxy/src/sanitize_tests.rs); fuzz target [`fuzz_http_proxy_sanitize.rs`](../../tools/fuzz/fuzz_targets/fuzz_http_proxy_sanitize.rs) | CI `Test Suite` on `rust` · fuzz target on `ClusterFuzzLite` |
| File-type detection before parsing (magika) | [`magika_detector_tests.rs`](../../gears/file-parser/file-parser/tests/magika_detector_tests.rs) and [`magika_timeout_tests.rs`](../../gears/file-parser/file-parser/tests/magika_timeout_tests.rs) (both `cfg(feature = "magika")`) | the dedicated `Magika feature verification` job — `cargo test -p cf-gears-file-parser --features magika` — on `magika`, `deps`, `ci` |
| Defensive document parsing (per-format parsers; local-path traversal rejected) | [`detection_precedence_tests.rs`](../../gears/file-parser/file-parser/tests/detection_precedence_tests.rs), [`path_traversal_tests.rs`](../../gears/file-parser/file-parser/tests/path_traversal_tests.rs) and the per-format suites ([`pdf_parser_tests.rs`](../../gears/file-parser/file-parser/tests/pdf_parser_tests.rs) and siblings) | CI `Test Suite` on `rust` · the same suites re-run with the magika feature in the `Magika feature verification` job on `magika`, `deps`, `ci` |
| Settings values match their declared types (fail-closed handling of declared regex patterns) | [`type_validator_tests.rs`](../../gears/settings-service/settings-service/src/infra/type_validator_tests.rs) | CI `Test Suite` on `rust` |

## Output encoding

| Control | Verified by | Runs when |
| --- | --- | --- |
| Rendered Markdown escapes untrusted destinations (a destination cannot close the link or carry a control character; entity references stay literal; raw HTML in text stays text) | the test module in [`markdown.rs`](../../gears/file-parser/file-parser/src/domain/markdown.rs) (`destinations_cannot_close_the_link`, `entity_references_in_destinations_stay_literal`, `raw_html_in_text_stays_text` and the sibling cases) | CI `Test Suite` on `rust` |
| Response-header sanitization before proxying (hop-by-hop and proxy-authentication headers dropped; framing headers kept, except content-length next to transfer-encoding) | [`sanitize_tests.rs`](../../libs/toolkit-http-proxy/src/sanitize_tests.rs) (response cases) | CI `Test Suite` on `rust` |
| Typed error documents (canonical errors render with a stable type, status and title) | [`error.rs`](../../libs/toolkit-canonical-errors/tests/error.rs), [`problem.rs`](../../libs/toolkit-canonical-errors/tests/problem.rs), [`axum_integration.rs`](../../libs/toolkit-canonical-errors/tests/axum_integration.rs) | CI `Test Suite` on `rust` |

## Encryption

| Control | Verified by | Runs when |
| --- | --- | --- |
| Cryptographic primitives through the facade (AEAD, hashes, MACs, RSA, ECDSA, signatures, RNG, request signing) | [`aead_tests.rs`](../../libs/toolkit-security/src/crypto/aead_tests.rs), [`hash_tests.rs`](../../libs/toolkit-security/src/crypto/hash_tests.rs), [`mac_tests.rs`](../../libs/toolkit-security/src/crypto/mac_tests.rs), [`rsa_tests.rs`](../../libs/toolkit-security/src/crypto/rsa_tests.rs), [`ecdsa_tests.rs`](../../libs/toolkit-security/src/crypto/ecdsa_tests.rs), [`rng_tests.rs`](../../libs/toolkit-security/src/crypto/rng_tests.rs), [`sigv4_tests.rs`](../../libs/toolkit-security/src/crypto/sigv4_tests.rs), [`backend_tests.rs`](../../libs/toolkit-security/src/crypto/backend_tests.rs) | CI `Test Suite` on `rust` · the same suites re-run against the FIPS backend in the `FIPS verification` matrix on `fips`, `deps` |
| Application cryptography called only through the facade | [`check_crypto_facade.py`](../../tools/scripts/check_crypto_facade.py) with its own tests in [`test_crypto_facade.py`](../../tools/scripts/tests/test_crypto_facade.py) | CI `Clippy` job on `rust`, `ci` (the two script paths are listed in the `rust` filter explicitly) |
| FIPS-140-3 mode end to end (FIPS backend tests, JWT under FIPS, native FIPS consumers) | the `FIPS verification` matrix in [ci.yml](../../.github/workflows/ci.yml): `make test-fips` ([`gears-rust.mk`](../../gears-rust.mk)) on Linux (aws-lc-fips), the corecrypto leg on macOS, the CNG leg on Windows, plus the sidecar-check and native-consumer steps ([`jwt_no_backend_fallback.rs`](../../libs/toolkit-security/tests/jwt_no_backend_fallback.rs), the file-storage sidecar, the credstore secret fence) | CI `FIPS verification` matrix on `fips`, `deps`, `ci`; pull requests that change the FIPS-covered crates run all three OS legs |
| Apple corecrypto TLS provider algorithms | the test modules in [`rustls-corecrypto-provider`](../../libs/rustls-corecrypto-provider/src/) (AEAD, hash, HKDF, HMAC, key exchange, TLS 1.2/1.3 suites) | CI `FIPS verification` matrix macOS leg on `fips`, `deps` |
| Credstore secret fencing | the test module in [`fence.rs`](../../gears/credstore/credstore/src/domain/secret/fence.rs) | CI `Test Suite` on `rust` · native-consumer step of the `FIPS verification` matrix on `fips`, `deps` · `credstore-pg` and `credstore-vault` lanes of the `Integration tests` job on `rust` · e2e [`credstore` suite](../../testing/e2e/suites/credstore/) |

## Cross-cutting verification

These checks do not belong to one control; each supports several of the five areas:

| Check | What it does | Runs when |
| --- | --- | --- |
| [CodeQL](../../.github/workflows/codeql.yml) | Static analysis (Rust, Python, Actions) | Every pull request to `main`; nightly |
| Architecture lints (`cargo gears lint`) | Boundary rules (layer isolation, direct-SQL prevention, plugin contracts, GTS correctness) | CI `Architecture Lints` job — no path gate: every CI run |
| `cargo deny` (`security` job) | Dependency advisories, licenses, bans, sources | CI `security` job on `deps`, `ci` |
| [API contract checks](../../.github/workflows/api_contracts.yml) | Served API spec freshness and breaking-change detection against the base branch | Pull requests touching sources, manifests, the quickstart config or [`docs/api/api.json`](../../docs/api/api.json) |
| [macOS/Windows suite](../../.github/workflows/macos-windows-tests.yml) | The unit suite on the other two operating systems | Nightly; manual dispatch |

## Keeping this map current

The maintainer team owns this map (the owner proposal on the tracking issue), with the
CI-trigger rows reviewed together with the workflow changes they describe. The map is
self-checking: every row links the tests it claims and the workflow that runs them, and
the Docs workflow's link check ([`make lychee`](../../gears-rust.mk)) fails when a linked
test file moves or is deleted — so a row whose links broke turns up red in the change
that made it stale. The acknowledgement that this map is in use is recorded by the merge
of the pull request that added it — the merge commit is the dated record.

## Sources

- Change detection and CI jobs: [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) (`changes` job filter keys; `Test Suite`, `Integration tests`, `Clippy`, `FIPS verification`, `Magika feature verification`, `security`, `Architecture Lints` jobs)
- Unit, macro and FIPS suite targets: [`gears-rust.mk`](../../gears-rust.mk) (`test-no-macros`, `test-macros`, `test-fips`, `test-integration`)
- E2E suites and profiles: [`.github/workflows/e2e.yml`](../../.github/workflows/e2e.yml), [`testing/e2e/suites/`](../../testing/e2e/suites/), runner [`run_e2e.py`](../../tools/scripts/run_e2e.py)
- Link check: [`docs.yml`](../../.github/workflows/docs.yml) (`make lychee`), [`lychee.toml`](../../lychee.toml)
- Other workflows: [`codeql.yml`](../../.github/workflows/codeql.yml), [`clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`api_contracts.yml`](../../.github/workflows/api_contracts.yml), [`macos-windows-tests.yml`](../../.github/workflows/macos-windows-tests.yml)
- Control descriptions: [SECURITY.md](SECURITY.md)
