# Project maturity: CNCF and an enforceable engineering lifecycle

**An introduction for software vendors, open-source maintainers, architects and platform engineering teams**  
**Scope:** CNCF project onboarding and maturation; adaptation to independently governed projects, including Rust libraries and SaaS/IaaS/PaaS components such as Gears-Rust.  
**Status:** Background research, not an official CNCF standard or a Gears-Rust policy. The decisions are in the ADRs summarized in [guidelines/VERSIONING.md](../../../guidelines/VERSIONING.md); where this guide differs (for example its level names), the ADRs win.  
**Reference date:** 11 December 2026.

## 1. Introduction

A software project can have working code long before it becomes a dependable technology. Consumers need to understand not only whether it solves their problem, but also whether its interfaces will remain compatible, its maintainers will respond to security issues, its releases can be upgraded safely, and its future development is sustainable.

The Cloud Native Computing Foundation (CNCF) addresses this problem through a project maturity lifecycle. It uses evidence, independent technical and governance review, and formal decisions to communicate increasing confidence in a project. The model also helps vendors understand what they need to improve before asking more conservative consumers to adopt their technology.

A vendor can use this model in two ways:

- **Join CNCF:** contribute a qualifying open-source project to the foundation and progress through its formal lifecycle.
- **Adopt the principles independently:** establish an internal or public maturity model with explicit consumer promises, transition criteria, approvals and automated engineering controls. Membership in CNCF is not necessary to do this.

These paths are complementary but not equivalent. A vendor cannot declare an internal project to be CNCF Sandbox, Incubating or Graduated without CNCF acceptance. An internal model may use comparable concepts and different names.

### 1.1. What maturity measures

| Dimension | Question answered |
|---|---|
| Functional maturity | Does the technology deliver its intended capabilities? |
| Interface maturity | Can consumers rely on documented interfaces and behavior? |
| Operational maturity | Can it be deployed, monitored, upgraded, recovered and supported? |
| Security maturity | Are risks identified and managed through demonstrable controls? |
| Adoption maturity | Has the technology worked for real, independent consumers? |
| Governance maturity | Can decisions and maintenance continue beyond the original team or sponsor? |
| Ecosystem maturity | Is there a sustainable community of adopters and contributors? |

Maturity is not a synonym for code quality, feature completeness, popularity, a particular version number or commercial support. A narrow project with few features can be mature; a large project with extensive functionality can still be experimental.

### 1.2. Consumer adoption and risk

The model is consistent with the technology adoption lifecycle: innovators are willing to explore uncertain technology; early adopters accept controlled risks in exchange for value; mainstream enterprises generally need stronger evidence of dependability. These are conceptual associations, not quantitative classifications of actual adopters.

```mermaid
flowchart LR
    S[Sandbox: explore] --> I[Incubating: integrate]
    I --> G[Graduated: depend on]
    S --> A[Archived]
    I --> A
    G --> A
```

As maturity increases, the producer is expected to take greater responsibility for predictable interfaces, operational practices and maintenance. Consumers still remain responsible for assessing their own deployment, requirements and risk exposure.

---

## 2. Understanding the CNCF lifecycle

CNCF defines three active levels and an archival state. The Technical Oversight Committee (TOC) is responsible for evaluating projects and approving lifecycle changes. The descriptions below summarize the [official lifecycle][1]; the consumer expectations are interpretations, not universal contractual guarantees.

| State | Primary purpose | Consumer message | Typical adoption |
|---|---|---|---|
| **Sandbox** | Explore a promising cloud-native technology | Try it; expect significant evolution | Research, PoCs, experimental integrations |
| **Incubating** | Demonstrate usefulness and improve dependability | Integrate it; evaluate remaining risks | Product development, pilots, selected production deployments |
| **Graduated** | Demonstrate sustained production adoption and mature practices | Consider it a strategic dependency after assessment | Mainstream production and enterprise architecture |
| **Archived** | End active CNCF support for the project | Avoid new reliance; evaluate migration | Legacy maintenance or controlled transition |

### 2.1. Sandbox

Sandbox is an entry point for reusable cloud-native technology with potential ecosystem value. It is not a guarantee of implementation stability or a prohibition on production usage. Some early adopters may operate such projects in production under their own risk controls.

**Expectations:** substantial design and API evolution is possible; documentation and operations may be developing; compatibility and long-term maintenance should not be assumed. Consumers should plan for replacement, rework or direct participation in development.

### 2.2. Incubating

Incubation indicates evidence of adoption and a more established project. Core interfaces and functionality should be increasingly dependable, and the project has documented governance, releases and security practices. It remains possible for interfaces, operational capabilities or dependencies to evolve.

