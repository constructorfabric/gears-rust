# Gears Code Phase

The standing phase plan and definition of done for implementing one slice of
Gears code, either from a FEATURE (`cf-gears-implement`, with `@cpt-*`
traceability) or from DESIGN context (`cf-gears-coding`). The presets supply
this file to the Studio thin skills as the `phase-plan` (shape
`phase-plan-doc`) and `phase-dod` (shape `phase-dod-doc`) prerequisites.

<!-- toc -->

- [Phase Plan](#phase-plan)
  - [Scope](#scope)
  - [Relevant Files](#relevant-files)
  - [Skill Sequence](#skill-sequence)
  - [Expected Outputs](#expected-outputs)
- [Definition of Done](#definition-of-done)

<!-- /toc -->

## Phase Plan

### Scope

One phase per implementation slice. The source FEATURE (or DESIGN) fixes the
behavior; the slice names the FEATURE CDSL IDs (or design elements) it
implements. Work outside the slice waits for the next phase.

### Relevant Files

The canonical gear layout from
`{toolkit_unified_system}/02_gear_layout_and_sdk_pattern.md` is the
`relevant-files-map`:

| Path | Holds |
|------|-------|
| `gears/<gear>/<gear>-sdk/` | public contracts: client trait, models, errors |
| `gears/<gear>/<gear>/src/domain/` | domain logic |
| `gears/<gear>/<gear>/src/api/` | REST handlers, DTOs, OperationBuilder registration |
| `gears/<gear>/<gear>/src/infra/` | storage and external adapters |
| `gears/<gear>/<gear>/tests/` | integration tests |
| workspace `Cargo.toml`, example server, feature flags | registration surface for a new gear |

### Skill Sequence

| Stage | Studio skill | Exit |
|-------|--------------|------|
| tests | `cf-coding-tests` | failing tests for the slice exist |
| author | `cf-coding-gen` | slice implemented |
| validate | `cf-coding-ci` | gate pass → review; gate fail → author (fix with the CI findings) |
| review | `cf-coding-review` | no CRITICAL or MAJOR finding → close (MINOR ones go to the close report); otherwise → fix |
| fix | `cf-coding-fix` | fixes applied and re-validated → review |
| close | kit-owned | definition of done checked; next slice or next step offered |

For each slice, run the `gear_ci` and `dylint` commands from `{ci_commands}`
and any additional commands selected by `{testing_policy}`. Substitute the
gear name for `<GEAR>` and skip operations mapped to an empty string.
Confirm a blank `gear_ci` with the user before skipping it and report it as not run.
For FEATURE-led work, also run `cfs validate`.

### Expected Outputs

`unit-tests`, `code-changes`, `deterministic-report`, `review-findings`,
`phase-status`.

## Definition of Done

- [ ] Tests for the slice's behavior exist and pass.
- [ ] The configured `gear_ci`, `dylint` and applicable additional checks pass.
- [ ] For FEATURE-led work: `cfs validate` reports zero errors and the FEATURE checkboxes reflect what is implemented; when the traceability mode is FULL, every implemented CDSL ID also has `@cpt-*` markers.
- [ ] The latest code review against `codebase/checklist.md` has no unresolved CRITICAL or MAJOR findings.
- [ ] When the slice touches registry, autodetect, or ignore matching, privilege boundaries, Secure ORM, SecurityContext, secrets, FIPS behavior, or other security-boundary logic, the slice summary records the guardrail or deviation, rationale, owner, and validation performed; otherwise it states that no guardrail was touched.
- [ ] Remaining MINOR findings are listed in the close report.
