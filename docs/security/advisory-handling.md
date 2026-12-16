# Handling a Private Security Advisory

This page is the how-to that goes with the [security policy](../../SECURITY.md):
how a private vulnerability report moves from intake to a published advisory.
It answers the questions maintainers ask in practice — who does what, how a
fix reaches `main`, what plays the part of CI while the work is still private,
who confirms a fix is safe to merge, and where pull requests live while the
advisory is private.

The intake channels, response targets and disclosure order are the ones the
[security policy](../../SECURITY.md) publishes; the flow below follows that
order — the advisory is published before the patch release is created.

## Roles

| Role | Who it is | What they do |
|---|---|---|
| **Reporter** | The person or team who reported the flaw | Pushes a regression test, and a fix where one is already prepared, to a branch in the temporary private fork and opens the fork's pull request |
| **Code owner** | The maintainer or team owning the affected crates | Completes and reviews the fix on the same fork branch |
| **Maintainer reviewer** | One maintainer with review rights on the advisory | Reviews and approves the fork's pull request |
| **Advisory admin** | A maintainer with admin permission on the security advisory | Adds collaborators and performs the merge to `main` |

Anyone with write permission on the advisory can open the fork's pull request
([GitHub docs][gh-fork-pr]), anyone with admin permission on the advisory can
add collaborators ([GitHub docs][gh-fork-collab]), and only users with admin
permission on the advisory can merge ([GitHub docs][gh-fork-merge]).

## The flow, end to end

1. **Intake and triage.** The report arrives through one of the private
   channels in the [security policy](../../SECURITY.md#reporting-vulnerabilities).
   Acknowledge it within the published response target, give it a severity and
   a fix decision, and record the report in the project's intake register with
   its received and first-response dates. Until the intake register is in
   place, the draft advisory is that record: a draft advisory exists to
   privately discuss the vulnerability ([GitHub docs][gh-advisory-create]), so
   note both dates in its description or as its first comment, where they stay
   checkable against the published response targets.

2. **Temporary private fork.** The temporary private fork is created from the
   advisory page ([GitHub docs][gh-fork-create]); the advisory admin then adds
   the reporter, the code owner and the reviewer as collaborators
   ([GitHub docs][gh-fork-collab]).

3. **Fix branch inside the fork.** The reporter pushes the regression test —
   red without the fix, green with it — and, where one is prepared, the fix
   itself. The code owner completes and reviews the fix on the same branch.
   The pull request is opened **inside the temporary private fork against the
   fork's `main`**, not against the public repository ([GitHub
   docs][gh-fork-pr]). Nothing here is visible on the public `main`.

4. **Verification — the CI substitute.** CI cannot run in the fork:
   integrations, including CI, cannot access temporary private forks, and
   status checks do not run on the fork's pull requests ([GitHub
   docs][gh-fork-create], [GitHub docs][gh-fork-merge]). The verification
   checklist below is run locally instead, and the results are posted as a
   comment on the fork's pull request.

5. **Approval.** One maintainer reviewer approves the fork's pull request.
   Approval plus the posted verification report is what the merge decision in
   the next section relies on.

