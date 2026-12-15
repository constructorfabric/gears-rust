# PRD — File Parser

<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Glossary](#14-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
- [5. Functional Requirements](#5-functional-requirements)
  - [Document Upload](#document-upload)
  - [Format Support](#format-support)
  - [Plugin Extensibility](#plugin-extensibility)
  - [Content Extraction](#content-extraction)
  - [Markdown Rendering](#markdown-rendering)
  - [Local Path Security](#local-path-security)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [Performance](#performance)
  - [Scalability](#scalability)
  - [Reliability](#reliability)
  - [6.1 NFR Exclusions](#61-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [UC-001: Upload and Parse Document](#uc-001-upload-and-parse-document)
  - [UC-002: Parse Local File](#uc-002-parse-local-file)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [Appendix](#appendix)
  - [Change Log](#change-log)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

File Parser provides document parsing and content extraction capabilities for the Gears middleware. It is designed as a **parsing gateway with a plugin architecture**: the gateway exposes a stable REST API and routes each request to the appropriate parser plugin based on file extension. Plugins are self-contained implementations of the `FileParserBackend` trait; adding support for a new format or library requires only adding a new plugin — the gateway and REST API are unchanged.

### 1.2 Background / Problem Statement

Platform gears — most notably the Chat Engine and LLM Gateway — need to process user-uploaded documents as grounding material for AI responses. These documents arrive as binary uploads in varying formats (PDF, HTML, spreadsheets, presentations, Word documents, images, plain text).

The gear was designed from the start with extensibility in mind: the `FileParserBackend` trait defines the plugin contract, and `FileParserService` acts as the gateway that routes requests to the correct plugin.

An earlier version routed PDF, HTML, spreadsheets and presentations through the `kreuzberg` crate and DOCX through `docx-rust`. Both are gone. Uploaded documents are untrusted, and the general-purpose libraries tried for spreadsheets (calamine) and HTML (html5ever) sized allocations from values the file declares or ran super-linear algorithms on hostile input. The current version has one plugin per format: `SpreadsheetParser`, `HtmlParser`, `PptxParser` and `DocxParser` are the crate's own code with explicit resource limits, and `PdfParser` reads PDFs through libpdfium, embedded at build time. `PlainTextParser`, `ImageParser` and `StubParser` remain — all within the same gateway+plugin architecture.

### 1.3 Goals (Business Outcomes)

- Provide a single, unified REST API for document content extraction regardless of input format
- Support a plugin architecture that allows new parser backends to be added without changing the REST API or the gateway
- Return structured content that preserves document semantics (headings, lists, tables, inline annotations)
- Produce Markdown output suitable for injection into LLM prompts
- Enable downstream gears to process documents without understanding format-specific details
- Parse common formats with ≥ 95% accuracy; respond in < 5 s for documents < 10 MB

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Parsed block | A unit of structured document content: `Heading`, `Paragraph`, `ListItem`, `Table`, `CodeBlock`, `Quote`, `HorizontalRule`, `Image`, or `PageBreak` |
| Inline annotation | Span-level styling within text: bold, italic, underline, strikethrough, code, or hyperlink |
| IR (Intermediate Representation) | `ParsedDocument` — the internal data model produced by any parser plugin and consumed by the Markdown renderer |
| Parser plugin | A Rust struct implementing `FileParserBackend`; declares the extensions it handles and contains all format-specific logic |
| Parser gateway | `FileParserService` — routes each request to the correct plugin; contains no format-specific logic |
| libpdfium | PDFium as a native library (BSD-3-Clause), built by bblanchon/pdfium-binaries and embedded by the crate's build script; used by `PdfParser` |
| `ParseLimits` | Public struct of resource limits (ZIP sizes, nesting depth, table cells, pages, time, text) that the document parsers enforce on each input |
| `parse-local` | Endpoint family that parses files already present on the server filesystem |
| `allowed_local_base_dir` | Mandatory config field constraining which filesystem paths `parse-local` may access |
| Stub parser | `StubParser` — fallback plugin that returns a placeholder document for unsupported legacy formats |

## 2. Actors

### 2.1 Human Actors

#### API User

**ID**: `fdd-file-parser-actor-api-user`

**Role**: End user or developer who uploads documents and receives parsed content or Markdown.
**Needs**: Upload a document via REST, receive structured text content or Markdown in the response.

### 2.2 System Actors

#### Consumer Gear

**ID**: `fdd-file-parser-actor-consumer`

**Role**: Internal platform gear (e.g., Chat Engine) that calls File Parser programmatically as part of a document-processing workflow.
**Needs**: Reliable structured content extraction from files on the server filesystem (`parse-local`) or from binary payloads.

## 3. Operational Concept & Environment

> **Note**: Project-wide runtime, OS, architecture, and lifecycle policy are defined in the root PRD. Only gear-specific deviations are documented here.

File Parser runs as a stateless HTTP service within the Gears middleware. Each request is fully self-contained: the gear accepts an uploaded file (or a local path), routes it to the appropriate plugin, extracts content, and returns the result without persisting any state. Temporary files used by individual plugins are cleaned up after each request.

The gear requires an `allowed_local_base_dir` config entry to be set at startup. If the value is missing or unresolvable, the gear fails to start.

## 4. Scope

### 4.1 In Scope

- Binary and multipart file upload endpoints returning JSON-structured content
- Markdown rendering endpoint returning extracted content as Markdown
- Local-path parsing endpoints for server-side files
- Format support via registered plugins (see §5 Format Support for the current list)
- Preservation of document structure: headings, paragraphs, lists, tables, code blocks, quotes, page breaks
- Inline annotation extraction: bold, italic, underline, strikethrough, inline code, hyperlinks
- Parser info endpoint listing supported extensions per registered plugin
- Plugin architecture allowing new format backends to be added without API changes

### 4.2 Out of Scope

- OCR for scanned or image-only documents (future enhancement). Invisible OCR text layers already present in a PDF are read.
- Document editing or modification
- Long-term document storage
- Format conversion other than Markdown rendering
- URL-based document fetching (removed due to SSRF risk, issue #525)

## 5. Functional Requirements

### Document Upload

- [ ] `p1` - **ID**: `cpt-cf-file-parser-fr-upload`

System SHALL support binary file upload (`application/octet-stream` with `?filename=` query param) and multipart form upload (field name `file`). Both SHALL support optional Markdown rendering. System SHALL enforce a configurable maximum file size (default 100 MB); requests exceeding the limit SHALL be rejected with HTTP 413.

**Actors**: `fdd-file-parser-actor-api-user`

### Format Support

- [ ] `p1` - **ID**: `cpt-cf-file-parser-fr-formats`

The gateway SHALL route each request to the first registered plugin that claims the file's extension. Requests for extensions not claimed by any plugin SHALL be rejected with HTTP 400. Supported extensions are determined by the installed plugins; the gateway has no hardcoded format list.

Currently registered plugins (in priority order):

| Plugin | Extensions |
|---|---|
| `PlainTextParser` | `txt`, `log`, `md` |
| `SpreadsheetParser` | `xlsx`, `xls`, `xlsm`, `xlsb` |
| `HtmlParser` | `html`, `htm` |
| `PptxParser` | `pptx` |
| `PdfParser` | `pdf` |
| `DocxParser` | `docx` |
| `ImageParser` | `png`, `jpg`, `jpeg`, `webp`, `gif` |
| `StubParser` (fallback) | `doc`, `rtf`, `odt`, `xls`, `xlsx`, `ppt`, `pptx` (`xls`, `xlsx` and `pptx` reach the earlier parsers first) |

**Current limitations**:
- No OCR: image-only (scanned) PDFs produce no text. Invisible OCR text layers in a PDF are read.
- PDF structure (headings, lists, paragraphs, reading order of columns) is inferred from glyph size and position and can be wrong.
- Tables are not reconstructed from PDFs; their text comes out as lines.
- PDF superscripts (footnote markers, exponents) split their paragraph: the raised text becomes a paragraph of its own between the two halves.
- PDF running headers and footers are only recognised on upright text; on pages whose text is drawn rotated they are kept on every page.
- PDF text tilted about 3-10° from the rest of its page (a stamp, say) may break into fragments that mix with the lines around it.
- PPTX SmartArt text comes out in the order of the diagram's data part, which can differ from the order the diagram shows it in.
- Hidden and very hidden spreadsheet sheets are extracted; their heading marks them `(hidden)` or `(very hidden)`.
- `.md`, `.log` and `.txt` files come out as verbatim code blocks of up to about 16 KiB each: Markdown syntax in a `.md` file shows as source, not as formatting.
- DOCX and PPTX notes and comments, DOCX headers and footers, and PPTX footer, date and slide-number placeholders are not extracted.
- PDF parsing is serialised through one in-process engine. `pdf_timeout` (default 60 s) is checked between pdfium calls, so one hostile PDF can hold the engine longer; at most `pdf.max_queued` PDFs (default 64) wait, and further ones are rejected as busy.
- musl targets get no bundled libpdfium. A default musl build is linked statically and cannot load a shared library, so it has no PDF parsing; `FILE_PARSER_PDFIUM_RUNTIME_LIB` only helps a build that can load shared libraries.

**Actors**: `fdd-file-parser-actor-api-user`

### Plugin Extensibility

- [ ] `p2` - **ID**: `cpt-cf-file-parser-fr-plugin-extensibility`

The system SHALL support registration of additional parser plugins without requiring changes to the REST API or the gateway. A new plugin SHALL only need to implement the `FileParserBackend` trait and be added to the plugin registry in `src/gear.rs`. The new plugin's extensions SHALL automatically appear in the `/info` response and be routable via `/upload` and `/parse-local`.

**Actors**: `fdd-file-parser-actor-consumer`

### Content Extraction

- [ ] `p1` - **ID**: `cpt-cf-file-parser-fr-extraction`

System SHALL extract text content and preserve document structure (headings, paragraphs, lists, tables, code blocks, quotes, page breaks). Inline text annotations (bold, italic, underline, strikethrough, code, hyperlinks) SHALL be preserved in the parsed output.

System SHALL bound the work one document can cause. The spreadsheet, HTML, PPTX, PDF and DOCX parsers enforce `ParseLimits` (ZIP entry count, per-entry and total inflated size, compression ratio, XML nesting depth, table cells and columns, sheets or slides, HTML nodes, PDF pages, characters per PDF page, PDF time, extracted text); a document over a limit SHALL fail with an error naming the limit. The one exception is the table-cell budget: a table or sheet that does not fit the remaining cells SHALL be replaced by a note paragraph saying so, and the rest of the document is still read. Defaults are listed in DESIGN (`cpt-cf-file-parser-constraint-parse-limits`).

**Actors**: `fdd-file-parser-actor-api-user`

### Markdown Rendering

- [ ] `p1` - **ID**: `cpt-cf-file-parser-fr-markdown`

System SHALL convert the extracted document structure to Markdown format, preserving headings, lists, formatting, tables, and code blocks. Markdown output SHALL be available both as a field in the JSON response (`?render_markdown=true`) and as a streaming `text/markdown` response from the dedicated `/markdown` endpoints.

**Actors**: `fdd-file-parser-actor-api-user`

### Local Path Security

- [ ] `p1` - **ID**: `cpt-cf-file-parser-fr-local-path-security`

System SHALL reject local file paths containing `..` traversal components. System SHALL require a mandatory `allowed_local_base_dir` configuration; the gear SHALL fail to start if this field is missing or the path cannot be resolved. System SHALL canonicalize the requested path (resolving symlinks) and reject paths that do not fall under the base directory. Rejected requests SHALL return HTTP 403 and be logged at `warn` level.

**Actors**: `fdd-file-parser-actor-api-user`, `fdd-file-parser-actor-consumer`

## 6. Non-Functional Requirements

### Performance

- [ ] `p1` - **ID**: `cpt-cf-file-parser-nfr-response-time`

System SHALL respond in < 5 s for documents < 10 MB and < 30 s for documents up to the configured size limit.

### Scalability

- [ ] `p1` - **ID**: `cpt-cf-file-parser-nfr-concurrency`

System SHALL support 100 concurrent parsing requests.

### Reliability

- [ ] `p1` - **ID**: `cpt-cf-file-parser-nfr-availability`

System SHALL maintain 99.9% uptime SLA.

### 6.1 NFR Exclusions

| NFR | Reason excluded |
|-----|-----------------|
| OCR accuracy SLA | OCR is out of scope for this version |

## 7. Public Library Interfaces

### 7.1 Public API Surface

REST endpoints exposed by the gear:

| Endpoint | Method | Description |
|---|---|---|
| `/file-parser/v1/info` | GET | List all registered plugins and their supported extensions |
| `/file-parser/v1/upload` | POST | Upload and parse a document; returns JSON structured blocks |
| `/file-parser/v1/upload/markdown` | POST | Upload and parse a document; streams Markdown |
| `/file-parser/v1/parse-local` | POST | Parse a server-local file; returns JSON structured blocks |
| `/file-parser/v1/parse-local/markdown` | POST | Parse a server-local file; streams Markdown |

### 7.2 External Integration Contracts

No external service contracts. The gear depends only on in-process libraries (Rust crates and the embedded libpdfium) and the host filesystem for `parse-local` endpoints.

## 8. Use Cases

### UC-001: Upload and Parse Document

- [ ] `p1` - **ID**: `fdd-file-parser-usecase-upload-parse-v1`

User uploads a document in a supported format and receives parsed content as structured blocks and optional Markdown.

**Actors**: `fdd-file-parser-actor-api-user`
**Preconditions**: Document is in a format claimed by a registered plugin and does not exceed the configured size limit.
**Postconditions**: Structured blocks (headings, paragraphs, tables, etc.) returned in JSON or Markdown.

### UC-002: Parse Local File

- [ ] `p1` - **ID**: `fdd-file-parser-usecase-local-parse-v1`

Consumer gear requests parsing of a file already present on the server filesystem.

**Actors**: `fdd-file-parser-actor-consumer`
**Preconditions**: File exists under `allowed_local_base_dir` and has an extension claimed by a registered plugin.
**Postconditions**: Structured content returned; path traversal attempts rejected with HTTP 403.

## 9. Acceptance Criteria

| Criterion | Condition |
|---|---|
| Supported formats parsed | PDF, HTML, XLSX, PPTX, DOCX upload returns non-empty structured blocks |
| Plain text parsed | TXT/MD upload returns its text verbatim in code blocks |
| Image parsed | PNG/JPG upload returns a document with an `Image` block or base64 content |
| Markdown rendering | Upload-markdown endpoint returns valid Markdown preserving headings and tables |
| Path traversal rejection | Requests with `..` components return HTTP 403 |
| Unknown format rejection | Upload of unsupported extension returns HTTP 400 |
| Parser info endpoint | `/info` returns all registered plugins with their correct extension lists |
| File size limit | Upload exceeding configured limit returns HTTP 413 |
| Plugin extensibility | Adding a new plugin to `gear.rs` causes it to appear in `/info` without other code changes |

## 10. Dependencies

| Dependency | Type | Notes |
|---|---|---|
| libpdfium `chromium/7961` | Bundled native library (BSD-3-Clause, plus bundled third-party components) | Downloaded by `build.rs` from bblanchon/pdfium-binaries, verified by SHA-256 per target, embedded; no separate install on the pinned targets. Notices in `file-parser/THIRD_PARTY_NOTICES.md`. |
| `pdfium-render =0.9.5` | External library (MIT OR Apache-2.0) | Bindings to libpdfium, feature `pdfium_7881` |
| `zip`, `quick-xml`, `cfb`, `encoding_rs` | External libraries (MIT; `encoding_rs` is (Apache-2.0 OR MIT) AND BSD-3-Clause) | ZIP containers, XML, OLE compound files, text encodings |
| Host filesystem | Runtime | Required for `parse-local` endpoints |
| toolkit HTTP framework | Internal | REST endpoint registration and body-size enforcement |

## 11. Assumptions

- All registered parser plugins are stateless and safe to share across concurrent requests.
- The pinned libpdfium build (`chromium/7961`) is sufficiently up to date for production PDF parsing; bumping it is a deliberate change.
- The configured `max_file_size_mb` (default 100 MB) is sufficient for current use cases; revision requires an NFR update.
- Consumer gears calling `parse-local` are trusted to supply valid paths within `allowed_local_base_dir`.
- The pinned pdfium-binaries release stays downloadable from GitHub; offline builds can supply the archive with `FILE_PARSER_PDFIUM_ARCHIVE`.

## 12. Risks

| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| One hostile PDF holds the single in-process PDF engine past `pdf_timeout` (a pdfium call cannot be interrupted) | Low | Medium | Deadline checked between pdfium calls; at most `pdf.max_queued` PDFs (default 64) wait and further ones are rejected as busy, so the blocking thread pool is not exhausted. Running pdfium in a separate process would bound it fully (follow-up). |
| Bundled libpdfium lags security patches | Low | Medium | Track pdfium-binaries releases. To bump: change `PDFIUM_BUILD` and the digest table in `build.rs`, the `pdfium-render` `pdfium_NNNN` feature, and regenerate the e2e goldens with `testing/e2e/suites/file_parser/generate_file_parser_golden.py` in the same commit |
| PDF structure heuristics misread a layout (headings, columns, lists) | Medium | Low | Rules are few and each has a test; e2e goldens catch regressions |
| Image-only PDFs yield no text (no OCR) | Medium | Medium | Out of scope for this version; OCR text layers already in the PDF are read |
| musl builds have no bundled libpdfium | Low | Low | A default (static) musl build cannot load libpdfium and has no PDF parsing; deploy a glibc build where PDFs matter. The gear logs at startup when PDF parsing is unavailable |
| Large document OOM under concurrency | Low | Medium | Configurable size limit enforced before any plugin is invoked; monitor memory usage in production |
| Plugin registration order conflict (two plugins claim same extension) | Low | Low | First-match semantics are deterministic; document registration order in `gear.rs` |
| Own OOXML, spreadsheet and HTML parsers miss features of real-world files | Medium | Low | Each parser reads only what reaches the output; extend the parser and its tests when a gap is found |

## Appendix

### Change Log

| Date | Version | Author | Changes |
|------|---------|--------|---------|
| 2026-02-09 | 0.1.0 | System | Initial PRD for cypilot validation |
| 2026-02-17 | 0.2.0 | Security | Removed URL parsing capability (use case `fdd-file-parser-usecase-url-parse-v1`, FR `fdd-file-parser-fr-url-v1`). Rationale: SSRF vulnerability (issue #525). |
| 2026-02-17 | 0.3.0 | Security | Added FR `fdd-file-parser-fr-local-path-security-v1` — path-traversal protections for `parse-local`. Rationale: prevent arbitrary file read via path traversal (issue #525). |
| 2026-04-29 | 0.4.0 | Engineering | Restructured to match cypilot SDLC PRD template. Consolidated four format-specific plugins into `KreuzbergParser` backed by `kreuzberg =4.9.4` (Elastic-2.0). Added `DocxParser` (DOCX), `ImageParser` (PNG/JPG/WebP/GIF), `PlainTextParser` (TXT/MD/LOG). Added inline annotation extraction. Documented kreuzberg 4.9.4 PPTX limitations. |
| 2026-04-30 | 0.5.0 | Engineering | Rewrote to accurately describe the full gateway+plugin architecture. Corrected Out of Scope (DOCX and images are in scope). Corrected file size limit (100 MB default). Updated Format Support FR to list all registered plugins in priority order. Added Plugin Extensibility FR. Corrected Acceptance Criteria, Dependencies, Assumptions, and Risks to be plugin-generic rather than kreuzberg-specific. Removed incorrect NFR exclusion for DOCX/image SLA. |
| 2026-11-03 | 0.6.0 | Engineering | Bumped `kreuzberg` `=4.9.8` → `=4.10.4` (MIT again; `deny.toml` Elastic-2.0 exception removed). Re-verified the PPTX multi-slide / table known limitations: still present at 4.10.4. Parser tests now require their fixtures instead of silently skipping (issue #5649). |
| 2026-11-22 | 0.7.0 | Engineering | Replaced `KreuzbergParser` and `docx-rust` with per-format parsers (own spreadsheet, HTML, PPTX and DOCX code, PDF on embedded libpdfium) and updated format support, limitations, dependencies and risks to match. |
