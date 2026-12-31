# Control-to-test map

This map lists, for **authentication**, **authorization**, **input validation**, **output
encoding** and **encryption**, the tests that verify each control and the CI trigger that
runs them when the related code changes. The controls themselves are described in
[SECURITY.md](SECURITY.md); this page answers which tests prove each control and when
those tests run.

Every test in the five control tables is change-triggered: the **Runs when** column names the
workflow and the change-detection filter or path rule that gates it. The macOS/Windows suite in the
cross-cutting table is the exception: it runs nightly and on manual dispatch. A row's tests run on the changes its
filter selects — the section below explains how those filters are declared, so each row
can be checked against the workflow that carries it. The rows name controls and tests;
they make no claim beyond what the linked test asserts.

## How triggers are decided

Two mechanisms decide whether a test runs for a change:

- **Path filters.** The [CI workflow](../../.github/workflows/ci.yml) declares a
  change-detection job that classifies the changed paths into filter keys — among them
  `rust` (any `*.rs` file or `Cargo.toml`, every file under `gears/`, `libs/`, `apps/` and `examples/`, the lockfile, `Makefile`, toolchain and cargo configuration), `fips` (the cryptographic
  and FIPS-consumer crates the FIPS matrix builds and tests), `magika` (the file-parser
  gear), `deps` (manifests and the lockfile) and `ci` (the workflow and action
  definitions themselves) — and gates each job on those keys (most jobs also run when `ci` matches). A workflow-level
  `paths-ignore` skips the whole CI workflow for changes that touch only `**/*.md` and
  `docs/**`.
- **Workflow triggers.** The [E2E workflow](../../.github/workflows/e2e.yml) runs its
  suite steps on every pull request whose paths are not all inside its `paths-ignore`
  (`**/*.md`, `docs/**`, `guidelines/**`), and again nightly on `main`; its Docker-image
  lane runs nightly, on dispatch, and on pull requests that touch the Docker lane or the
  workspace pins. [CodeQL](../../.github/workflows/codeql.yml)
  runs nightly and on non-draft pull requests (its first job selects, from the changed files,
  a full scan, a scan with Rust as a stub, or none); [ClusterFuzzLite](../../.github/workflows/clusterfuzzlite.yml)
  and the [API contract checks](../../.github/workflows/api_contracts.yml) run on pull
  requests whose paths match their own filters.

In the tables below, a CI job named with a filter key (for example `Test Suite` on
`rust`) means the job in [ci.yml](../../.github/workflows/ci.yml) gated on that
change-detection key; `e2e` means the suite steps of the E2E workflow's `e2e` job, which
run the same target on pull requests and on the nightly run.

## Authentication