**Expectations:** real integration is reasonable; production adoption should be evaluated against the particular feature, version and workload. Consumers should examine compatibility policies, migration paths, failure behavior and operational support before committing.

### 2.3. Graduated

Graduation indicates stronger evidence of technical and organizational sustainability, including actual production usage. Independent review, release practices, security assessment and governance reduce uncertainty for consumers.

**Expectations:** it is reasonable to shortlist the project for strategic production use. However, the consumer must still verify supported features, versions, deployment topology, performance, security, contractual support and regulatory needs. Graduation is not a warranty or a certification of every release.

### 2.4. Archived

Archival indicates that the foundation no longer treats the project as an active recommended dependency. Reasons can include inactivity, replacement by another project, or changes in project direction. Archival is not necessarily a failure and does not inherently delete repositories, packages or licenses.

Consumers should determine whether supported replacements exist, whether security fixes remain available and what migration or independent maintenance would cost.

### 2.5. Consumer expectation matrix

| Dimension | Sandbox | Incubating | Graduated |
|---|---|---|---|
| Primary functionality | Experimental or evolving | Established core | Validated use cases |
| Architecture | May change substantially | Increasingly established | Mature within supported scope |
| API stability | Low confidence | Increasing confidence | Defined stable interfaces expected |
| Breaking changes | Expected | Possible, increasingly managed | Managed under project policy |
| Production evidence | Not the defining requirement | Emerging; development/testing adoption accepted | Demonstrated production usage |
| Upgrade/migration | Evaluate individually | Increasingly documented | Established policies expected |
| Security assurance | Basic and project-dependent | Defined process and self-assessment | Includes third-party review |
| Documentation | Developing | Sufficient to support adoption | More comprehensive and maintained |
| Governance | Developing | Defined and exercised | Sustainability and neutrality demonstrated |
| Support | Uncertain | Defined practices developing | Published release/support practices |
| Adoption risk | Higher | Intermediate | Lower, not zero |

The right adoption level depends on the cost of failure, the reversibility of integration and the consumer's ability to maintain or replace the technology. No maturity label removes the need for workload-specific due diligence.

---

## 3. Vendor path: joining CNCF

### 3.1. Before applying

A vendor should establish whether its project serves the cloud-native ecosystem and whether it is willing to operate with open, vendor-neutral governance. CNCF accepts projects, not merely commercial products or vendor marketing initiatives. A company can sponsor maintainers or sell commercial services around a project, but the project's community and direction must meet foundation expectations.

Prepare a public repository, qualifying license, maintainer list, project description, architecture overview, contribution process and evidence of adoption. Review the current [Sandbox application repository][2], [lifecycle][1] and application templates before submission. The criteria evolve; do not rely solely on older presentations or blog posts.

A project may apply to Sandbox or, if sufficiently mature, directly to Incubation. The current graduation template expects an Incubating project to apply for Graduation. An automatic transition based on age, releases or downloads does not exist.

### 3.2. Representative criteria by level

This table summarizes selected requirements in the current lifecycle and application templates [1–4]. It is not an exhaustive application checklist. Required items, suggested improvements and acceptable alternatives must be checked against the live documents.

| Area | Sandbox entry | Incubation | Graduation |
|---|---|---|---|
| Licensing | Approved open-source license or formal exception | Continue compliance | Continue compliance |
| Maintainers | Named maintainers; published lifecycle currently lists at least 3 from 2+ organizations for entry | Maintainer lifecycle, responsibilities and active ownership | Demonstrate survivability across organizations and governance balance |
| Governance | Foundation fit and initial ownership | Published, practiced, vendor-neutral governance | Evidence of effective governance and structural independence |
| Technical review | Entry assessment | General Technical Review and Governance Review | Current technical/governance assessment |
| Engineering | Evolving | Architecture, roadmap and release process | Release/support policy and quality release history |
| Security | Basic entry obligations | Reporting, repository access controls, response roles, self-assessment, OpenSSF passing badge | Third-party security review and tracked remediation; passing badge required; higher badges suggested |
| Adoption | Not the defining entry gate | At least 3 qualifying independent adopters; dev/test or production | At least 3 qualifying independent production adopters |
| Subprojects | Separation/ownership as applicable | Listed and governance considered | Explicitly documented leadership and maturity |
| Decision | CNCF acceptance | TOC approval | TOC approval |

For Incubation and Graduation, the application process asks for **5–7 prospective adopter interviews**, while the templates specify at least three qualifying adopters. These are different numbers for different purposes. Published CNCF case studies or reference architectures may substitute for individual interviews at TOC discretion [1,3,4].

The published Sandbox entry rules include licensing, a substantive maintainer file, organizational diversity and reusable-project scope. These should be verified before applying, including any exceptions. Foundation-specific rules are not appropriate for every private vendor project.

