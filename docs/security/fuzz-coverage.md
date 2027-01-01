# Fuzzing Coverage of Primary Untrusted Inputs

> Source: [`tools/fuzz/`](../../tools/fuzz/) · CI workflow: [`.github/workflows/clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml) · Target list: [SECURITY.md §10](./SECURITY.md#10-continuous-fuzzing) · Test policy: [15_testing_and_ci.md §6](../toolkit_unified_system/15_testing_and_ci.md#6-fuzz-testing) · Reporting a vulnerability: [`SECURITY.md`](../../SECURITY.md)
> Prepared for [#6562](https://github.com/constructorfabric/gears-rust/issues/6562). Framework anchors: [OWASP SAMM 2.2 V-RT-B](https://owaspsamm.org/model/verification/requirements-driven-testing/stream-b/), Level 1 · NIST SSDF 1.1 [PW.8.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=24) / [RV.1.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25).

The map connects primary inputs to the parser exercised by each harness.
Coverage here means a call to that parser. It says nothing about branch coverage,
the surrounding handler or whether a particular input was tried.

## 1. Scope, method, and coverage states

The review compares the [harnesses](../../tools/fuzz/fuzz_targets/) with the
request, response, token, document and configuration paths linked below.
The [example server](../../apps/cf-gears-example-server/src/registered_gears.rs)
and [flight control](../../apps/cf-gears-flight-control/src/registered_gears.rs)
register different sets of gears. An input applies where its gear is enabled.

Each input carries one coverage state:

- **Covered** — a fuzz target exercises its parser ([§2](#2-fuzz-targets-in-place)).
- **Target added** — the parser was uncovered when this document was prepared; this
  change adds its target.
- **Follow-up** — uncovered; a target is worth adding and is listed in [§4.1](#41-follow-up-targets-ranked).
- **Dispositioned** — uncovered with a recorded reason in [§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today).

## 2. Fuzz targets in place

The targets live in [`tools/fuzz/fuzz_targets/`](../../tools/fuzz/fuzz_targets/) as
cargo-fuzz harnesses ([cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html), libFuzzer).
Use `cargo fuzz list --fuzz-dir tools/fuzz` for the live list.
The [manifest](../../tools/fuzz/Cargo.toml) maps each name to its harness.
The CI column indicates inclusion in the build and run configuration.

| Target | What it exercises | Entry point | Runs in CI |
|---|---|---|---|
| `fuzz_odata_filter` | OData `$filter` string → filter AST | [`parse_filter_string`](../../libs/toolkit-odata/src/lib.rs), reached from the `$filter` branch of [`extract_odata_query`](../../libs/toolkit/src/api/odata.rs) | yes |
| `fuzz_odata_cursor` | Pagination cursor token (base64url + JSON) | [`CursorV1::decode`](../../libs/toolkit-odata/src/lib.rs), reached from the `$cursor` branch of [`extract_odata_query`](../../libs/toolkit/src/api/odata.rs) | yes |
| `fuzz_odata_orderby` | The sort-key list (`s`) of a pagination cursor, each key with a `+` or `-` direction prefix | [`ODataOrderBy::from_signed_tokens`](../../libs/toolkit-odata/src/lib.rs), called by a [list handler](../../gears/credstore/credstore/src/domain/secret/service/list.rs) on the decoded cursor's `s` field; the `$orderby` query parameter takes another path, [`parse_orderby`](../../libs/toolkit/src/api/odata.rs), which this target does not exercise | yes |
| `fuzz_http_proxy_sanitize` | OAGW request-header sanitizer: checks removal and normalization, including the rules for trailers and WebSocket upgrades | [`sanitize_request_headers`](../../libs/toolkit-http-proxy/src/sanitize.rs), called by the proxy engine at [`service.rs`](../../gears/system/oagw/oagw/src/infra/proxy/service.rs); the harness [asserts the sanitizer's invariants](../../tools/fuzz/fuzz_targets/fuzz_http_proxy_sanitize.rs) on the output | yes |
| `fuzz_html_parser` | Uploaded HTML documents: tokenizer, entity decoding, charset sniffing, tree building, block conversion | [Html](../../gears/file-parser/file-parser/src/infra/parsers/html/mod.rs) implements [DocumentFormat](../../gears/file-parser/file-parser/src/infra/parsers/backend.rs). The [harness](../../tools/fuzz/fuzz_targets/fuzz_html_parser.rs) calls its `read` method directly with a content type hint and bounded bytes. | yes |

The [workflow](../../.github/workflows/clusterfuzzlite.yml) defines the PR
path filters, manual trigger, sanitizer, time budget and failure artifact.
The [build script](../../.clusterfuzzlite/build.sh) builds the targets and
copies binaries to the output directory. For local runs use `make fuzz`
or `make fuzz-run FUZZ_TARGET=<name>` from the repository root
([make rules](../../.gears-dna/gears.mk)).

## 3. Input-to-target map

### 3.1 Query languages and query parameters

| Input | Where it enters | Coverage |
|---|---|---|
| OData `$filter` expression | [`extract_odata_query`](../../libs/toolkit/src/api/odata.rs) — the shared extractor behind list endpoints of the gears that serve OData queries; node budget `MAX_NODES` at [odata.rs](../../libs/toolkit/src/api/odata.rs) | Covered — `fuzz_odata_filter` |
| OData `$cursor` token | the `$cursor` branch of [`extract_odata_query`](../../libs/toolkit/src/api/odata.rs) | Covered — `fuzz_odata_cursor` |
| Sort-key list inside a `$cursor` token | [`ODataOrderBy::from_signed_tokens`](../../libs/toolkit-odata/src/lib.rs) | Covered — `fuzz_odata_orderby` |
| OData `$orderby` clause | [`parse_orderby`](../../libs/toolkit/src/api/odata.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| OData `$select` field list and unknown system-query-option rejection | [`parse_select`](../../libs/toolkit/src/api/odata.rs), [`reject_unsupported_system_query_options`](../../libs/toolkit/src/api/odata.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Local GTS declarations and policy resource patterns | [`GtsId::try_new`](../../libs/toolkit-gts/src/local.rs) in `DeclarationMerge::add_source` and [`GtsIdPattern::try_new`](../../gears/system/policy-engine/policy-engine/src/domain/decision/compiled.rs) in policy compilation | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Rego sources in [policy documents](../../gears/system/policy-engine/policy-engine/src/domain/decision/compiled.rs) | [`compile_screened`](../../libs/toolkit-policy-evaluation/src/rego.rs) calls the backend, which applies [`check_source`](../../libs/toolkit-policy-evaluation/src/rego_guard.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| CEL quota expressions in [policy requests](../../gears/system/quota-enforcement/quota-enforcement/src/api/rest/policies.rs) | [`compile`](../../gears/system/quota-enforcement/plugins/quota-enforcement-engine-cel/src/lib.rs), after [policy validation](../../gears/system/quota-enforcement/quota-enforcement/src/domain/policies.rs) calls the engine and it checks length and nesting | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| YAML application configuration | [`AppConfig::load_or_default`](../../libs/toolkit/src/bootstrap/config/mod.rs) loads a supplied file through `StrictYaml`. The separate `resolve_password` helper expands environment references in [config/mod.rs](../../libs/toolkit/src/bootstrap/config/mod.rs) | Dispositioned — operator-controlled file ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |

### 3.2 Request and response bodies, uploaded files

| Input | Where it enters | Coverage |
|---|---|---|
| HTML uploads and local files | [`/file-parser/v1/upload`](../../gears/file-parser/file-parser/src/api/rest/routes.rs) and [`/file-parser/v1/parse-local`](../../gears/file-parser/file-parser/src/api/rest/routes.rs) ([handlers.rs](../../gears/file-parser/file-parser/src/api/rest/handlers.rs)). The [gear](../../gears/file-parser/file-parser/src/gear.rs) registers the HTML parser. The harness skips detection and routing. | Target added — `fuzz_html_parser` |
| Uploaded documents — PDF | The [`Pdf`](../../gears/file-parser/file-parser/src/infra/parsers/pdf/mod.rs) format reads through libpdfium; the build downloads the library from a pinned release and embeds it ([file-parser build.rs](../../gears/file-parser/file-parser/build.rs)) | Dispositioned — prebuilt upstream binary the sanitizer cannot instrument ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |
| Uploaded documents — DOCX, PPTX, XLSX (OOXML containers), legacy XLS/XLSB workbooks | The `docx_parser`, `pptx` and `spreadsheet` modules share the `ooxml` package reader for OOXML files. Legacy XLS has a separate reader. These formats implement the same [`DocumentFormat`](../../gears/file-parser/file-parser/src/infra/parsers/backend.rs) trait (for example the [XLSB reader](../../gears/file-parser/file-parser/src/infra/parsers/spreadsheet/xlsb.rs)) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Server-sent-events byte streams from [contract peers](../../libs/toolkit-contract/src/runtime/client.rs) | [`parse_sse_stream_with_id`](../../libs/toolkit-contract/src/runtime/sse.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Server-sent-events byte streams from upstream providers (for example the [mini-chat adapters](../../gears/mini-chat/mini-chat/src/infra/llm/providers/openai_chat.rs)) | [`ServerEventsStream::from_response`](../../gears/system/oagw/oagw-sdk/src/sse/stream.rs) calls through to [`parse_server_events_stream`](../../gears/system/oagw/oagw-sdk/src/sse/parse.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `multipart/mixed` streams | [Contract client](../../libs/toolkit-contract/src/runtime/client.rs) calling [`parse_multipart_stream`](../../libs/toolkit-contract/src/runtime/multipart.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `application/problem+json` bodies passing through the response middleware | Deserialized by the canonical-error middleware at [canonical_error_layer.rs](../../libs/toolkit/src/api/canonical_error_layer.rs) | Dispositioned — plain serde deserialization ([§4.2](#42-dispositions-why-a-target-is-not-worth-adding-today)) |

### 3.3 Tokens and credentials

| Input | Where it enters | Coverage |
|---|---|---|
| OData cursor token and its sort-key list | §3.1 | Covered — `fuzz_odata_cursor`, `fuzz_odata_orderby` |
| JWT header in the JWKS provider | `validate_and_decode` uses `decode_header` by default or, with a handler, [`decode_header_with_handler`](../../libs/toolkit-auth/src/providers/jwks.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| JWT claims in the JWKS provider | [`validate_token`](../../libs/toolkit-auth/src/providers/jwks.rs) reads claims into a JSON value | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| gRPC `x-secctx-bin` security-context blob | [`decode_bin`](../../libs/toolkit-security/src/bin_codec.rs), extracted from gRPC metadata by [`extract_secctx`](../../libs/toolkit-transport-grpc/src/lib.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| file-storage [upload tokens](../../gears/file-storage/file-storage/src/api/rest/handlers.rs) | [`verify_with_grace`](../../gears/file-storage/file-storage/src/infra/signed_url/mod.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |

### 3.4 Headers and per-request metadata

| Input | Where it enters | Coverage |
|---|---|---|
| Inbound header set at the OAGW proxy | [`sanitize_request_headers`](../../libs/toolkit-http-proxy/src/sanitize.rs) at [`service.rs`](../../gears/system/oagw/oagw/src/infra/proxy/service.rs) | Covered — `fuzz_http_proxy_sanitize` |
| `traceparent` and request-id headers | [`parse_trace_id`](../../libs/toolkit-trace-context/src/lib.rs), [`extract_trace_id`](../../libs/toolkit-trace-context/src/lib.rs), [`extract_request_id`](../../libs/toolkit-trace-context/src/lib.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `x-forwarded-for` / `x-real-ip` client-address resolution | The api-gateway [client-ip middleware](../../gears/system/api-gateway/src/middleware/client_ip.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| Upstream response `Retry-After` | [`parse_retry_after`](../../libs/toolkit-http/src/response.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| OAGW client query string re-encoding | [`RequestQuery::parse`](../../gears/system/oagw/oagw/src/infra/proxy/service.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |
| `Range` header of a file-storage download | [`range::parse`](../../gears/file-storage/file-storage/src/infra/content/range.rs), called by the [sidecar](../../gears/file-storage/file-storage/src/bin/sidecar.rs) | Follow-up ([§4.1](#41-follow-up-targets-ranked)) |

### 3.5 What the map does not list

Bodies and query strings whose only repo-side code is a `serde` derive (typed JSON extractors,
typed response structs) are not separate rows: the deserializer is upstream `serde_json`, and
the repo's own logic starts after a typed value exists. The map also excludes upstream TLS and compression codecs.
The map lists the primary repo-owned parsers — hand-written grammars, framing codecs, token codecs, and format
converters — because that is the code a fuzz target can exercise directly. It is not an inventory of every parser.

## 4. Gaps

### 4.1 Follow-up targets, ranked

The following inputs have no dedicated harness. Section 3 links the entry points.
Some would need a test adapter for private functions or state.

1. SSE stream framing (`parse_sse_stream_with_id`, `parse_server_events_stream`) and `multipart/mixed` framing
   (`parse_multipart_stream`) — byte-level framing codecs on peer and provider response paths.
2. JWKS header handling and token decoding, and file-storage upload token verification.
3. The binary security-context codec (`decode_bin`) — the repo-owned decoder behind
   [`extract_secctx`](../../libs/toolkit-transport-grpc/src/lib.rs).
4. The OOXML and legacy-spreadsheet document formats — upload formats handled by the
   file-parser gear.
5. GTS identifiers/patterns, Rego sources and CEL quota expressions — declaration and policy document parsing.
6. Query options (including `parse_orderby`), trace and request IDs, client-address
   headers, `Range`, `Retry-After` and OAGW query re-encoding.

### 4.2 Dispositions: why a target is not worth adding today

| Input | Reason |
|---|---|
| Plain text and images | The [text parser](../../gears/file-parser/file-parser/src/infra/parsers/plain_text.rs) uses standard UTF-8 decoding. The [image parser](../../gears/file-parser/file-parser/src/infra/parsers/image_parser.rs) treats bytes as opaque. Neither has a dedicated target. |
| PDF documents | The format's parsing happens inside libpdfium, a prebuilt C++ binary that the build downloads from a pinned, SHA-256-verified release and embeds ([build.rs](../../gears/file-parser/file-parser/build.rs)) — so the library is already present in the fuzz graph, but as an upstream binary the sanitizer cannot instrument. A target over it would exercise un-instrumented upstream code; the repo-owned PDF code arranges the lines pdfium reports. Revisit together with [#6445](https://github.com/constructorfabric/gears-rust/issues/6445), which reworks the fuzz CI. |
| YAML application configuration | The `StrictYaml` Figment provider uses `serde-saphyr` ([config/mod.rs](../../libs/toolkit/src/bootstrap/config/mod.rs)). The input is an operator-controlled file, not request bytes, so the value of a target over the thin repo-owned wrapper is low; revisit if the configuration grammar grows. |
| JSON configuration | The [application configuration loader](../../libs/toolkit/src/bootstrap/config/mod.rs) reads YAML. A JSON target would exercise a different format. |
| Markdown output | The file-parser's markdown module is a renderer — it converts an already-parsed [`ParsedDocument`](../../gears/file-parser/file-parser/src/domain/markdown.rs) to Markdown output; a Markdown input target would miss this path. |
| `application/problem+json` and other serde-only bodies | See [§3.5](#35-what-the-map-does-not-list). |

## 5. Crash triage process

A **crash** is a fuzz run that stops with a panic or abort, a sanitizer report
(memory-safety violation, detected leak), a stack overflow, or an out-of-memory/timeout report
from libFuzzer. A parse error — `Err(...)` from the fuzzed parser — is the expected outcome of
malformed input and is not a finding.

When a crash appears:

1. **Intake.** In CI, read the failed `Run Fuzzers` step log for the target and
   stack trace. A small input may appear on a `Base64:` line. The
   [workflow](../../.github/workflows/clusterfuzzlite.yml) uploads `build-out/`
   as `fuzzing-crashes-<sanitizer>-<sha>`. This contains the built targets.
   [ClusterFuzzLite](https://github.com/google/oss-fuzz/blob/master/infra/cifuzz/workspace_utils.py)
   saves crash inputs separately under `out/artifacts/`, outside that upload.
   If the log lacks the input, run the same target locally.
   [`make fuzz` and `make fuzz-run`](../../.gears-dna/gears.mk) save local crash
   inputs under `tools/fuzz/artifacts/`. Report crashes privately under
   [SECURITY.md](../../SECURITY.md).
2. **Reproduce and minimize.** Re-run the target on the input
   (from `tools/fuzz`, use `cargo fuzz run --fuzz-dir . <target> <crash-file>`),
   minimize with libFuzzer's `-minimize_crash=1`,
   and record the minimized input, the target, the sanitizer and the commit hash.
3. **Classify and record.** Keep the input and technical details in the private
   report. Record the target, crash class, affected crates, owner and decision.
   Include only information cleared for disclosure in the next quarterly record.
   - **Fix here** — the defect is in a repo-owned parser; land the fix with a regression
     test that feeds the minimized input to the parser.
   - **Report upstream** — the defect is in a dependency's parser; use the upstream private
     reporting channel, note the affected version range in the dependency policy, and keep the crash
     input as the regression check until the upgraded dependency lands.
   - **Not a defect** — the input stays inside a documented limit rather than revealing a
     defect (for example, a size cap doing its job); record the reasoning.
4. **Severity.** A crash in a parser reachable from a shipped server's network surface is
   security-relevant: report it under [SECURITY.md](../../SECURITY.md) rather than as a plain
   issue. Denial-of-service potential (quadratic or unbounded work before a limit applies) is
   triaged with the same care as memory unsafety.

## 6. Crash record

**2026-10-01 through 2026-12-29, measured on December 29 (90 calendar days).**
The [workflow history](https://github.com/constructorfabric/gears-rust/actions/workflows/clusterfuzzlite.yml)
and [public issues](https://github.com/constructorfabric/gears-rust/issues) reviewed below
showed no reported crash to triage.

| Run record | Runs | Evidence |
|---|---:|---|
| Build failed | 15 | The run step was skipped. |
| No jobs returned | 96 | No step result was available, including for the startup failure. |
| Job without a recorded run step | 3 | No fuzzing result was available. |

These are the 113 failed runs and one startup failure. No run had a timed-out
conclusion at the workflow level. Missing results do not establish success.
The [runner](https://github.com/google/oss-fuzz/blob/master/infra/cifuzz/fuzz_target.py)
can leave a job green after a fuzzer timeout or a crash it cannot reproduce.
This review did not inspect logs of successful jobs.
This review covers public records available at measurement time. It cannot
establish whether a local run or a private report exists.

## 7. Ownership, cadence, and acknowledgement

[@ainetx](https://github.com/ainetx) owns the map and crash record for
[#6562](https://github.com/constructorfabric/gears-rust/issues/6562). Review date 2026-12-29.
Review both quarterly. The merge records acknowledgement.
Between reviews, follow the [contributor checklist](../toolkit_unified_system/15_testing_and_ci.md#10-contributor-checklist)
when parser or validator logic changes.

## 8. Reproducing this record

Check each unsuccessful run for a failed fuzzing step. Inspect its job log
and available artifacts if it reports a crash. Search public issues separately.
Include older issues and check when each crash was reported in the issue
or its comments. Count only reports from the review period. Leave the update
date open at the end so later activity cannot hide an earlier report.

```bash
set -eo pipefail
repo=constructorfabric/gears-rust
for state in failure startup_failure timed_out; do
  gh api --paginate "repos/$repo/actions/workflows/clusterfuzzlite.yml/runs?created=2026-10-01..2026-12-29&status=$state&per_page=100" \
    --jq '.workflow_runs[].id'
done | while read -r run; do
  gh api "repos/$repo/actions/runs/$run/jobs" |
    jq -c --arg run "$run" '[$run, .total_count, [.jobs[].steps[]? | select(.name | startswith("Run Fuzzers")) | .conclusion], [.jobs[].steps[]? | select(.conclusion=="failure") | .name]]'
done
for term in fuzz crash libFuzzer ClusterFuzzLite; do
  gh issue list -R "$repo" --state all --limit 1000 --json number,title \
    --search "$term in:title,body,comments created:<=2026-12-29 updated:>=2026-10-01"
done | jq -s 'add | unique_by(.number)'
```

## Sources

- Fuzz targets and their entry points: [`tools/fuzz/fuzz_targets/`](../../tools/fuzz/fuzz_targets/), [`libs/toolkit-odata/src/lib.rs`](../../libs/toolkit-odata/src/lib.rs), [`libs/toolkit/src/api/odata.rs`](../../libs/toolkit/src/api/odata.rs), [`libs/toolkit-http-proxy/src/sanitize.rs`](../../libs/toolkit-http-proxy/src/sanitize.rs), [`gears/file-parser/file-parser/src/infra/parsers/`](../../gears/file-parser/file-parser/src/infra/parsers/)
- CI wiring: [`.github/workflows/clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`.clusterfuzzlite/build.sh`](../../.clusterfuzzlite/build.sh), [`.clusterfuzzlite/Dockerfile`](../../.clusterfuzzlite/Dockerfile), [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk), [`gears-rust.mk`](../../gears-rust.mk)
- Parser entry points cited in §3: [`libs/toolkit-trace-context/src/lib.rs`](../../libs/toolkit-trace-context/src/lib.rs), [`libs/toolkit-auth/src/`](../../libs/toolkit-auth/), [`libs/toolkit-security/src/bin_codec.rs`](../../libs/toolkit-security/src/bin_codec.rs), [`libs/toolkit-transport-grpc/src/lib.rs`](../../libs/toolkit-transport-grpc/src/lib.rs), [`libs/toolkit-contract/src/runtime/`](../../libs/toolkit-contract/src/runtime/), [`libs/toolkit-http/src/response.rs`](../../libs/toolkit-http/src/response.rs), [`libs/toolkit-gts/src/local.rs`](../../libs/toolkit-gts/src/local.rs), [`libs/toolkit-policy-evaluation/src/`](../../libs/toolkit-policy-evaluation/src/), [`gears/system/api-gateway/src/middleware/client_ip.rs`](../../gears/system/api-gateway/src/middleware/client_ip.rs), [`gears/file-storage/file-storage/src/infra/signed_url/mod.rs`](../../gears/file-storage/file-storage/src/infra/signed_url/mod.rs)
- Policy and process: [`SECURITY.md`](../../SECURITY.md) (vulnerability reporting), [the testing guide](../toolkit_unified_system/15_testing_and_ci.md) (§6), [#6445](https://github.com/constructorfabric/gears-rust/issues/6445) (fuzz CI rework), [#6562](https://github.com/constructorfabric/gears-rust/issues/6562) (this document's issue)
- Framework anchors: [OWASP SAMM 2.2 V-RT-B](https://owaspsamm.org/model/verification/requirements-driven-testing/stream-b/) · NIST SSDF 1.1 [PW.8.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=24) / [RV.1.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25)