| Control | Verified by | Runs when |
| --- | --- | --- |
| Verified inbound tokens (signature and claim policy enforced through the facade) | the tests in [`jwt_tests.rs`](../../libs/toolkit-security/src/jwt_tests.rs) against [`jwt.rs`](../../libs/toolkit-security/src/jwt.rs) | CI `Test Suite` on `rust` · the same tests against the FIPS backend in the `FIPS verification` matrix on `fips`, `deps`, `ci` |
| OAuth2/OIDC claim validation (issuer, audience, expiry and not-before with leeway; a missing required claim and malformed claim types are rejected) and JWT verification against a JWKS (a tampered token body, `alg: none` and a disallowed algorithm are rejected; key refresh respects a cooldown) | the test module in [`validation.rs`](../../libs/toolkit-auth/src/validation.rs) (`test_invalid_issuer_fails`, `test_expired_token_fails`, `test_malformed_audience_array_rejected`); the test module in [`jwks.rs`](../../libs/toolkit-auth/src/providers/jwks.rs) (`test_validate_and_decode_rejects_alg_none`, `test_validate_and_decode_rejects_disallowed_algorithm`) | CI `Test Suite` on `rust` · JWKS provider tests in the `FIPS verification` matrix on `fips`, `deps`, `ci` |
| Obtaining and refreshing outbound OAuth2 tokens (the bearer flow and OIDC discovery; the first acquisition is shared by concurrent callers; recovery after a discovery or token failure; an invalid configuration is rejected; concurrent gets and invalidations share one exchange) | [`oauth2_integration.rs`](../../libs/toolkit-auth/tests/oauth2_integration.rs) (`full_oauth2_bearer_flow`, `full_oauth2_with_oidc_discovery`), [`oauth2_lazy.rs`](../../libs/toolkit-auth/tests/oauth2_lazy.rs) (`concurrent_first_waits_share_acquisition`, `lazy_creation_rejects_invalid_configuration`), [`token_watcher_lifecycle_tests.rs`](../../libs/toolkit-auth/src/oauth2/token_watcher_lifecycle_tests.rs) (`concurrent_gets_share_success`, `invalidations_share_replacement_and_discard_failed_credential`) | CI `Test Suite` on `rust` |
| Kubernetes service-account principal parsing for TokenReview results (a valid service-account username is accepted; non-service-account and malformed usernames are rejected). These tests cover the username parsing only, not the TokenReview call | the test module in [`lib.rs`](../../libs/toolkit-k8s-auth/src/lib.rs) | CI `Test Suite` on `rust` |
| Authenticated service-to-service calls (internal auth and its cache; shared-secret strength rules) | the test modules in [`internal_auth.rs`](../../libs/toolkit-security/src/internal_auth.rs), [`internal_auth_cache.rs`](../../libs/toolkit-security/src/internal_auth_cache.rs) and [`shared_secret.rs`](../../libs/toolkit-security/src/shared_secret.rs) | CI `Test Suite` on `rust` |
| The inbound authenticator is built from configuration: no configuration builds none, a shared secret builds without a kube backend, an unusable shared secret and a kube configuration without a backend are rejected, the kube backend receives the validated audiences, a backend failure is reported, and an invalid kube configuration never reaches the backend | the test module in [`inbound_authenticator.rs`](../../libs/toolkit-security/src/inbound_authenticator.rs) (`no_config_builds_nothing`, `unusable_shared_secret_is_reported_as_such`, `kube_without_a_backend_is_refused`, `invalid_kube_config_never_reaches_the_backend`) | CI `Test Suite` on `rust` |
| Credential-context round-trip through binary transport | [`bin_codec.rs`](../../libs/toolkit-security/tests/bin_codec.rs) | CI `Test Suite` on `rust` |
| Gateway authentication flows, end to end (auth-header injection cases, OAuth2, private-key JWT, AWS SigV4) | e2e suite [`test_auth_injection.py`](../../testing/e2e/suites/oagw/test_auth_injection.py), [`test_oauth2_auth.py`](../../testing/e2e/suites/oagw/test_oauth2_auth.py), [`test_oauth2_private_key_jwt.py`](../../testing/e2e/suites/oagw/test_oauth2_private_key_jwt.py), [`test_aws_sigv4_auth.py`](../../testing/e2e/suites/oagw/test_aws_sigv4_auth.py) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |

## Authorization