### 3.3. Moving levels: process overview

```mermaid
flowchart TD
    A[Prepare evidence against target criteria] --> B[Submit public application]
    B --> C{Completeness triage}
    C -->|Incomplete| D[Address gaps and reapply]
    D --> B
    C -->|Ready| E[TOC sponsor and kickoff]
    E --> F[Due diligence and adopter validation]
    F --> G{Blocking findings?}
    G -->|Yes| H[Remediate or agree acceptable alternative]
    H --> F
    G -->|No| I[TOC internal review]
    I --> J[Public comment]
    J --> K[Formal TOC vote]
    K -->|Approved| L[Update lifecycle records and announce]
    K -->|Not approved| D
```

For movement to Incubation or Graduation, the current process includes an internal review, public comment and a vote requiring a two-thirds TOC supermajority [1]. The standard public comment period is two weeks. The complete timeline varies considerably; no promotion is guaranteed.

The project should provide evidence, not merely assertions: repository links, architecture documents, release history, security reports, governance decisions and actual adopter experience. The [TOC due diligence guide][5] and [adopter interview template][6] explain how reviewers assess this evidence.

### 3.4. Suggested evidence package

| Evidence | Examples |
|---|---|
| Project identity | README, scope, license, maintainers, repository links |
| Technical | Architecture, supported use cases, dependencies, interfaces, limitations |
| Governance | GOVERNANCE.md, decision history, contributor ladder, ownership |
| Release | RELEASES.md, changelog, supported versions and platforms |
| Security | SECURITY.md, reporting workflow, assessments, remediation issues |
| Adoption | ADOPTERS.md, validated interviews, deployment details |
| Operations | Installation, monitoring, upgrade and recovery documentation |
| Community | Public communication channels, contribution history, onboarding |

The [CNCF project template][7] and [project guideposts][8] are useful starting points. Their use does not itself establish compliance.

---

## 4. How strict is CNCF enforcement?

The distinction is between **formal approval**, **evidence-based evaluation**, and **continuous technical enforcement**.

- Formal promotion requires the authorized decision process. Projects cannot grant themselves an official CNCF status.
- Required criteria are evaluated against their intended outcomes. The TOC can assess project-specific implementations, documented deviations and compensating mechanisms where applicable. Suggested criteria are not the same as mandatory criteria.
- Incomplete applications can be closed and blockers can delay promotion. Meeting a checklist does not establish an entitlement to graduation.
- After promotion, project health monitoring can lead to further review or archival, but there is no universal automatic demotion on a failed repository check [9,10].

| Control | Enforcement character |
|---|---|
| Foundation admission and promotion | Formal, decision-based |
| Licensing and mandatory application criteria | Evidence required; formal exceptions where allowed |
| Adoption and maintainer diversity | Verified through people, records and metrics |
| Security review and remediation | Assessment and reviewer judgment |
| Release and governance policy | Document and verify implementation |
| Repository practices | Many machine-checkable controls |
| Specific API compatibility, test coverage or performance thresholds | Project-specific; no universal numeric threshold identified |
| Dependency maturity restrictions | No universal CNCF dependency-resolution rule identified |
| Continuous compliance | Monitoring and human review, not automatic recertification of every release |

This describes the published process, not an empirical audit of all projects. The actual compliance rate cannot be inferred from the policy or from a small number of public reviews.

### 4.1. What a maturity status does not establish

Graduation does not establish that every feature is stable, that all changes are backward-compatible, that all security vulnerabilities have been removed, or that a commercial SLA exists. It does not certify performance on a specific workload or compliance with a customer's regulatory framework. It also does not imply every component and dependency shares the same maturity.

Keep these dimensions separate:

| Dimension | Example states | Authority |
|---|---|---|
| Project maturity | Sandbox / Incubating / Graduated | CNCF TOC or internal governance |
| Package version | 0.1.0 / 1.0.0 / 2.0.0 | Package producer and SemVer policy |
| Release channel | Alpha / Beta / RC / final | Release process |
| Feature/API maturity | Experimental / Preview / Stable | Feature owner and compatibility policy |
| Support lifecycle | Active / Maintenance / Deprecated / EOL | Support policy |

---

## 5. CNCF tooling and automation

CNCF has machinery that provides evidence, monitors health and synchronizes official state. It does not have a universal maturity-aware runtime or package resolver.

