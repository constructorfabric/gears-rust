# Fuzzing Coverage of Primary Untrusted Inputs

> Source: [`tools/fuzz/`](../../tools/fuzz/) · CI workflow: [`.github/workflows/clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml) · Target list: [SECURITY.md §10](./SECURITY.md#10-continuous-fuzzing) · Test policy: [TESTING.md §6](../TESTING.md#6-fuzz-testing) · Reporting a vulnerability: [`SECURITY.md`](../../SECURITY.md)
> Prepared for [#6562](https://github.com/constructorfabric/gears-rust/issues/6562). Framework anchors: [OWASP SAMM 2.2 V-RT-B](https://owaspsamm.org/model/verification/requirements-driven-testing/stream-b/), Level 1 · NIST SSDF 1.1 [PW.8.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=24) / [RV.1.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25).

This document maps every primary untrusted input the shipped servers parse to the fuzz target
that exercises its parser, records which inputs are not yet covered and why, and defines the
security triage a crash receives. It is the input-to-fuzz-target map required by
[#6562](https://github.com/constructorfabric/gears-rust/issues/6562); §6 is its crash record.

## 1. Scope, method, and coverage states

A **primary untrusted input** is data that reaches a parser or decoder from outside the
process in a configuration the repository ships: request bytes, query strings and query
languages, uploaded files, response bytes from configured peers, tokens and credentials
presented to or issued by a shipped app, and — because a gear's own stored rows are read
back and parsed — locally configured files. Inputs only a developer or build tool feeds to
a dev utility are out of scope.

The inventory in §3 was derived at the revision that introduced this document by sweeping
every workspace crate for parse and decode entry points (`parse_*` and `decode_*` functions,
`FromStr` implementations, header and token decoders, serde entry points on network-derived
data), then classifying each hit by how the data reaches it: from a request served by a
shipped app (`apps/cf-gears-example-server` mounts the gear set in
[`registered_gears.rs`](../../apps/cf-gears-example-server/src/registered_gears.rs);
`apps/cf-gears-flight-control` mounts the control-plane set at
[registered_gears.rs:14-26](../../apps/cf-gears-flight-control/src/registered_gears.rs#L14-L26)),
from a configured peer's response, or from a local file.

Each input carries one coverage state:

- **Covered** — a fuzz target exercises its parser ([§2](#2-fuzz-targets-in-place)).
- **Target added** — the parser was uncovered when this document was prepared; this
  change adds its target.
- **Follow-up** — uncovered; a target is worth adding and is listed in [§4.1](#41-follow-up-targets-ranked).
- **Dispositioned** — uncovered with a recorded reason in [§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today).

## 2. Fuzz targets in place

The targets live in [`tools/fuzz/fuzz_targets/`](../../tools/fuzz/fuzz_targets/) as
cargo-fuzz harnesses ([cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html), libFuzzer).
`cargo fuzz list --fuzz-dir tools/fuzz` lists exactly these five at this revision. Each
harness feeds arbitrary bytes to one parser and treats a panic, an abort, a sanitizer report
or an out-of-memory as a finding; a parsed value or a named parse error is the expected
outcome.

| Target | What it exercises | Entry point | Runs in CI |
|---|---|---|---|
| `fuzz_odata_filter` | OData `$filter` string → filter AST | [`parse_filter_string`](../../libs/toolkit-odata/src/lib.rs#L673), reached from the `$filter` extractor at [libs/toolkit/src/api/odata.rs:365](../../libs/toolkit/src/api/odata.rs#L365) | yes |
| `fuzz_odata_cursor` | Pagination cursor token (base64url + JSON) | [`CursorV1::decode`](../../libs/toolkit-odata/src/lib.rs#L421), reached from the `$cursor` extractor at [libs/toolkit/src/api/odata.rs:404](../../libs/toolkit/src/api/odata.rs#L404) | yes |
| `fuzz_odata_orderby` | `$orderby` signed token list | [`ODataOrderBy::from_signed_tokens`](../../libs/toolkit-odata/src/lib.rs#L182), reached from the `$orderby` extractor at [libs/toolkit/src/api/odata.rs:410](../../libs/toolkit/src/api/odata.rs#L410) | yes |
| `fuzz_http_proxy_sanitize` | OAGW request-header sanitizer: framing, control, hop-by-hop and nominated headers must not survive | [`sanitize_request_headers`](../../libs/toolkit-http-proxy/src/sanitize.rs#L200), called by the proxy engine at [gears/system/oagw/oagw/src/infra/proxy/service.rs:1612](../../gears/system/oagw/oagw/src/infra/proxy/service.rs#L1612); the harness [asserts the sanitizer's invariants](../../tools/fuzz/fuzz_targets/fuzz_http_proxy_sanitize.rs) on the output | yes |
| `fuzz_html_parser` | Uploaded HTML documents: tokenizer, entity decoding, charset sniffing, tree building, block conversion | `<Html as [DocumentFormat](../../gears/file-parser/file-parser/src/infra/parsers/backend.rs#L22)>::read`, the format the [`/file-parser/v1/upload`](../../gears/file-parser/file-parser/src/api/rest/routes.rs#L84) handler parses — target added by this change | yes |

CI runs them on pull requests through [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/)
with the address sanitizer: the workflow triggers on PRs touching Rust sources, manifests,
`.cargo/**`, `.clusterfuzzlite/**` or `tools/fuzz/**`, plus manual dispatch
([clusterfuzzlite.yml:3-20](../../.github/workflows/clusterfuzzlite.yml#L3-L20)), builds every
target ([build.sh](../../.clusterfuzzlite/build.sh)) and fuzzes for 600 seconds per run in
code-change mode ([clusterfuzzlite.yml:64-65](../../.github/workflows/clusterfuzzlite.yml#L64-L65));
a failed run uploads `build-out/` as an artifact named `fuzzing-crashes-<sanitizer>-<sha>`
([clusterfuzzlite.yml:69-76](../../.github/workflows/clusterfuzzlite.yml#L69-L76)). The job sets
`NO_CLUSTERFUZZ_DEPLOYMENT=1` in both its build and run steps
([clusterfuzzlite.yml:50-51](../../.github/workflows/clusterfuzzlite.yml#L50-L51),
[60-61](../../.github/workflows/clusterfuzzlite.yml#L60-L61)), so no corpus or coverage is
uploaded anywhere. Locally, `make fuzz` smoke-runs every target for 30 seconds and
`make fuzz-run FUZZ_TARGET=<name>` runs one target
([.gears-dna/gears.mk:886-898](../../.gears-dna/gears.mk#L886-L898), with
`FUZZ_DIR := tools/fuzz` at [gears-rust.mk:22](../../gears-rust.mk#L22)). Seed corpora live in
[`tools/fuzz/corpus/`](../../tools/fuzz/corpus/) for the three OData targets; their contents are
gitignored, and the CI job does not consume them (the build step copies binaries only,
[build.sh:22-27](../../.clusterfuzzlite/build.sh#L22-L27)) — wiring corpora and longer scheduled
runs is tracked in [#6445](https://github.com/constructorfabric/gears-rust/issues/6445).

## 3. Input-to-target map

### 3.1 Query languages and query parameters

| Input | Where it enters | Coverage |
|---|---|---|
| OData `$filter` expression | [`extract_odata_query`](../../libs/toolkit/src/api/odata.rs#L334) — the shared extractor behind list endpoints of the gears that serve OData queries; node budget `MAX_NODES` at [odata.rs:86](../../libs/toolkit/src/api/odata.rs#L86) | Covered — `fuzz_odata_filter` |
| OData `$cursor` token | [odata.rs:404](../../libs/toolkit/src/api/odata.rs#L404) | Covered — `fuzz_odata_cursor` |
| OData `$orderby` signed tokens | [odata.rs:410](../../libs/toolkit/src/api/odata.rs#L410) | Covered — `fuzz_odata_orderby` |
| OData `$select` field list and unknown system-query-option rejection | [`parse_select`](../../libs/toolkit/src/api/odata.rs#L108), [`reject_unsupported_system_query_options`](../../libs/toolkit/src/api/odata.rs#L286) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| GTS identifiers and patterns inside registry documents | [`GtsId::try_new`](../../libs/toolkit-gts/src/local.rs#L165) and the pattern parser of the policy engine's compiled decisions | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Rego policy sources compiled from registry documents | [`compile_screened`](../../libs/toolkit-policy-evaluation/src/rego.rs#L166) behind the guard [`check_source`](../../libs/toolkit-policy-evaluation/src/rego_guard.rs#L150) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| CEL quota expressions | [`compile`](../../gears/system/quota-enforcement/plugins/quota-enforcement-engine-cel/src/lib.rs#L296) | Dispositioned — operator-configured policy, not request input ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |
| YAML application configuration | [`AppConfig::load_or_default`](../../libs/toolkit/src/bootstrap/config/mod.rs#L576) over the `StrictYaml` figment format at [config/mod.rs:543](../../libs/toolkit/src/bootstrap/config/mod.rs#L543), environment-variable password substitution at [config/mod.rs:746](../../libs/toolkit/src/bootstrap/config/mod.rs#L746) | Dispositioned — operator-controlled file ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |

### 3.2 Request and response bodies, uploaded files

| Input | Where it enters | Coverage |
|---|---|---|
| Uploaded documents — the HTML format | [`/file-parser/v1/upload`](../../gears/file-parser/file-parser/src/api/rest/routes.rs#L84) and [`/file-parser/v1/parse-local`](../../gears/file-parser/file-parser/src/api/rest/routes.rs#L58) ([handlers.rs:102](../../gears/file-parser/file-parser/src/api/rest/handlers.rs#L102)); the handler treats the REST surface as "a public, untrusted-caller entry point — always detect" ([handlers.rs:133-135](../../gears/file-parser/file-parser/src/api/rest/handlers.rs#L133-L135)) | Target added — `fuzz_html_parser` |
| Uploaded documents — PDF | The [`Pdf`](../../gears/file-parser/file-parser/src/infra/parsers/pdf/mod.rs) format reads through libpdfium; the build downloads the library from a pinned release and embeds it ([file-parser build.rs](../../gears/file-parser/file-parser/build.rs)) | Dispositioned — prebuilt upstream binary the sanitizer cannot instrument ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |
| Uploaded documents — DOCX, PPTX, XLSX (OOXML containers), legacy XLS/XLSB workbooks | The `ooxml` and `spreadsheet` format modules of the file-parser gear, behind the same [`DocumentFormat`](../../gears/file-parser/file-parser/src/infra/parsers/backend.rs#L22) trait (for example the [XLSB reader](../../gears/file-parser/file-parser/src/infra/parsers/spreadsheet/xlsb.rs)) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Server-sent-events byte streams from LLM and contract peers | [`parse_sse_stream`](../../libs/toolkit-contract/src/runtime/sse.rs#L131) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `multipart/mixed` streams | [`parse_multipart_stream`](../../libs/toolkit-contract/src/runtime/multipart.rs#L235) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `application/problem+json` bodies of out-of-process gear responses | Deserialized by the canonical-error middleware at [canonical_error_layer.rs:182](../../libs/toolkit/src/api/canonical_error_layer.rs#L182) | Dispositioned — plain serde deserialization ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |

### 3.3 Tokens and credentials

| Input | Where it enters | Coverage |
|---|---|---|
| OData cursor and `$orderby` tokens | §3.1 | Covered — `fuzz_odata_cursor`, `fuzz_odata_orderby` |
| JWT header, pre-parse before signature verification | [`decode_header_with_handler`](../../libs/toolkit-auth/src/providers/jwks.rs#L489) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| JWT claims (issuer, audience, expiry) | [`validate_claims`](../../libs/toolkit-auth/src/validation.rs#L45) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| gRPC `x-secctx-bin` security-context blob | [`decode_bin`](../../libs/toolkit-security/src/bin_codec.rs#L79), extracted from gRPC metadata by [`extract_secctx`](../../libs/toolkit-transport-grpc/src/lib.rs#L128) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| file-storage upload tokens | [`verify_with_grace`](../../gears/file-storage/file-storage/src/infra/signed_url/mod.rs#L214) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |

### 3.4 Headers and per-request metadata

| Input | Where it enters | Coverage |
|---|---|---|
| Inbound header set at the OAGW proxy | [`sanitize_request_headers`](../../libs/toolkit-http-proxy/src/sanitize.rs#L200) at [service.rs:1612](../../gears/system/oagw/oagw/src/infra/proxy/service.rs#L1612) | Covered — `fuzz_http_proxy_sanitize` |
| `traceparent` and request-id headers | [`parse_trace_id`](../../libs/toolkit-trace-context/src/lib.rs#L115), [`extract_trace_id`](../../libs/toolkit-trace-context/src/lib.rs#L94), [`extract_request_id`](../../libs/toolkit-trace-context/src/lib.rs#L264) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `x-forwarded-for` / `x-real-ip` client-address resolution | The api-gateway [client-ip middleware](../../gears/system/api-gateway/src/middleware/client_ip.rs#L52) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Upstream response `Retry-After` | [`parse_retry_after`](../../libs/toolkit-http/src/response.rs#L23) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| OAGW client query string re-encoding | [`RequestQuery::parse`](../../gears/system/oagw/oagw/src/infra/proxy/service.rs#L487) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |

### 3.5 What the map does not list

Bodies and query strings whose only repo-side code is a `serde` derive (typed JSON extractors,
typed response structs) are not separate rows: the deserializer is upstream `serde_json`, and
the repo's own logic starts after a typed value exists. The same applies to TLS record and
certificate parsing (upstream `rustls` and the FIPS providers) and to compression
(upstream, behind the body-size caps in [`toolkit-http`](../../libs/toolkit/src)). The map
lists repo-owned parsers — hand-written grammars, framing codecs, token codecs, and format
converters — because that is the code a fuzz target can exercise directly.

## 4. Gaps

### 4.1 Follow-up targets, ranked

Each row below is a pure (or runtime-only) parse over bytes or `str` that a libFuzzer harness
can drive without a database or a network peer, in the order we suggest adding them; each
links its entry point in §3.

1. SSE stream framing (`parse_sse_stream`) and `multipart/mixed` framing
   (`parse_multipart_stream`) — byte-level framing codecs on peer-response paths.
2. JWT header pre-parse (`decode_header_with_handler`) and claims validation
   (`validate_claims`) — the token path every request bearing a bearer token takes.
3. The binary security-context codec (`decode_bin`) — the repo-owned decoder behind
   [`extract_secctx`](../../libs/toolkit-transport-grpc/src/lib.rs#L128).
4. The OOXML and legacy-spreadsheet document formats — the remaining upload formats of the
   file-parser gear.
5. GTS identifiers/patterns and Rego sources — the registry-document grammar.
6. `$select` and system-query-option rejection; `traceparent`/request-id; client-address
   headers; `Retry-After`; OAGW query re-encoding — small pure parsers, cheap targets.

### 4.2 Dispositions: why a target is not worth adding today

| Input | Reason |
|---|---|
| PDF documents | The format's parsing happens inside libpdfium, a prebuilt C++ binary that the build downloads from a pinned, SHA-256-verified release and embeds ([build.rs](../../gears/file-parser/file-parser/build.rs)) — so the library is already present in the fuzz graph, but as an upstream binary the sanitizer cannot instrument. A target over it would exercise un-instrumented upstream code; the repo-owned PDF code arranges the lines pdfium reports. Revisit together with [#6445](https://github.com/constructorfabric/gears-rust/issues/6445), which reworks the fuzz CI. |
| YAML application configuration | The YAML parser is upstream (`figment`'s YAML format with the `serde-saphyr` deserializer); the repo-owned part is the `StrictYaml` format wrapper and the environment-variable password substitution ([config/mod.rs:543](../../libs/toolkit/src/bootstrap/config/mod.rs#L543), [746](../../libs/toolkit/src/bootstrap/config/mod.rs#L746)). The input is an operator-controlled file, not request bytes, so the value of a target over the thin repo-owned wrapper is low; revisit if the configuration grammar grows. |
| `fuzz_json_config` (declared name) | No repo-owned JSON configuration parser exists at this revision: configuration is YAML plus environment ([config/mod.rs:576](../../libs/toolkit/src/bootstrap/config/mod.rs#L576)). The tables in [TESTING.md §6.2](../TESTING.md#62-targets) and [`tools/fuzz/README.md`](../../tools/fuzz/README.md) are corrected by this change. |
| `fuzz_markdown_parser` (declared name) | The file-parser's markdown module is a renderer — it converts an already-parsed [`ParsedDocument`](../../gears/file-parser/file-parser/src/domain/markdown.rs) to Markdown output; no markdown-input parser exists to fuzz. |
| `application/problem+json` and other serde-only bodies | See [§3.5](#35-what-the-map-does-not-list). |
| CEL quota expressions | Compiled from operator-managed quota policy configuration, not from request bytes ([compile](../../gears/system/quota-enforcement/plugins/quota-enforcement-engine-cel/src/lib.rs#L296)); the CEL parser is also upstream. |

## 5. Crash triage process

A **crash** is a fuzz run that stops with a panic or abort, a sanitizer report
(memory-safety violation, detected leak), a stack overflow, or an out-of-memory/timeout report
from libFuzzer. A parse error — `Err(...)` from the fuzzed parser — is the expected outcome of
malformed input and is not a finding.

When a crash appears:

1. **Intake.** In CI, the ClusterFuzzLite job fails and uploads the crash inputs as the
   `fuzzing-crashes-<sanitizer>-<sha>` artifact ([clusterfuzzlite.yml:62-71](../../.github/workflows/clusterfuzzlite.yml#L62-L71)).
   Locally, `make fuzz` / `make fuzz-run` write them under `tools/fuzz/artifacts/`
   ([gears.mk:895](../../.gears-dna/gears.mk#L895)). Anyone can report crashes the same way as
   any other security-relevant finding: [SECURITY.md](../../SECURITY.md).
2. **Reproduce and minimize.** Re-run the target on the artifact input
   (`cargo fuzz run <target> -- <crash-file>`), minimize with libFuzzer's `-minimize_crash=1`,
   and record the minimized input, the target, the sanitizer and the commit hash.
3. **Classify and record.** Record in this document's [§6](#6-crash-record) (after the window
   closes, in the next edition) and in the tracking issue for the fix: the target, the
   minimized input, the crash class (panic / sanitizer report / OOM), the affected
   crates and the disposition:
   - **Fix here** — the defect is in a repo-owned parser; land the fix with a regression
     test that feeds the minimized input to the parser.
   - **Report upstream** — the defect is in a dependency's parser; file or link the upstream
     issue, note the affected version range in the dependency policy, and keep the crash
     input as the regression check until the upgraded dependency lands.
   - **Not a defect** — the input stays inside a documented limit rather than revealing a
     defect (for example, a size cap doing its job); record the reasoning.
4. **Severity.** A crash in a parser reachable from a shipped server's network surface is
   security-relevant: report it under [SECURITY.md](../../SECURITY.md) rather than as a plain
   issue. Denial-of-service potential (quadratic or unbounded work before a limit applies) is
   triaged with the same care as memory unsafety.

## 6. Crash record

**Window: 2026-09-16 through 2026-12-15 (90 days), measured 2026-12-15.** Reproduction
commands: [§8](#8-reproducing-this-record).

- The ClusterFuzzLite workflow recorded **2,623 concluded runs** in the window, enumerated one
  day at a time ([§8](#8-reproducing-this-record)): 2,067 successful, 374 cancelled
  (superseded by a newer run of the same pull request), 32 awaiting maintainer approval for a
  first-time contributor fork (`action_required`), 149 failed, and 1 that could not start
  (`startup_failure`) — plus one run still in flight at measurement time.
- **No run failed in its fuzzing step.** Every failed or non-started run in the window is
  classified below. **Zero crashes were reported by CI fuzzing in the window.** The issue
  tracker holds no crash report for the window either: a full-text search of the repository's
  issues for "fuzz" created in the window returns five items
  ([#5485](https://github.com/constructorfabric/gears-rust/issues/5485),
  [#5486](https://github.com/constructorfabric/gears-rust/issues/5486),
  [#6313](https://github.com/constructorfabric/gears-rust/issues/6313),
  [#6445](https://github.com/constructorfabric/gears-rust/issues/6445),
  [#6562](https://github.com/constructorfabric/gears-rust/issues/6562)) — planning and
  process issues, none a crash report.
- The window's 150 runs that did not complete normally — 149 `failure` plus 1
  `startup_failure` — are:

| Class | Runs | What happened |
|---|---|---|
| Fuzzing step failed | **0** | — |
| Failed with no job record | 132 | GitHub marked the run `failure` but created no job, so no fuzzer ever started: 122 on `release-plz-*` release-automation branches and 10 on short-lived feature branches. These are typically marked about 30 days after the run was created (several sampled runs carry `updated_at` exactly 30 days past `run_started_at`) — scheduling artifacts of the runner queue, not fuzzing outcomes. |
| `Build Fuzzers` step failed | 14 | The build step failed before any fuzzer ran: 13 with package-download failures against the Ubuntu mirrors while the [base image](../../.clusterfuzzlite/Dockerfile) installed system packages, and 1 (run 38662693198) with a `git clone` failure inside ClusterFuzzLite's own build tooling. No Rust compilation error appears in any of the 14 (verified in each step log on 2026-12-15 — run logs expire; the run ids are in [§8](#8-reproducing-this-record)). The affected pull requests: [#5251](https://github.com/constructorfabric/gears-rust/pull/5251), [#5299](https://github.com/constructorfabric/gears-rust/pull/5299), [#5641](https://github.com/constructorfabric/gears-rust/pull/5641), [#5810](https://github.com/constructorfabric/gears-rust/pull/5810), [#5862](https://github.com/constructorfabric/gears-rust/pull/5862), [#5906](https://github.com/constructorfabric/gears-rust/pull/5906), [#5910](https://github.com/constructorfabric/gears-rust/pull/5910), [#5912](https://github.com/constructorfabric/gears-rust/pull/5912), [#6152](https://github.com/constructorfabric/gears-rust/pull/6152), [#6157](https://github.com/constructorfabric/gears-rust/pull/6157), [#6167](https://github.com/constructorfabric/gears-rust/pull/6167), [#6168](https://github.com/constructorfabric/gears-rust/pull/6168) — ten later merged, one closed unmerged, one open. |
| Stopped without any step conclusion | 3 | Two runs were stopped at the job's 60-minute `timeout-minutes` after 69 and 77 minutes, and one lost its runner after 17 minutes (runs 37370260515, 37632359068, 37646810996). A run stopped by a timeout or an infrastructure error is not a crash finding. |
| Could not start (`startup_failure`) | 1 | GitHub failed to launch run 47900024481 (2026-12-07, pull request [#6209](https://github.com/constructorfabric/gears-rust/pull/6209)): the run failed the moment it started, created no job, and the pull request touches no workflow file, while other runs of the same workflow started normally that day. An Actions-side launch failure, not a fuzzing outcome. |

Limitations: artifact retention (30 days) and log retention bound how far back individual run
logs can be checked; the run-level conclusions remain queryable over the full window with the
commands in [§8](#8-reproducing-this-record). This edition covers CI fuzzing only — the only
fuzzing the project runs on unattended infrastructure today.

## 7. Ownership, cadence, and acknowledgement

- **Owner of record:** @ainetx (assignee of [#6562](https://github.com/constructorfabric/gears-rust/issues/6562)).
- **Cadence:** the crash record in §6 is re-measured at least quarterly and whenever the fuzz
  targets, the fuzz workflow or the crash-intake path change; the input map in §3 is updated
  whenever a new repo-owned parser of untrusted input lands (the contributor checklist in
  [TESTING.md §10](../TESTING.md#10-contributor-checklist) requires fuzz-target updates when
  parser/validator logic changes).
- **Acknowledgement record:**

| Date | Edition | Recorded by |
|---|---|---|
| 2026-12-15 | Initial edition: 5 targets over the primary-input map; zero crashes in the 90-day window; gaps dispositioned in §4 | prepared with [#6562](https://github.com/constructorfabric/gears-rust/issues/6562) |

Merging the pull request that carries this document records the acknowledgement above.

## 8. Reproducing this record

```bash
# The window is enumerated ONE DAY AT A TIME: a range query returns at most the 1,000 most
# recent runs of the query even when it reports a larger total, and the multi-week queries
# of this window exceed that cap (the busiest single day is 87 runs). Per day
# (2026-09-16 .. 2026-12-15, one call per day):
gh api "repos/constructorfabric/gears-rust/actions/workflows/clusterfuzzlite.yml/runs?created=2026-12-07..2026-12-07&per_page=100" --paginate \
  --jq '.workflow_runs[] | [.id, .conclusion] | @tsv'
# summed over the 91 days on 2026-12-15: 2,067 success, 374 cancelled, 32 action_required,
# 149 failure, 1 startup_failure (2,623 concluded), plus 1 run in flight.
# Class of one failed run — no job record, failed build step, or stopped job:
gh api "repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs" \
  --jq '[.total_count, [.jobs[0].steps[]? | select(.conclusion=="failure") | .name]]'
# Issue search for crash reports in the window (returns #5485, #5486, #6313, #6445, #6562):
gh search issues --repo constructorfabric/gears-rust "fuzz" --created ">2026-09-16" --json number,title
```

The failure classification reads each failed run's jobs (and, for the build-step class, its
step logs). The 14 build-step failures whose logs were read on 2026-12-15: runs 37667061387,
38662693198, 42761209494, 43030304562, 43031052041, 43035390521, 43036368600, 43044461167,
43050565656, 43058956226, 46423871245, 46424817254, 46673096919, 46684076042.

Local fuzz run of the target added by this change (macOS, address sanitizer, 31 seconds):
162,236 executions, no crash, no leak report — `make fuzz-run FUZZ_TARGET=fuzz_html_parser`.

## Sources

- Fuzz targets and their entry points: [`tools/fuzz/fuzz_targets/`](../../tools/fuzz/fuzz_targets/), [`libs/toolkit-odata/src/lib.rs`](../../libs/toolkit-odata/src/lib.rs), [`libs/toolkit/src/api/odata.rs`](../../libs/toolkit/src/api/odata.rs), [`libs/toolkit-http-proxy/src/sanitize.rs`](../../libs/toolkit-http-proxy/src/sanitize.rs), [`gears/file-parser/file-parser/src/infra/parsers/`](../../gears/file-parser/file-parser/src/infra/parsers/)
- CI wiring: [`.github/workflows/clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`.clusterfuzzlite/build.sh`](../../.clusterfuzzlite/build.sh), [`.clusterfuzzlite/Dockerfile`](../../.clusterfuzzlite/Dockerfile), [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk), [`gears-rust.mk`](../../gears-rust.mk)
- Parser entry points cited in §3: [`libs/toolkit-trace-context/src/lib.rs`](../../libs/toolkit-trace-context/src/lib.rs), [`libs/toolkit-auth/src/`](../../libs/toolkit-auth/), [`libs/toolkit-security/src/bin_codec.rs`](../../libs/toolkit-security/src/bin_codec.rs), [`libs/toolkit-transport-grpc/src/lib.rs`](../../libs/toolkit-transport-grpc/src/lib.rs), [`libs/toolkit-contract/src/runtime/`](../../libs/toolkit-contract/src/runtime/), [`libs/toolkit-http/src/response.rs`](../../libs/toolkit-http/src/response.rs), [`libs/toolkit-gts/src/local.rs`](../../libs/toolkit-gts/src/local.rs), [`libs/toolkit-policy-evaluation/src/`](../../libs/toolkit-policy-evaluation/src/), [`gears/system/api-gateway/src/middleware/client_ip.rs`](../../gears/system/api-gateway/src/middleware/client_ip.rs), [`gears/file-storage/file-storage/src/infra/signed_url/mod.rs`](../../gears/file-storage/file-storage/src/infra/signed_url/mod.rs)
- Policy and process: [`SECURITY.md`](../../SECURITY.md) (§10, vulnerability reporting), [`docs/TESTING.md`](../TESTING.md) (§6), [#6445](https://github.com/constructorfabric/gears-rust/issues/6445) (fuzz CI rework), [#6562](https://github.com/constructorfabric/gears-rust/issues/6562) (this document's issue)
- Framework anchors: [OWASP SAMM 2.2 V-RT-B](https://owaspsamm.org/model/verification/requirements-driven-testing/stream-b/) · NIST SSDF 1.1 [PW.8.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=24) / [RV.1.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25)