| Control | Verified by | Runs when |
| --- | --- | --- |
| Tenant-scoped access decisions (`AccessScope`) | the test module in [`access_scope.rs`](../../libs/toolkit-security/src/access_scope.rs) | CI `Test Suite` on `rust` |
| `SecurityContext`: the builder rejects a missing subject or tenant (an anonymous context is built explicitly), keeps the last value set, does not serialize the bearer token; `has_scope` treats an empty scope list as no capability and a wildcard as all; `expires_at` round-trips as UTC RFC 3339 and a year RFC 3339 cannot carry is rejected | [`context_tests.rs`](../../libs/toolkit-security/src/context_tests.rs) (`test_security_context_builder_missing_subject_id`, `test_security_context_bearer_token_not_serialized`, `has_scope_treats_empty_as_no_capability_and_wildcard_as_all`, `build_refuses_an_expires_at_year_rfc3339_cannot_carry`) | CI `Test Suite` on `rust` |
| Rego policy documents: syntax errors report a position, a missing entrypoint, non-deterministic built-ins (clock, random), deeply nested documents and dependency cycles are rejected at compile time; evaluation returns true, false or undefined; a runtime error is a failure and exceeding the bound is reported as such; a value that is not a boolean is an error, never `false`; an exhausted evaluation budget evaluates nothing; the default catalog serves the Rego backend by id | [`rego_tests.rs`](../../libs/toolkit-policy-evaluation/src/rego_tests.rs) (`denylist_screen_catches_clock_and_random_everywhere`, `evaluation_bound_exceeded`, `deep_documents_are_refused_instead_of_overflowing_the_stack`, `dependency_cycles_are_refused_through_every_kind_of_reference`), [`budget_tests.rs`](../../libs/toolkit-policy-evaluation/src/budget_tests.rs) (`any_other_value_is_an_error_never_false`, `an_exhausted_budget_evaluates_nothing`), [`catalog_tests.rs`](../../libs/toolkit-policy-evaluation/src/catalog_tests.rs) (`the_default_catalog_serves_the_rego_backend_by_id`) | CI `Test Suite` on `rust` |
| Gateway authorization, end to end (a subject the PDP denies gets a 403 on the proxy path, management-API authorization, tenant isolation) | e2e suite [`test_authz.py`](../../testing/e2e/suites/oagw/test_authz.py), [`test_management_authz.py`](../../testing/e2e/suites/oagw/test_management_authz.py), [`test_tenant_isolation.py`](../../testing/e2e/suites/oagw/test_tenant_isolation.py) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| Gateway scope enforcement, end to end (the suite asserts a 403 for a token without the route's required scope) | e2e suite [`test_scope_enforcement.py`](../../testing/e2e/suites/scope_enforcement/test_scope_enforcement.py), run by the `Run scope-enforcement E2E tests` step of [`e2e.yml`](../../.github/workflows/e2e.yml) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| AuthZ → tenant-resolver → resource-group chain across gears | [`test_integration_seams.py`](../../testing/e2e/suites/resource_group/test_integration_seams.py) and [`test_type_revisions.py`](../../testing/e2e/suites/resource_group/test_type_revisions.py), in the e2e profile run by the `Run RG + AuthZ E2E tests` step ([`e2e.yml`](../../.github/workflows/e2e.yml); target `e2e-tr-authz` in [`gears-rust.mk`](../../gears-rust.mk)) | `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| Gear-level role isolation and authorization storage proofs | [`roles.rs`](../../gears/bss/orders/orders/src/infra/storage/tests/roles.rs) and [`authz.rs`](../../gears/bss/orders/orders/src/infra/storage/tests/authz.rs) in the orders gear's Postgres tier | CI `Integration tests` on `rust` (`orders-pg` lane) |

## Input validation

| Control | Verified by | Runs when |
| --- | --- | --- |
| Unknown fields are rejected when the database configuration is deserialized (`DbConnConfig` and `GlobalDatabaseConfig`); other configuration types are not covered by this row | `test_deny_unknown_fields` in [`config_tests.rs`](../../libs/toolkit-db/tests/config_tests.rs) | CI `Test Suite` on `rust` |
| OData filters: valid filters parse to the expected tree, malformed ones are errors, nesting depth and the number of logical operators are capped, and a very deep filter is an error rather than a stack overflow | [`odata_parse_tests.rs`](../../libs/toolkit-odata/src/odata_parse_tests.rs) (`nesting_is_accepted_up_to_the_limit`, `a_very_deep_filter_is_an_error_and_not_a_stack_overflow`, `logical_operators_are_accepted_up_to_the_limit`, `logical_operators_are_counted_over_all_groups`) · separately, the fuzz targets [`fuzz_odata_filter.rs`](../../tools/fuzz/fuzz_targets/fuzz_odata_filter.rs), [`fuzz_odata_orderby.rs`](../../tools/fuzz/fuzz_targets/fuzz_odata_orderby.rs) and [`fuzz_odata_cursor.rs`](../../tools/fuzz/fuzz_targets/fuzz_odata_cursor.rs) only check that arbitrary input up to 1024 bytes does not panic the filter, order-by and cursor decoders | CI `Test Suite` on `rust` · fuzz targets on `ClusterFuzzLite` for pull requests changing Rust sources, manifests or [`tools/fuzz/`](../../tools/fuzz/) (not changes only under `tests/`, `testing/` or docs) |
| Gateway request rejections: websocket upgrade with a request other than GET or with a body is a 400, a path without an alias is a 400, a non-ASCII `Content-Length` is a 400, encoded dot segments, and an encoded separator that would select a different route, are a 400, a body over the limit without `Content-Length` is a 413, a denied caller gets a 403 before body checks; end to end, body and write validation rejections, an upstream endpoint in a tested non-public IPv6 range is rejected with a 400, and the rate limit's 429 | [`proxy_request_rejections.rs`](../../gears/system/oagw/oagw/tests/proxy_request_rejections.rs); e2e suite [`test_body_validation.py`](../../testing/e2e/suites/oagw/test_body_validation.py), [`test_write_validation.py`](../../testing/e2e/suites/oagw/test_write_validation.py), [`test_ssrf.py`](../../testing/e2e/suites/oagw/test_ssrf.py), [`test_rate_limiting.py`](../../testing/e2e/suites/oagw/test_rate_limiting.py) | CI `Test Suite` on `rust` · `e2e` on every pull request that changes a path outside its `paths-ignore`, and nightly |
| Request-header sanitization in the shared HTTP proxy library (`Content-Length`, `Transfer-Encoding`, `Expect`, hop-by-hop and `Connection`-nominated headers dropped; `TE` kept only as `trailers`) | request cases of [`sanitize_tests.rs`](../../libs/toolkit-http-proxy/src/sanitize_tests.rs); the fuzz target [`fuzz_http_proxy_sanitize.rs`](../../tools/fuzz/fuzz_targets/fuzz_http_proxy_sanitize.rs) asserts for arbitrary request header sets that framing, `Expect`, `HTTP2-Settings`, hop-by-hop and `Connection`-nominated headers do not survive and that `TE`, if present, is `trailers` | CI `Test Suite` on `rust` · fuzz target on `ClusterFuzzLite` |
| File-type detection before parsing (magika) | [`magika_detector_tests.rs`](../../gears/file-parser/file-parser/tests/magika_detector_tests.rs) and `cancellation_during_init_returns_early` in [`magika_timeout_tests.rs`](../../gears/file-parser/file-parser/tests/magika_timeout_tests.rs) (both files `cfg(feature = "magika")`) | the dedicated `Magika feature verification` job — `cargo test -p cf-gears-file-parser --features magika` — on `magika`, `deps`, `ci` |
| Local file parsing stays inside the configured base directory (`..` segments, absolute paths outside it and symlink escapes are rejected; the error text does not reveal the canonical path) | [`path_traversal_tests.rs`](../../gears/file-parser/file-parser/tests/path_traversal_tests.rs) | CI `Test Suite` on `rust` |
| Content-type precedence when choosing a parser; malformed PDF, DOCX, PPTX and XLSX input is an error | [`detection_precedence_tests.rs`](../../gears/file-parser/file-parser/tests/detection_precedence_tests.rs); the malformed-input tests in [`pdf_parser_tests.rs`](../../gears/file-parser/file-parser/tests/pdf_parser_tests.rs), [`docx_parser_tests.rs`](../../gears/file-parser/file-parser/tests/docx_parser_tests.rs), [`pptx_parser_tests.rs`](../../gears/file-parser/file-parser/tests/pptx_parser_tests.rs) and [`xlsx_parser_tests.rs`](../../gears/file-parser/file-parser/tests/xlsx_parser_tests.rs) | CI `Test Suite` on `rust` · the same suites re-run with the magika feature in the `Magika feature verification` job on `magika`, `deps`, `ci` |
| Settings values are checked against their declared type (schema violations, a regex-typed value must compile, an unknown type is rejected, an unreachable registry is reported as unavailable rather than accepting the value) | [`type_validator_tests.rs`](../../gears/settings-service/settings-service/src/infra/type_validator_tests.rs) | CI `Test Suite` on `rust` |

## Output encoding

| Control | Verified by | Runs when |
| --- | --- | --- |
| Rendered Markdown escapes untrusted destinations (a destination cannot close the link or carry a control character; entity references stay literal; raw HTML in text stays text) | the test module in [`markdown.rs`](../../gears/file-parser/file-parser/src/domain/markdown.rs) (`destinations_cannot_close_the_link`, `entity_references_in_destinations_stay_literal`, `raw_html_in_text_stays_text` and the sibling cases) | CI `Test Suite` on `rust` |
| Response-header sanitization before proxying (`Connection`-nominated and hop-by-hop headers, including the proxy-authentication pair, dropped; `Content-Length` dropped next to `Transfer-Encoding` and on 204 and 1xx responses; the `Trailer` declaration filtered). The fuzz target covers requests only | response cases of [`sanitize_tests.rs`](../../libs/toolkit-http-proxy/src/sanitize_tests.rs) | CI `Test Suite` on `rust` |
| Typed error documents (canonical errors render with a stable type, status and title) | [`error.rs`](../../libs/toolkit-canonical-errors/tests/error.rs), [`problem.rs`](../../libs/toolkit-canonical-errors/tests/problem.rs), [`axum_integration.rs`](../../libs/toolkit-canonical-errors/tests/axum_integration.rs) | CI `Test Suite` on `rust` |

## Encryption

| Control | Verified by | Runs when |
| --- | --- | --- |
| Cryptographic primitives through the facade (AEAD, hashes, MACs, RSA, ECDSA, signatures, RNG, request signing) | [`aead_tests.rs`](../../libs/toolkit-security/src/crypto/aead_tests.rs), [`hash_tests.rs`](../../libs/toolkit-security/src/crypto/hash_tests.rs), [`mac_tests.rs`](../../libs/toolkit-security/src/crypto/mac_tests.rs), [`rsa_tests.rs`](../../libs/toolkit-security/src/crypto/rsa_tests.rs), [`ecdsa_tests.rs`](../../libs/toolkit-security/src/crypto/ecdsa_tests.rs), [`rng_tests.rs`](../../libs/toolkit-security/src/crypto/rng_tests.rs), [`sigv4_tests.rs`](../../libs/toolkit-security/src/crypto/sigv4_tests.rs), [`backend_tests.rs`](../../libs/toolkit-security/src/crypto/backend_tests.rs) | CI `Test Suite` on `rust` · the same suites re-run against the FIPS backend in the `FIPS verification` matrix on `fips`, `deps`, `ci` |
| Application cryptography called only through the facade | [`check_crypto_facade.py`](../../tools/scripts/check_crypto_facade.py) with its own tests in [`test_crypto_facade.py`](../../tools/scripts/tests/test_crypto_facade.py) | CI `Clippy` job on `rust`, `ci` (the two script paths are listed in the `rust` filter explicitly) |
| FIPS-140-3 mode end to end (FIPS backend tests, JWT under FIPS, native FIPS consumers) | the `FIPS verification` matrix in [ci.yml](../../.github/workflows/ci.yml): `make test-fips` ([`gears-rust.mk`](../../gears-rust.mk)) on Linux (aws-lc-fips), the corecrypto leg on macOS, the CNG leg on Windows, plus the sidecar-check and native-consumer steps ([`jwt_no_backend_fallback.rs`](../../libs/toolkit-security/tests/jwt_no_backend_fallback.rs), the file-storage sidecar and library) | CI `FIPS verification` matrix on `fips`, `deps`, `ci`; on `fips_consumers` alone (file-storage sources) it runs only the file-storage steps (sidecar check, native-consumer tests) on the ubuntu runner; the macOS leg runs on pull requests matching `fips` |
| Apple corecrypto TLS provider algorithms | the test modules in [`rustls-corecrypto-provider`](../../libs/rustls-corecrypto-provider/src/) (AEAD, hash, HKDF, HMAC, key exchange, TLS 1.2/1.3 suites) | CI `FIPS verification` matrix macOS leg on `fips` for pull requests |
| Credstore secret values stay out of audit events and debug output (audit events name everything but the secret; request and response types redact the secret in `Debug`) | [`audit_tests.rs`](../../gears/credstore/credstore/src/domain/secret/audit_tests.rs), [`dto_tests.rs`](../../gears/credstore/credstore/src/api/rest/dto_tests.rs) | CI `Test Suite` on `rust` |

## Cross-cutting verification

These checks do not belong to one control; each supports several of the five areas:

| Check | What it does | Runs when |
| --- | --- | --- |
| [CodeQL](../../.github/workflows/codeql.yml) | Static analysis (Rust, Python, Actions) | Nightly; non-draft pull requests to `main` that change non-test `.rs` files (full Rust scan) or Python or `.github` files (Rust analysed as a stub); the three languages are analysed together; no scan otherwise |
| Architecture lints (`cargo gears lint`) | Boundary rules (layer isolation, direct-SQL prevention, plugin contracts, GTS correctness) | CI `Architecture Lints` job — no path gate: every CI run |
| `cargo deny` (`security` job) | Dependency advisories, licenses, bans, sources | CI `security` job on `deps`, `ci` |
| [API contract checks](../../.github/workflows/api_contracts.yml) | Served API spec freshness and breaking-change detection against the base branch | Pull requests touching Rust sources, manifests, build files, the quickstart config, [`docs/api/api.json`](../../docs/api/api.json) or the workflow itself |
| [macOS/Windows suite](../../.github/workflows/macos-windows-tests.yml) | The unit suite on the other two operating systems | Nightly; manual dispatch |

## Keeping this map current

The maintainers own this map, with the CI owners (the owner proposal on the tracking
issue). Two checks keep it from drifting silently. Every row links the tests it claims and
the workflow that runs them, and the Docs workflow's link check ([`make lychee`](../../gears-rust.mk))
fails when a linked test file moves or is deleted. And `ControlToTestMapTests` in
[`test_ci_filters.py`](../../tools/scripts/tests/test_ci_filters.py) fails when a
change-detection key named in a `Runs when` cell is no longer declared in
[ci.yml](../../.github/workflows/ci.yml). Those two checks detect a moved or deleted
linked file and a filter key that is no longer declared; they do not check what a linked
test asserts. That test runs in CI when `rust` or `ci` matches, not on a change that touches only this document. The acknowledgement that
this map is in use is recorded by the merge of the pull request that added it; the merge
commit is the dated record.

## Sources

- Change detection and CI jobs: [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) (`changes` job filter keys; `Test Suite`, `Integration tests`, `Clippy`, `FIPS verification`, `Magika feature verification`, `security`, `Architecture Lints` jobs)
- Unit, macro and FIPS suite targets: [`gears-rust.mk`](../../gears-rust.mk) (`test-no-macros`, `test-macros`, `test-fips`, `test-integration`)
- E2E suites and profiles: [`.github/workflows/e2e.yml`](../../.github/workflows/e2e.yml), [`testing/e2e/suites/`](../../testing/e2e/suites/), runner [`run_e2e.py`](../../tools/scripts/run_e2e.py)
- Link check: [`docs.yml`](../../.github/workflows/docs.yml) (`make lychee`), [`lychee.toml`](../../lychee.toml)
- Other workflows: [`codeql.yml`](../../.github/workflows/codeql.yml), [`clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`api_contracts.yml`](../../.github/workflows/api_contracts.yml), [`macos-windows-tests.yml`](../../.github/workflows/macos-windows-tests.yml)
- Control descriptions: [SECURITY.md](SECURITY.md)