| Tool | Purpose | Relationship to maturity |
|---|---|---|
| [CLOMonitor][11] | Periodic repository best-practice checks; Rust linter usable in CI | Produces evidence, does not confer or revoke status |
| [OpenSSF Best Practices][12] | Badge based on documented engineering/security practices | Passing badge is a formal criterion in the current moving-level templates |
| [OpenSSF Scorecard][13] | Automated supply-chain and repository checks | Supporting evidence; not the same as the Best Practices badge |
| [DevStats][14] | Contribution and organization metrics | Supports community and health evaluation |
| [LFX Insights][15] | Project and ecosystem health metrics | Supports reviews and sustainability evaluation |
| [GitVote][16] | GitHub-based voting | Implements vote collection/counting, not technical assessment |
| [CNCF Landscape][17] | Catalog and machine-readable project status | Displays and distributes approved lifecycle state |
| [CNCF Automation][18] | Cross-check and synchronize lifecycle information | Automates administrative consistency, not approval |

CLOMonitor is useful to vendors independently of CNCF. A project can integrate its linter, choose appropriate checks and thresholds, and review documented exemptions. A high score is not equivalent to graduation because adopter validation, security review and governance require additional evidence.

### 5.1. Does consumer tooling strictly depend on CNCF maturity?

Generally, no. Kubernetes, Helm, container runtimes and Cargo do not natively use CNCF maturity to decide whether a project can be installed, scheduled or selected as a dependency. CNCF catalogs and certain foundation services do consume project status. Enterprises can build custom catalog, CI or admission policies around that metadata, but such policies are additional controls.

There is no identified universal CNCF rule prohibiting Graduated projects from using Sandbox dependencies. Consumers can choose stricter supply-chain policies according to risk.

### 5.2. Continuous monitoring versus continuous enforcement

Monitoring generates evidence and alerts. Enforcement blocks an action or changes an authorized state. They should not be confused. An automatic health warning may lead to a manual project review; it does not mean a project has automatically been demoted. A CI rule may block a release, but that is not necessarily a change in project maturity.

---

## 6. CNCF maturity and Cargo versioning: where they map and where they do not

**There is no official one-to-one mapping between CNCF lifecycle states and Rust Cargo versions.** CNCF evaluates projects, while Cargo resolves package versions. The current CNCF graduation template requires a documented release policy, stability tagging and support expectations, but does not mandate `1.0.0` or a Cargo-specific version range [4]. Cargo itself does not know whether a project is Sandbox, Incubating or Graduated.

A project may contain multiple crates, services and APIs, each at a different stage. A Sandbox project may have a `1.0.0` crate with a stable narrow API; a Graduated project may introduce a `0.1.0` experimental crate or publish a `2.0.0-beta.1` release. These are illustrative combinations, not claims about specific CNCF projects.

### 6.1. Recommended mapping for an independently governed Rust platform

The following is a **proposed local convention**, not an official CNCF or Cargo recommendation. It is most suitable when the independently assessed unit is a component or library with an identifiable package version.

| CNCF analogue | Proposed local level | Normal package versions | Consumer expectation | Mapping strength |
|---|---|---|---|---|
| Sandbox | Incubating (experimental) | `0.0.x`, or unpublished package | No compatibility commitment; changes may break consumers | Conceptual; CNCF does not require `0.0.x` |
| Sandbox / early Incubation | Incubating, with opt-in distribution | `0.1.0-alpha.N`, optionally `0.1.0-beta.N` | Explicit opt-in; breaking changes may occur between pre-releases | Release channel only; not a distinct CNCF level |
| Incubating | Preview | `0.x.y`, with `x >= 1`, final releases | Maintain compatibility within the `0.x` line; breaking changes increment minor | Useful engineering analogy, not mandated |
| Incubating / Graduated | Preview or Stable project preparing next release | `1.0.0-rc.N` or `2.0.0-beta.N` | Candidate or test release, regardless of overall project maturity | No direct mapping |
| Graduated | Stable | `1.x.y`, `2.x.y`, etc., final releases | Follow declared SemVer compatibility and support rules | Strong conceptual analogy, not proof of maturity |
| Archived | Deprecated / Retired | Existing version numbers retained | Stop new adoption; publish support/migration status separately | No meaningful numeric mapping |

Here `x`, `y` and `N` denote version numbers, not literal characters in `Cargo.toml`. A local policy may reserve `0.0.x` for incubating components and require `1.0.0` for stable components. These are decisions of the local governing body, not restrictions imposed by Cargo.

### 6.2. Cargo's actual version-selection behavior

Cargo's default dependency requirement is caret-compatible, even without the `^` symbol. The following table describes **eligible versions when resolution or an update occurs**; it does not mean Cargo changes a locked dependency on every build. Availability, dependency graph constraints, yanking and lockfiles also affect selection [19,20].

