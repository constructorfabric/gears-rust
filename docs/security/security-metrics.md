# Security Metrics and Monthly Briefing

This document defines a small set of security metrics for the project, publishes the first two dated readings, and records one improvement carried out from the data. It is the handbook for the monthly briefing to maintainers: each reading is published as its own dated artifact file on a fixed cadence (see [Operating the briefing](#operating-the-briefing)).

Measures defined here cover effort, outcome and exposure: open security-labeled issues by age (exposure), time to first maintainer-team response on the public tracker (outcome), CI action references pinned to a commit SHA (exposure), and closed issues with their time to close (throughput). The metric set corresponds to issue [#6546](https://github.com/constructorfabric/gears-rust/issues/6546) (OWASP SAMM 2.2 [G-SM-B](https://owaspsamm.org/model/governance/strategy-and-metrics/stream-b/), Level 1 and [I-DM-B](https://owaspsamm.org/model/implementation/defect-management/stream-b/), Level 1; NIST SSDF 1.1 [RV.3.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=27), tracked as [RV.3.2](https://csrc.nist.gov/projects/cprt/catalog#/cprt/framework/version/SP_800_218_1_1_0/home?element=RV.3.2) in the CPRT catalog).

## What the tracker measures, and what it does not

The public issue tracker carries the project's security-related work — hardening items, specification questions, and defect tracking — labeled `security`. Vulnerability reports are not accepted on the public tracker: [SECURITY.md](../../SECURITY.md) routes them to private GitHub security advisories or direct contact, with an acknowledgment target of 48 hours and a fix target of 7–90 days. Those private reports are outside this document's population; every measure below covers only the public tracker, whose issues are hardening and tracking work items rather than vulnerability reports.

The population is: issues labeled `security`, excluding the SSDLC program's own tracking items (issues labeled both `security` and `ssdlc`), and excluding pull requests. As of 2026-12-16 the repository has 158 security-labeled issues, 75 of them SSDLC tracking items, which leaves 83 issues in the population (query in the metric definitions). Issues whose title begins with `[Epic]` are work-tracking epics: Appendix A lists them, and the readings count them separately instead of in the age buckets. Appendix A is the complete population list at both readings.

All four measures are computed from timestamped public records — issue creation and close timestamps, labels, comment authors and times, and the workflow files in git history — so any reading in this document can be recomputed later from the same commands (see [Measurement method](#measurement-method)).

## Metric definitions

### Open security issues by age

Exposure. The count of issues in the population that are open at the snapshot date (created at or before it and not closed before it), bucketed by whole days since creation: 0–30, 31–90, over 90. Epics are counted separately, outside the buckets. The tracker has no severity field; some issues carry a `priority: high` or `priority: medium` label. Each reading reports how many open issues carry such a label and how many carry no recorded priority signal, so the maintainers can decide whether to adopt severity classes for the backlog (a proposal this briefing makes; the decision belongs to the maintainer lead).

Population query (the search returns the 83 issues; the snapshot rule is applied to the returned timestamps):

```bash
gh api 'search/issues?q=repo:constructorfabric/gears-rust+is:issue+label:security+-label:ssdlc&advanced_search=true&per_page=100'
```

### Time to first maintainer response

Outcome. For the issues in the population opened during the reading's window (the cohort), the time from issue creation to the first response by a maintainer-team account other than the issue author. A response is the earliest of: a comment whose `author_association` is `MEMBER` or `OWNER` (GitHub's own org-membership signal), or a close event whose actor is such an account — closing an issue after merging its fix is a response. The repository names three maintainers in [MAINTAINERS.md](../../MAINTAINERS.md); the measure uses the org-membership signal because it is public and mechanical, and it covers those accounts and other member accounts. Comments by the issue author do not count (most issues in the population are opened by member accounts).

An issue with no response by the snapshot is reported as pending, not as a failure — a cohort issue opened days before the snapshot has had little time to be answered. For scale: [SECURITY.md](../../SECURITY.md) sets a 48-hour acknowledgment target for private vulnerability reports; no response target is defined for the public tracker, so the readings report the distribution without a pass/fail claim.

Per-issue response query:

```bash
gh api repos/constructorfabric/gears-rust/issues/<n>/timeline --paginate
```

### CI action references pinned to a commit SHA

Exposure. The count of `uses:` references in the workflow files under `.github/workflows/` that point to an external action or reusable workflow (anything that is not a local `./` path) and are not pinned to a full 40-hex commit SHA. A tag or branch reference is mutable: GitHub's own hardening guidance is to pin third-party actions to a full length commit SHA. The repository's established convention is exactly that — a commit SHA with the version as a trailing comment — and the measure counts the references that depart from it.

At any revision:

```bash
git grep -h -E '^[[:space:]]*-?[[:space:]]*uses:' <rev> -- .github/workflows \
  | sed 's/.*uses:[[:space:]]*//' | grep -v '^\./' | grep -vE '@[0-9a-f]{40}( |$)' | sort
```

At `HEAD` the same command runs without the revision argument.

### Closed issues and time to close

Throughput. The issues in the population closed during the window, each with its total time open in whole days, and the median over the window's closes.

## Measurement method

The readings were computed on 2026-12-16 from the public records, which carry their own timestamps: issue created/closed times and comment times from the REST API ([search](https://docs.github.com/en/rest/search/search?apiVersion=2022-11-28), [issue timeline](https://docs.github.com/en/rest/issues/issues?apiVersion=2022-11-28)), the `author_association` field ([issue comments](https://docs.github.com/en/rest/issues/comments?apiVersion=2022-11-28)) cross-checked against the public [organization members](https://docs.github.com/en/rest/orgs/members?apiVersion=2022-11-28) endpoint, and workflow files read from git history at the last commit on `main` before each snapshot. The two readings were therefore computed retrospectively when this practice was adopted; the record is reproducible because every input is a timestamped public record. Labels are reported as observed on 2026-12-16. Response times are hours rounded to one decimal; ages and times-to-close are whole UTC days. The window membership rule for every cohort and count is stated with its measure.

## Reading 1 — baseline, 2026-11-30

Snapshot rule applied to the population: 43 issues open at 2026-11-30; during November, 26 population issues were opened and 9 were closed; no epics existed at this date.

| Measure | Reading |
|---|---|
| Open issues by age (M1) | 0–30 days: 33 · 31–90 days: 8 · over 90 days: 2 — total 43 |
| Open issues with a `priority:` label | 4 (#5479, #5485, #5492, #5494) — 39 without any recorded priority signal |
| First maintainer response, November cohort (M2) | 2 of 26 responded (#6034 at 6.1 h, #5633 at 51.0 h; median 28.6 h) — 24 pending |
| Unpinned CI action references (M3) | 5 |
| Closed in November (M4) | 9 issues, median 17 days open |

Closed in November, with days open:

| Issue | Opened | Closed | Days open |
|---|---|---|---|
| #6034 | 2026-11-18 | 2026-11-18 | 0 |
| #5671 | 2026-11-03 | 2026-11-04 | 0 |
| #5633 | 2026-11-02 | 2026-11-04 | 2 |
| #5585 | 2026-10-31 | 2026-11-11 | 11 |
| #5493 | 2026-10-26 | 2026-11-12 | 17 |
| #4972 | 2026-09-24 | 2026-11-16 | 53 |
| #4979 | 2026-09-24 | 2026-11-25 | 61 |
| #4519 | 2026-08-12 | 2026-11-10 | 90 |
| #4520 | 2026-08-12 | 2026-11-25 | 104 |

Trigger crossings at this reading: two issues in the over-90-day bucket (#2653 at 179 days, #2656 at 179 days). No cohort issue had reached 30 days unanswered by 2026-11-30. The two November-cohort responses above were both closes that followed merged fixes; both issues are counted closed in the M4 row as well.

## Reading 2 — 2026-12-15

Snapshot rule: 54 issues open at 2026-12-15; during December 1–15, 19 population issues were opened (4 of them epics) and 4 were closed. The 4 epics are counted separately: #6181, #6338, #6396, #6433.

| Measure | Reading |
|---|---|
| Open issues by age (M1) | 0–30 days: 32 · 31–90 days: 19 · over 90 days: 3 — total 54, plus 4 epics |
| Open issues with a `priority:` label | 2 (#5479, #5485) — 52 without any recorded priority signal |
| First maintainer response, December cohort (M2) | 3 of 19 responded (#6440 at 50.2 h, #6441 at 50.2 h, #6397 closed at 73.0 h; median 50.2 h) — 16 pending |
| November cohort, carried forward | 4 of 26 responded by 2026-12-15 (#6038 at 370.8 h, #6042 at 556.3 h since the last reading) — 22 pending |
| Unpinned CI action references (M3) | 5 — unchanged from Reading 1 |
| Closed December 1–15 (M4) | 4 issues, median 38 days open |

Closed December 1–15, with days open:

| Issue | Opened | Closed | Days open |
|---|---|---|---|
| #6397 | 2026-12-08 | 2026-12-11 | 3 |
| #5492 | 2026-10-26 | 2026-12-03 | 38 |
| #5494 | 2026-10-26 | 2026-12-03 | 38 |
| #2653 | 2026-06-04 | 2026-12-03 | 182 |

Trigger crossings at this reading: three issues in the over-90-day bucket (#2656 at 194 days, #4839 and #4840 at 91 days each — #2653 closed on 2026-12-03); and five issues in the reading cohorts still open, unanswered, and older than 30 days (#5649, #5672, #5673, #5927, #5972, all opened 2026-11-03..13).

The flow between the readings: 19 issues opened in December 1–15 (15 non-epic, 4 epics), 4 closed, which moves the open count from 43 to 54.

## Improvement carried out — pin the CI action references to commit SHAs

Both readings returned the same five unpinned references in four workflow files — the aging hardening item [#6038](https://github.com/constructorfabric/gears-rust/issues/6038) (opened 2026-11-18, so open in the 0–30-day bucket at both readings at 12 and 27 days, first maintainer response after 15 days: the 2026-12-03 triage, which confirmed the practice — "Pinning CI actions is good practice" — and moved the item out of the 1.0 milestone to after Platform 1.0).

This change carries the fix: each of the five tag references listed in [#6038](https://github.com/constructorfabric/gears-rust/issues/6038) is pinned to the full commit SHA its tag resolves to, keeping the version as a trailing comment — the repository's existing convention — which preserves current behavior exactly. The pinned references are in [clusterfuzzlite.yml](../../.github/workflows/clusterfuzzlite.yml) (the build_fuzzers and run_fuzzers steps), [code-ranker.yml](../../.github/workflows/code-ranker.yml) (the reusable-workflow reference), [crlf-check.yml](../../.github/workflows/crlf-check.yml) (checkout) and [web-docs-check.yml](../../.github/workflows/web-docs-check.yml) (setup-node). Each pin was resolved on 2026-12-16 with `git ls-remote https://github.com/<owner>/<repo> <tag>` against the referenced repository (annotated tags resolve to the peeled commit; the resolution commands and results are in the pull request that adds this document). The `actions/checkout` pin uses the same commit the repository's other workflows already pin for that version.

At this change the same command returns nothing:

```text
$ git grep -h -E '^[[:space:]]*-?[[:space:]]*uses:' -- .github/workflows \
  | sed 's/.*uses:[[:space:]]*//' | grep -v '^\./' | grep -vE '@[0-9a-f]{40}( |$)' | sort
(no output)
```

Before/after, measured with the command in the metric definition: the count of unpinned references is 5 at both readings (each taken at the last commit on `main` before the snapshot date, reproducible with the `git rev-list --before` command) and 0 at this change. Issue #6038 closes when the pull request that adds this document merges (its acceptance criterion — no workflow referencing an external action by a mutable tag — is met by the same command returning nothing); at the next reading the open count is lower by one as a result.

The issue's optional criterion — a CI lint that fails on an unpinned reference — is not included here; instead the measure re-runs at every monthly reading, where any count above zero is a trigger. Updating a pin later is the same `git ls-remote` resolution with the new version's SHA.

## Operating the briefing

Owner of record: [@ainetx](https://github.com/ainetx), assignee of issue [#6546](https://github.com/constructorfabric/gears-rust/issues/6546). Cadence: one reading per month, dated the first day of the month and covering the completed month. Each reading is a new file, `docs/security/security-metrics/<reading date>.md`, written once, never edited, and published to maintainers by merging the change that adds it; this document does not change. The first scheduled reading is 2027-01-01 (December 2026 in full; Reading 2 above is the mid-December adoption snapshot; the improvement is compared against it). The acknowledgement that these definitions and this cadence are in use is recorded by the merge of the pull request that introduced this document — the merge commit is the dated record.

Proposed review triggers, for the maintainer lead to ratify or adjust, reported with each reading:

- any issue in the population open more than 90 days;
- any CI action reference in `.github/workflows/` not pinned to a commit SHA;
- any issue still open from a reading's cohort without a maintainer-team response 30 days after opening.

## Adoption readings

| Reading date | Window | Open (M1) | Cohort first responses (M2) | Unpinned refs (M3) | Closed in window (M4) |
|---|---|---|---|---|---|
| 2026-11-30 | November | 43 | 2 of 26 (median 28.6 h) | 5 | 9 (median 17 d) |
| 2026-12-15 | December 1–15 | 54 (+4 epics) | 3 of 19 (median 50.2 h) | 5 | 4 (median 38 d) |

## Appendix A — the population at both readings

Complete list of the 83 issues in the population (labeled `security`, not labeled `ssdlc`, pull requests excluded), with open/close dates and age in whole days at each reading. An age of `–` means the issue was not open at that reading; a Closed cell of `–` means the issue is still open. The `[Epic]` rows are counted outside the age buckets. Labels shown omit `security`, the complexity labels and `ssdlc`. Computed 2026-12-16 from the query in the metric definitions.

| Issue | Opened | Closed | Other labels | Age at Reading 1 | Age at Reading 2 |
|---|---|---|---|---|---|
| #2442 | 2026-06-04 | 2026-09-15 | – | – | – |
| #2456 | 2026-06-04 | 2026-06-04 | chore | – | – |
| #2457 | 2026-06-04 | 2026-06-04 | chore | – | – |
| #2458 | 2026-06-04 | 2026-06-04 | – | – | – |
| #2510 | 2026-06-04 | 2026-06-04 | – | – | – |
| #2596 | 2026-06-04 | 2026-06-04 | – | – | – |
| #2652 | 2026-06-04 | 2026-09-15 | – | – | – |
| #2653 | 2026-06-04 | 2026-12-03 | – | 179 | – |
| #2654 | 2026-06-04 | 2026-09-15 | – | – | – |
| #2656 | 2026-06-04 | – | – | 179 | 194 |
| #4495 | 2026-08-12 | 2026-10-29 | rust | – | – |
| #4496 | 2026-08-12 | 2026-09-15 | rust | – | – |
| #4519 | 2026-08-12 | 2026-11-10 | enhancement, rust | – | – |
| #4520 | 2026-08-12 | 2026-11-25 | enhancement, gear, rust | – | – |
| #4644 | 2026-08-21 | 2026-09-24 | bug, rust | – | – |
| #4799 | 2026-09-14 | 2026-09-15 | chore, ci | – | – |
| #4839 | 2026-09-15 | – | gears-platform-v1.0-blocker, gears-platform-v1.0-phase-b | 76 | 91 |
| #4840 | 2026-09-15 | – | – | 76 | 91 |
| #4972 | 2026-09-24 | 2026-11-16 | bug | – | – |
| #4975 | 2026-09-24 | – | bug, gears-platform-v1.0-blocker, gears-platform-v1.0-phase-b | 67 | 82 |
| #4976 | 2026-09-24 | – | bug, gears-platform-v1.0-phase-b | 67 | 82 |
| #4979 | 2026-09-24 | 2026-11-25 | bug | – | – |
| #5479 | 2026-10-25 | – | enhancement, gears-platform-v1.2, priority: high, rust, toolkit-improvements | 36 | 51 |
| #5485 | 2026-10-25 | – | enhancement, gears-platform-v1.2, priority: medium, rust, toolkit-improvements | 36 | 51 |
| #5492 | 2026-10-26 | 2026-12-03 | enhancement, gears-platform-v1.0-blocker, priority: high, rust | 35 | – |
| #5493 | 2026-10-26 | 2026-11-12 | enhancement, gears-platform-v1.0-blocker, priority: high, rust | – | – |
| #5494 | 2026-10-26 | 2026-12-03 | enhancement, gears-platform-v1.0-blocker, priority: high, rust | 35 | – |
| #5585 | 2026-10-31 | 2026-11-11 | bug, gears-platform-v1.0-blocker | – | – |
| #5586 | 2026-10-31 | – | bug | 30 | 45 |
| #5587 | 2026-10-31 | – | bug | 30 | 45 |
| #5589 | 2026-10-31 | – | bug, gears-platform-v1.0-phase-b | 30 | 45 |
| #5590 | 2026-10-31 | – | bug, gears-platform-v1.0-phase-a | 30 | 45 |
| #5591 | 2026-10-31 | – | bug | 30 | 45 |
| #5593 | 2026-10-31 | – | bug, gears-platform-v1.0-phase-a | 30 | 45 |
| #5595 | 2026-10-31 | – | bug | 30 | 45 |
| #5597 | 2026-10-31 | – | bug, gears-platform-v1.0-phase-a | 30 | 45 |
| #5598 | 2026-10-31 | – | bug, gears-platform-v1.0-phase-b | 30 | 45 |
| #5599 | 2026-10-31 | – | bug, gears-platform-v1.2 | 30 | 45 |
| #5633 | 2026-11-02 | 2026-11-04 | rust, toolkit-improvements | – | – |
| #5649 | 2026-11-03 | – | dependencies | 27 | 42 |
| #5671 | 2026-11-03 | 2026-11-04 | bug, fips-140-3 | – | – |
| #5672 | 2026-11-03 | – | fips-140-3, gears-platform-v1.2 | 27 | 42 |
| #5673 | 2026-11-03 | – | fips-140-3, gears-platform-v1.2 | 27 | 42 |
| #5927 | 2026-11-11 | – | enhancement, gears-platform-v1.0-blocker, gears-platform-v1.0-phase-a, toolkit-improvements | 19 | 34 |
| #5972 | 2026-11-13 | – | enhancement, gears-platform-v1.2 | 17 | 32 |
| #6034 | 2026-11-18 | 2026-11-18 | bug | – | – |
| #6036 | 2026-11-18 | – | gears-platform-v1.0-phase-a | 12 | 27 |
| #6037 | 2026-11-18 | – | gears-platform-v1.0-phase-a | 12 | 27 |
| #6038 | 2026-11-18 | – | chore, gears-platform-v1.2 | 12 | 27 |
| #6039 | 2026-11-18 | – | bug | 12 | 27 |
| #6040 | 2026-11-18 | – | bug | 12 | 27 |
| #6041 | 2026-11-18 | – | spec | 12 | 27 |
| #6042 | 2026-11-18 | – | gears-platform-v1.0-phase-b, spec | 12 | 27 |
| #6043 | 2026-11-18 | – | bug, gears-platform-v1.2 | 12 | 27 |
| #6044 | 2026-11-18 | – | bug, gears-platform-v1.0-blocker, gears-platform-v1.0-phase-b | 12 | 27 |
| #6045 | 2026-11-18 | – | bug | 12 | 27 |
| #6054 | 2026-11-18 | – | bug | 12 | 27 |
| #6055 | 2026-11-18 | – | chore, gears-platform-v1.2 | 12 | 27 |
| #6056 | 2026-11-18 | – | spec | 12 | 27 |
| #6057 | 2026-11-18 | – | bug, gears-platform-v1.0-phase-b | 12 | 27 |
| #6060 | 2026-11-19 | – | bug | 11 | 26 |
| #6061 | 2026-11-19 | – | spec | 11 | 26 |
| #6081 | 2026-11-20 | – | gears-platform-v1.2, spec | 10 | 25 |
| #6117 | 2026-11-24 | – | documentation | 6 | 21 |
| #6181 | 2026-12-02 | – | – | – | 13 |
| #6220 | 2026-12-03 | – | bug | – | 12 |
| #6338 | 2026-12-04 | – | gears-platform-v1.0-blocker, gears-platform-v1.0-phase-b | – | 11 |
| #6396 | 2026-12-08 | – | fips-140-3 | – | 7 |
| #6397 | 2026-12-08 | 2026-12-11 | fips-140-3, gears-platform-v1.0-phase-a | – | – |
| #6398 | 2026-12-08 | – | fips-140-3, gears-platform-v1.0-phase-b | – | 7 |
| #6399 | 2026-12-08 | – | fips-140-3, gears-platform-v1.0-phase-b | – | 7 |
| #6400 | 2026-12-08 | – | fips-140-3, gears-platform-v1.0-phase-b | – | 7 |
| #6401 | 2026-12-08 | – | fips-140-3, gears-platform-v1.0-phase-b | – | 7 |
| #6402 | 2026-12-08 | – | gears-platform-v1.0-phase-a, toolkit-improvements | – | 7 |
| #6403 | 2026-12-08 | – | gears-platform-v1.0-phase-b, toolkit-improvements | – | 7 |
| #6419 | 2026-12-09 | – | bug | – | 6 |
| #6422 | 2026-12-09 | – | fips-140-3, gears-platform-v1.0-phase-b | – | 6 |
| #6424 | 2026-12-10 | – | – | – | 5 |
| #6433 | 2026-12-11 | – | enhancement | – | 4 |
| #6438 | 2026-12-11 | – | bug | – | 4 |
| #6439 | 2026-12-11 | – | enhancement | – | 4 |
| #6440 | 2026-12-11 | – | enhancement | – | 4 |
| #6441 | 2026-12-11 | – | enhancement | – | 4 |

## Sources

- Issue [#6546](https://github.com/constructorfabric/gears-rust/issues/6546) — metric-set requirement and frameworks; owner assignment.
- OWASP SAMM 2.2 [G-SM-B](https://owaspsamm.org/model/governance/strategy-and-metrics/stream-b/) and [I-DM-B](https://owaspsamm.org/model/implementation/defect-management/stream-b/), Level 1; NIST SP 800-218 [RV.3.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=27) and the [CPRT catalog entry](https://csrc.nist.gov/projects/cprt/catalog#/cprt/framework/version/SP_800_218_1_1_0/home?element=RV.3.2).
- [SECURITY.md](../../SECURITY.md) — private reporting routes and the 48-hour / 7–90-day response timeline; [MAINTAINERS.md](../../MAINTAINERS.md) — the named maintainers.
- GitHub REST documentation for the queries in this document: [search](https://docs.github.com/en/rest/search/search?apiVersion=2022-11-28), [issues and timeline](https://docs.github.com/en/rest/issues/issues?apiVersion=2022-11-28), [issue comments (`author_association`)](https://docs.github.com/en/rest/issues/comments?apiVersion=2022-11-28), [organization members](https://docs.github.com/en/rest/orgs/members?apiVersion=2022-11-28); [hardening guidance for third-party actions](https://docs.github.com/en/actions/security-for-github-actions/security-guides/security-hardening-for-github-actions#using-third-party-actions).
- Issue [#6038](https://github.com/constructorfabric/gears-rust/issues/6038#issuecomment-7391963520) and its 2026-12-03 triage comment — the item this improvement carries out.
- The readings' inputs, with the commands in the metric definitions: search snapshot 2026-12-16 (83 issues in the population; 158 security-labeled, 75 SSDLC tracking items); timelines of the 45 cohort issues; the M3 counts taken at the last commit on `main` before each snapshot date (`git rev-list --before`); the pin resolutions from `git ls-remote` on 2026-12-16 (commands in the improvement section; the pinned commits are in the workflow files).