6. **Merge to `main`.** Only users with admin permission on the security
   advisory can merge its changes ([GitHub docs][gh-fork-merge]). The advisory
   admin merges from the advisory page with **Merge pull request(s)**. This is
   the only path from the fork to the upstream `main`; individual pull
   requests in the fork cannot be merged one by one — the button merges all
   open fork pull requests at once ([GitHub docs][gh-fork-merge]). Before
   merging, the advisory admin closes every other open pull request in the
   fork, so exactly one pull request — the approved one with its verification
   report — is open to be merged. The fix carries no crate version bump
   (checklist 8): `release-plz release` publishes every manifest version that
   is not yet on crates.io on every push to `main`
   ([RELEASING.md](../RELEASING.md#releasing-automated)), so a bump merged
   with the fix would publish the fixed crate before the advisory; the fix's
   own version reaches `main` later, through the Release PR that is the patch
   release (step 9). The no-bump rule covers the fix's own diff only: a
   publish that failed leaves its version in the manifests, unpublished, on
   `main` until a later push retries it
   ([RELEASING.md](../RELEASING.md#how-the-flow-works)). The merge of the fix
   is such a push — without a further check it publishes an affected crate's
   unfixed version, and creates its GitHub Release, while the advisory is
   still private. Checklist 9 closes this: before merging, every affected
   crate that release-plz can publish must have its manifest version already
   on crates.io — a crate release-plz skips (`publish = false`, or no
   `version` field) is never published, so the merge push cannot publish it
   ([RELEASING.md](../RELEASING.md#what-gets-published)). When one is not,
   publish it first — re-running the release workflow publishes whatever the
   target branch carries
   ([RELEASING.md](../RELEASING.md#emergency--manual-release)) — and merge
   only after checklist 9 passes. The check reads the state of `main` the
   merge will publish: when an affected crate's manifest version on `main`
   changed after the report was posted — a Release PR merging is one way —
   checklist 9 runs again before the merge.

7. **Publish the advisory.** The merge makes the fix public, so publication
   follows promptly and does not wait for public CI (step 8). The fixed
   version is added to the advisory *before the merge* — publishing without
   it leaves users with no safe version to update to ([GitHub
   docs][gh-publish]). Publishing deletes the temporary private fork
   ([GitHub docs][gh-publish]). Publication comes before the patch release in
   the [disclosure process](../../SECURITY.md#disclosure-process).

8. **Public CI runs.** The merge lands on the public `main` and its CI runs
   publicly for the first time. A red run is not a publication gate — the fix
   was already verified and approved (steps 4-5); it is handled with a
   follow-up pull request against the public `main`. Do not revert:
   reverting would put the vulnerable code back on the public `main` and
   publicly flag the merge as a security change.

9. **Patch release.** The patch release carrying the fix follows the
   publication; the release automation is described in
   [RELEASING.md](../RELEASING.md). The remaining steps — notification via
   GitHub releases, and public disclosure after the update window — are the
   ones in the [security policy](../../SECURITY.md#disclosure-process).

10. **CVE (optional).** If a CVE ID is wanted, request it on the advisory page
    ([GitHub docs][gh-cve]).

## Verification before merge (the CI substitute)

Because CI does not run in the fork ([GitHub docs][gh-fork-create]), the
checks below stand in for it. The commands mirror what public CI runs on
[ci.yml](../../.github/workflows/ci.yml), [fmt.yml](../../.github/workflows/fmt.yml)
and [gear-scoped-ci.yml](../../.github/workflows/gear-scoped-ci.yml); `<crate>`
is a touched crate and `<test>` is the regression test.

| # | Check | Command | Mirrors |
|---|---|---|---|
| 1 | Regression test is red without the fix, green with it | `cargo nextest run -p <crate> <test>` | test lanes in [ci.yml](../../.github/workflows/ci.yml) |
| 2 | Touched crates' tests | `cargo nextest run -p <crate>` | test lanes in [ci.yml](../../.github/workflows/ci.yml) |
| 3 | Clippy with the CI flags | `cargo clippy -p <crate> --all-targets --all-features -- -D warnings -D clippy::perf` | clippy job in [ci.yml](../../.github/workflows/ci.yml); flags from [`CLIPPY_FLAGS`](../../.gears-dna/gears.mk) |
| 4 | Formatting | `cargo fmt --all --check` | `make fmt`, run by [fmt.yml](../../.github/workflows/fmt.yml) |
| 5 | Dependencies changed | `make security` — `deny` plus the FIPS dependency policy | the blocking `cargo deny check` gate in [ci.yml](../../.github/workflows/ci.yml#L1355); the `deny` target in [gears.mk](../../.gears-dna/gears.mk#L750); the `fips-policy` target, which the repository says to run on every PR that touches dependencies ([gears.mk](../../.gears-dna/gears.mk#L760)) |
| 6 | Architecture lints | `make dylint` | the "Run architecture lints" step in [ci.yml](../../.github/workflows/ci.yml#L1621); part of the standard CI target set in [gears.mk](../../.gears-dna/gears.mk#L76) |
| 7 | Change to a shared crate — anything under `libs/` or any crate other workspace crates depend on | `make GEAR= GEAR_TEST_ARGS= test` — the workspace run (`cargo nextest run --workspace`) | the `test` target in [gears.mk](../../.gears-dna/gears.mk#L846). Rows 1-2 scope to `-p <crate>`, which builds the crate and its dependencies but no reverse dependent, and the fork runs no CI. `GEAR` and `GEAR_TEST_ARGS` are `?=` defaults ([gears.mk](../../.gears-dna/gears.mk#L91-L92)), so the empty command-line assignments are what keep the run workspace-wide |
| 8 | Fix branch changes no crate version | `git diff origin/main...HEAD -- '*Cargo.toml'` shows no `version` change | the release flow in [RELEASING.md](../RELEASING.md#releasing-automated): `release-plz release` publishes every manifest version not yet on crates.io on every push to `main` |
| 9 | Affected publishable crates' manifest versions are already on crates.io | `cargo info <crate>@<version> --registry crates-io` for each affected crate that release-plz can publish — a `version` in the manifest and no `publish = false`; a version absent from crates.io fails with `could not find`; a bare `cargo info` inside the fork workspace prints the local manifest for a matching member instead of querying, so the flag is load-bearing | the release flow in [RELEASING.md](../RELEASING.md#how-the-flow-works): a failed publish leaves a manifest version on `main` for a later push to publish — the merge is that push (step 6). Crates release-plz skips — `publish = false` or no `version` field — are never published ([RELEASING.md](../RELEASING.md#what-gets-published)) and go into the report as skipped, not passed |

For a change confined to one gear, `make GEAR=<gear> gear-ci` runs the fmt,
clippy and test lanes scoped to that gear and its reverse dependencies — the
exact command [gear-scoped-ci.yml](../../.github/workflows/gear-scoped-ci.yml)
runs on public pull requests. Docs changes are covered by `make lychee`
([docs.yml](../../.github/workflows/docs.yml)).

**Who runs it:** the reporter's team runs the checklist on request or whenever
a fix is pushed to the fork branch; the code owner may run it too.

**Where the results go:** as a comment on the fork's pull request, before the
merge — each check with its pass/fail outcome. This comment is the record the
merge decision rests on, since no CI status can exist for this pull request
([GitHub docs][gh-fork-merge]).

## Who decides a fix is mergeable

The merge decision is: **the maintainer reviewer's approval + the posted
verification report, with every applicable check in it passing**. The advisory
admin performs the merge once both are in place. A report that records a
failed check is not a pass: the check is corrected and a fresh report posted
before the merge. A report covers the fork pull request head it was run on:
a commit pushed after it was posted means the checklist runs again and a
fresh report is posted before the merge. The approval covers the same head:
a commit pushed after the review means the maintainer reviewer reviews and
approves again before the merge — GitHub's dismissal of stale approvals is a
branch-protection rule, and the merge enforces none ([GitHub
docs][gh-fork-merge]). The report speaks for the `main` it
ran against: when an
affected crate's manifest version on `main` changed after it was posted — a
Release PR merging, for one — checklist 9 runs again before the merge
(step 6).

This is deliberately a human gate. GitHub does not run status checks for the
fork's pull requests and does not enforce branch protection rules on the
merge, so the usual automated gates are absent by design ([GitHub
docs][gh-fork-merge]). Approval and the verification report are what stand in
for them.

Merging is blocked while any open fork pull request has merge conflicts, and
only one pull request may target the fork's `main` — if more than one does,
the merge is blocked until the branch is consolidated ([GitHub
docs][gh-fork-merge]).

## Embargo rules

- Until the advisory is published, nothing public names or hints at the flaw:
  no public pull request, issue, commit message, or changelog entry. The
  fork and its pull requests are visible to the advisory's collaborators
  ([GitHub docs][gh-fork-collab]); integrations, including CI, cannot access
  them ([GitHub docs][gh-fork-create]).
- The regression test is merged only together with the fix, on the same fork
  branch and in the same merge — never as a standalone public commit.
- The merge to the public `main` starts the disclosure clock: from that
  commit onward the fix is public, so publication of the advisory and the
  release follow promptly, per the [security
  policy](../../SECURITY.md#disclosure-process).

## Sources

- [Collaborating in a temporary private fork to resolve a repository security vulnerability][gh-fork-create] — GitHub Docs (section anchors cited inline above)
- [Creating a repository security advisory][gh-advisory-create] — GitHub Docs (the draft advisory is private until published; the interim intake record)
- [Publishing a repository security advisory][gh-publish] — GitHub Docs
- [Security policy](../../SECURITY.md) — intake channels, response targets, disclosure order
- [docs/RELEASING.md](../RELEASING.md) — release automation
- [.github/workflows/ci.yml](../../.github/workflows/ci.yml), [fmt.yml](../../.github/workflows/fmt.yml), [gear-scoped-ci.yml](../../.github/workflows/gear-scoped-ci.yml), [docs.yml](../../.github/workflows/docs.yml) — the CI lanes the checklist mirrors
- [gears-rust.mk](../../gears-rust.mk) and [.gears-dna/gears.mk](../../.gears-dna/gears.mk) — make targets and clippy flags

[gh-fork-create]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#creating-a-temporary-private-fork
[gh-advisory-create]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/creating-a-repository-security-advisory#creating-a-security-advisory
[gh-fork-collab]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#adding-collaborators-to-a-temporary-private-fork
[gh-fork-pr]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#creating-a-pull-request-from-a-temporary-private-fork
[gh-fork-merge]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#merging-changes-in-a-security-advisory
[gh-publish]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/publishing-a-repository-security-advisory#publishing-a-security-advisory
[gh-cve]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/publishing-a-repository-security-advisory#requesting-a-cve-identification-number-optional