| Dependency in Cargo.toml | Eligible example | Not eligible example | Implication |
|---|---|---|---|
| `sdk = "0.0.1"` | `0.0.1` | `0.0.2` | Each new patch is outside the previous default compatibility range |
| `sdk = "0.0"` | `0.0.2` | `0.1.0` | Broad requirement spans experimental patches; avoid unless deliberately intended |
| `sdk = "0.1.1"` | `0.1.2` | `0.2.0` | Patch updates expected to be compatible under Cargo convention |
| `sdk = "0.1.0-alpha.1"` | `0.1.0-alpha.2`, `0.1.0-beta.1`, `0.1.0`, `0.1.1` | `0.1.1-alpha.1`, `0.2.0` | Opts into later pre-releases of the same base version and compatible final releases |
| `sdk = "=0.1.0-alpha.1"` | `0.1.0-alpha.1` | `0.1.0-alpha.2`, `0.1.0` | Exact version requirement prevents automatic selection of a newer version |
| `sdk = "0.1.0"` | `0.1.1` | `0.1.1-beta.1`, `0.2.0` | Ordinary final-version requirement does not opt into pre-releases |
| `sdk = "1.2.3"` | `1.2.4`, `1.3.0` | `2.0.0`, `1.3.0-beta.1` | Compatible final releases within the major version |

SemVer allows instability before `1.0.0`; Cargo adds compatibility conventions for pre-1.0 packages. Cargo assumes compatibility of versions in its ranges, but does not verify that their actual APIs or behavior are compatible. See the [Cargo SemVer compatibility guide][21] and [SemVer specification][22].

Cargo recommends against pre-release dependencies in a library that is not itself a pre-release. This is a recommendation rather than a universal package-resolution prohibition [19]. Exact pinning is a reasonable tool for experiments and special cases, but broad use in reusable libraries can cause dependency conflicts and inhibit upgrades. For applications, a lockfile is normally the better way to preserve the resolved dependency set.

### 6.3. Choosing `0.0.x` versus `0.1.0-alpha.N` for an experimental year

| Property | `0.0.x` | `0.1.0-alpha.N` |
|---|---|---|
| SemVer release classification | Ordinary final version in the 0-major series | Pre-release of a future `0.1.0` |
| Explicit opt-in to pre-release channel | No | Yes |
| Default upgrade from one full version | Does not select the next `0.0` patch | May select later pre-releases of same base and compatible final releases |
| Exact pin (`=...`) | Stays on selected version | Stays on selected version |
| Compatibility commitment | Can explicitly decline compatibility between patches | Can explicitly decline compatibility between pre-releases |
| Visibility to ordinary version requirements | Can match compatible ordinary requirements, including broad ones | Excluded unless the requirement opts in |
| Meaning | Independent experimental snapshots | Iterations toward an identified future release |
| Recommended use | Long exploration period, especially unpublished components | Public opt-in testing toward a specific release |

If all consumers use exact pins, the automatic-selection difference between these examples largely disappears. Their signaling, pre-release filtering and relationship to a future final release still differ. Neither exact pinning nor a `0.0.x` version prevents deliberate consumer upgrades.

### 6.4. Example three-year journey

| Year | Local project state | Release examples | Promise |
|---|---|---|---|
| 1 | Incubating | `0.0.1` → `0.0.25`; optionally `0.1.0-alpha.1` near first preview | Experiment; no compatibility promise |
| 2 | Preview | `0.1.0` → `0.1.4` → `0.2.0` | Patch-compatible releases; breaking changes on minor increments |
| 3 | Stable | `1.0.0-rc.1` (preparation) → `1.0.0` (approved release) → `1.1.0` | Stable documented interfaces; breaking changes on major increments |

The calendar is illustrative; promotion depends on evidence and approval, not elapsed time. The release candidate may be prepared while the project is still Preview. A final version or release tag is not sufficient to authorize promotion. A project already declared Stable may later issue pre-releases for its next major version without losing its Stable project state.

### 6.5. What can be automated using Cargo?

| Rule | Cargo alone | Additional policy/tooling |
|---|---|---|
| Select versions according to dependency requirements | Yes | Not required |
| Exclude pre-releases by default | Yes | Explicit pre-release opt-in when needed |
| Reproduce locked dependency selection | Yes, with applicable lockfile and `--locked` | Toolchain and build inputs must also be controlled |
| Prevent accidental publication | Supports `publish = false` | Protect manifest changes and release credentials |
| Verify public Rust API compatibility | No | `cargo-semver-checks`, review and tests |
| Ensure API behavioral, wire or database compatibility | No | Contract/migration tests and review |
| Enforce component maturity or authorized transitions | No | Registry, validator and protected approvals |
| Prevent mature components using immature dependencies | No | Graph-aware custom policy |
| Verify production adoption or security review | No | Evidence records and human approval |

---

## 7. Implementing a CNCF-inspired model for independent vendors

An internal platform does not necessarily need CNCF's multi-organization maintainer rules. Instead, it should define equivalent protections against abandonment, lack of ownership and unilateral changes. The strongest adaptation is to translate consumer expectations into explicit obligations and enforce them throughout the SDLC.

### 7.1. Recommended states and consumer promises

| State | Consumer promise | Producer obligation |
|---|---|---|
| **Incubating** | Safe to explore | Clearly signal instability and own the experiment |
| **Preview** | Ready to integrate | Provide supported core contracts, disclose limitations, manage compatibility |
| **Stable** | Ready to depend on | Maintain declared compatibility, security, support and operational policies |
| **Deprecated** | Existing use supported only as declared | Communicate replacement, support deadline and migration |
| **Retired** | No new adoption; support ended | Preserve records and communicate end-of-life status |

Alternative naming: `Unpublished → Preview → Stable` is suitable if the first state strictly prohibits registry publishing, but Unpublished describes distribution rather than technical maturity. `Incubating → Preview → Stable` better communicates adoption readiness for a general platform. A separate publication flag avoids conflating the concepts. Alpha, Beta and RC should remain release-channel labels rather than mandatory project lifecycle states.

### 7.2. Define scope first

For a multi-component product, maturity should be attached to a precisely identified unit: project, deployable service, component, crate, public SDK, API or feature. Record which packages and artifacts belong to each component. A component's Stable status does not automatically make all its experimental features or subprojects Stable.

### 7.3. Proposed Gears-Rust-style engineering criteria

The following is an illustrative policy for a Rust SaaS platform. It assumes separate SDK and implementation boundaries, explicit architecture and multi-tenant isolation requirements. It is not a review of the current Gears-Rust repository or a claim that the proposed rules have already been implemented.

| Criterion | Incubating | Preview | Stable |
|---|---|---|---|
| Named owner / CODEOWNERS | Required | Required | Required |
| Normal final crate version | `0.0.x` | `0.x.y`, x >= 1 | `1.x.y` or above |
| Publication | Normally disabled or explicitly opted in | Enabled for intended public artifacts | Enabled for intended public artifacts |
| PRD/DESIGN | Developing | Reviewed, aligned with implemented scope | Maintained and aligned with code |
| Public SDK | Experimental/optional | Public contract defined | Compatibility verified |
| GTS/public type identifiers | Experimental, v0 or v1 as appropriate | Published contracts use v1+ | Versioned and compatibility-managed |
| Database migrations | Reset or breaking evolution allowed if declared | Supported upgrade path documented and tested | Supported upgrade paths validated; recovery defined |
| Security and tenancy | Basic controls always apply; design developing | Threat model and isolation review required | Review complete; critical/high blockers resolved under approved policy |
| Test coverage | Core exploratory tests | Contract, integration and isolation tests | Regression and operational tests appropriate to risk |
| Adoption evidence | Optional | At least one real integration | At least one verified production consumer (proposed minimum) |
| Operations | As applicable | Core metrics, limits, timeout behavior documented | Operational readiness and failure/recovery validated |
| Release/support | Experimental status clear | Documented compatibility and limitations | Defined support policy and release process |
| Approval | Register project/owner | Formal steering committee transition | Formal steering committee transition |

Security controls that protect shared infrastructure, credentials or customer data must not be disabled solely because a component is experimental. Risk classification and deployment context remain independent of maturity.

### 7.4. Transition gates

**Incubating → Preview**: confirm the owner, supported use cases, PRD/DESIGN, public SDK and contract boundaries; validate migration and isolation readiness; show an integration; approve the new status and publish the intended preview artifacts.

**Preview → Stable**: confirm production adoption; validate API compatibility, security, migrations, limits, metrics and recovery; resolve blocking findings; approve the transition and release the first Stable version (normally `1.0.0`). Ensure the approval identifies the release or source revision being evaluated.

**Any active state → Deprecated / Retired**: document reason, replacement, support end date and migration plan; approve the transition; annotate public SDK entry points where appropriate. Deprecation should not silently break existing consumers.

Transitions should be explicit, auditable and controlled. A version bump alone must not change maturity. A failed validation should block the affected merge or release and raise a compliance incident; any formal downgrade or suspension should be a separate authorized decision.

---

## 8. Governance as code: proposed tooling architecture

### 8.1. Authoritative registry

Maintain a machine-readable record per component containing its identifier, maturity, package mapping, owner, supported contracts, policy revision, decision references and exceptions. A protected repository or service can hold these records. Version control alone is insufficient if an ordinary contributor can approve their own transition.

Illustrative schema (not an existing Gears-Rust format):

```toml
[component]
id = "example-service"
maturity = "preview"
owner = "example-team"
packages = ["example-sdk", "example-service"]
policy_version = "1"
approval_ref = "SC-EXAMPLE-001"

[compatibility]
public_contracts = ["rust-sdk", "http-api", "gts"]

[publication]
allowed = true
```

```mermaid
flowchart TD
    A[Protected maturity registry] --> B[Policy evaluator: cargo gears validate]
    C[Cargo metadata and resolved dependency graph] --> B
    D[API, migration, security and test evidence] --> B
    E[Approval and exception records] --> B
    B --> F[Pull request merge gate]
    B --> G[Release and publishing gate]
    B --> H[Continuous compliance reporting]
```

The diagram shows a proposed use of `cargo gears validate`, not an assertion that the command already implements these checks.

### 8.2. Maturity-aware dependency policy

A useful strict default for **internally governed runtime dependencies** is that a more mature component must not depend on a less mature one without explicit risk acceptance.

| Consumer ↓ / Dependency → | Incubating | Preview | Stable |
|---|---|---|---|
| Incubating | Allowed | Allowed | Allowed |
| Preview | Exception required | Allowed | Allowed |
| Stable | Exception required | Exception required | Allowed |

Apply the policy to relevant transitive runtime dependencies, not only direct dependencies. Assess public dependencies more strictly than replaceable implementation details. Treat build, development and test dependencies separately while retaining supply-chain controls for them. Do not equate every third-party `0.x` crate with an immature project: assess its actual compatibility, maintenance, security and substitution characteristics and record an external dependency classification.

Cargo does not implement this hierarchy. A validator should inspect resolved package identities (including source and version), relevant targets, enabled features and dependency kinds. A single default-feature dependency graph is insufficient for all supported build configurations. Exceptions should be scoped, time-limited, approved and visible.

### 8.3. Suggested tooling

| Tool | Responsibility | Limitations |
|---|---|---|
| `cargo metadata` / `cargo tree` | Package and dependency graph | Need relevant feature/target combinations |
| `cargo-semver-checks` | Public Rust API change detection | Not proof of full behavioral compatibility |
| `cargo-deny` / `cargo-audit` | Dependency policies, licenses, known advisories | Known issues and configured rules only |
| Dylint / custom static analysis | Component architecture and Rust-specific rules | Cannot automatically prove complete application security |
| Contract tests | SDK, API, GTS and protocol compatibility | Only covered contracts and cases |
| Migration integration tests | Supported upgrade paths | Require real schemas, versions and data scenarios |
| Isolation tests and security review | Tenant separation, access control, risk analysis | Complement rather than replace formal review |
| CLOMonitor / OpenSSF Scorecard | Repository and supply-chain practices | Not an overall component maturity assessment |
| GitHub protected rulesets / CI | Required checks and restricted changes | Ensure bypass and release privileges are controlled |
| Steering committee | Promotion, exceptions and risk decisions | Requires independent reviewers and evidence |

### 8.4. Enforcement points

1. **Pull request:** validate modified contracts, declared maturity, dependencies, required documents and tests. Protect policy and registry changes from unilateral edits.
2. **Transition request:** evaluate criteria against the target level, attach reproducible evidence, record independent approval and the evaluated source revision.
3. **Release:** re-evaluate the exact revision and artifact; check version/channel, compatibility, security, dependency constraints and transition approval. Restrict publish credentials to the approved release workflow.
4. **Continuous monitoring:** refresh dependency advisories, evidence expiry, ownership, release health and production adoption signals. Escalate violations and block subsequent actions according to policy.
5. **Exception:** record scope, rationale, risk, compensating controls, approver, expiry and remediation plan. A waiver must not silently change the meaning of a maturity level.

### 8.5. Governance decisions versus automated checks

| Decision | Automation role | Human role |
|---|---|---|
| Version conforms to policy | Deterministic check | Approve policy changes |
| Dependency graph conforms | Deterministic check where classified | Classify unknown dependencies and approve exceptions |
| API compatibility | Tool findings and test evidence | Interpret uncovered semantics and acceptable changes |
| Security readiness | Scanners, tests and report checks | Evaluate threat model and residual risk |
| Production adoption | Verify presence/freshness of evidence | Validate actual operational suitability |
| Maturity transition | Check authorization and update registry | Make decision |
| Deprecation/retirement | Enforce lifecycle policy | Approve support and migration strategy |

The goal is not to automate judgment away. It is to automate objective checks and make subjective decisions explicit, independent and auditable.

---

## 9. Adoption roadmap for vendors

| Step | Deliverable | Outcome |
|---|---|---|
| 1. Define the model | Scope, states, consumer promises and release terminology | Shared vocabulary |
| 2. Establish policy | Required vs suggested criteria, ownership, exceptions | Clear producer obligations |
| 3. Inventory components | Authoritative registry, current maturity and package mapping | Visibility of the technology portfolio |
| 4. Introduce review gates | Evidence templates and transition approval | Controlled promotions |
| 5. Automate low-cost checks | Manifest, ownership, version and dependency validation | Early detection of objective violations |
| 6. Add technical verification | Compatibility, migrations, security, isolation and operational tests | Stronger confidence in consumer promises |
| 7. Protect releases | CI requirements, approvals and restricted publishing | Prevent unapproved artifacts |
| 8. Monitor and refine | Health reports, exceptions, support lifecycle and retrospectives | Continuous improvement |

Start with a small number of clear, enforceable obligations. Expand the model as evidence and tooling become reliable. Do not introduce a requirement solely because it can be checked automatically; every criterion should correspond to a meaningful consumer risk or producer obligation.

### 9.1. Example transition request template

```markdown
# Maturity transition request

- Component / project:
- Current state:
- Requested state:
- Source revision and intended release:
- Component owner:
- Policy version:

## Evidence
- Supported use cases and documentation:
- Public contracts and compatibility checks:
- Security and isolation review:
- Database upgrade / recovery evidence (if applicable):
- Test and operational evidence:
- Dependency compliance:
- Adopter evidence:

## Findings and exceptions
- Blocking findings:
- Non-blocking improvements:
- Approved exceptions, expiry and remediation:

## Decision
- Reviewers:
- Authorized approver / committee decision:
- Decision date and reference:
- Effective release / registry update:
```

## 10. Summary

CNCF provides a useful foundation for understanding project maturity: increasing adoption confidence, independently assessed evidence, sustainable governance and controlled transitions. Its status is not a version number, release channel, package-manager constraint or universal technical warranty.

For an independent Rust platform, the recommended extension is to combine the CNCF-inspired lifecycle with explicit Cargo versioning conventions, contract compatibility rules, maturity-aware dependencies, protected approvals and continuous validation. Treat the maturity state as a formally approved engineering promise to consumers, and the version number as one mechanism for communicating and implementing that promise.

**Core principle:** maturity is earned through evidence, granted by authorized governance and sustained by engineering practices. Automation verifies the parts that can be objectively checked; people remain accountable for the decision and residual risk.

---

## References and further reading

Primary references for the CNCF and Cargo descriptions; local policy proposals in sections 6–9 are recommendations and are not mandated by these sources.

1. [CNCF Project Lifecycle and Process][1]
2. [CNCF Sandbox applications][2]
3. [CNCF Incubation application template][3]
4. [CNCF Graduation application template][4]
5. [TOC Due Diligence Guide][5]
6. [TOC Adopter Interview template][6]
7. [CNCF Project Template][7]
8. [CNCF Project Guideposts][8]
9. [CNCF Project Health Review][9]
10. [CNCF Project Archiving Process][10]
11. [CLOMonitor][11]
12. [OpenSSF Best Practices Badge][12]
13. [OpenSSF Scorecard][13]
14. [CNCF DevStats][14]
15. [LFX Insights][15]
16. [GitVote][16]
17. [CNCF Landscape][17]
18. [CNCF Automation][18]
19. [Cargo: Specifying Dependencies][19]
20. [Cargo: Dependency Resolution][20]
21. [Cargo: SemVer Compatibility][21]
22. [Semantic Versioning 2.0.0][22]
23. [Gears-Rust project repository][23]

[1]: https://contribute.cncf.io/projects/lifecycle/
[2]: https://github.com/cncf/sandbox
[3]: https://github.com/cncf/toc/blob/main/.github/ISSUE_TEMPLATE/template-incubation-application.md
[4]: https://github.com/cncf/toc/blob/main/.github/ISSUE_TEMPLATE/template-graduation-application.md
[5]: https://github.com/cncf/toc/blob/main/operations/dd-toc-guide.md
[6]: https://github.com/cncf/toc/blob/main/operations/toc-templates/template-adopter-questions.md
[7]: https://github.com/cncf/project-template
[8]: https://github.com/cncf/toc/blob/main/resources/project_guideposts.md
[9]: https://contribute.cncf.io/community/toc/operations/project-health-review/
[10]: https://contribute.cncf.io/projects/lifecycle/archiving/
[11]: https://github.com/cncf/clomonitor
[12]: https://www.bestpractices.dev/
[13]: https://github.com/ossf/scorecard
[14]: https://devstats.cncf.io/
[15]: https://insights.linuxfoundation.org/
[16]: https://github.com/cncf/gitvote
[17]: https://github.com/cncf/landscape
[18]: https://github.com/cncf/automation
[19]: https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html
[20]: https://doc.rust-lang.org/cargo/reference/resolver.html
[21]: https://doc.rust-lang.org/cargo/reference/semver.html
[22]: https://semver.org/
[23]: https://github.com/constructorfabric/gears-rust
