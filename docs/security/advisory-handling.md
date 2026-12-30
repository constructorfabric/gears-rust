# Handling a Private Security Advisory

This page is the operational guide for the [security policy](../../SECURITY.md):
how a private vulnerability report becomes a published advisory. It covers who
does what, when an advisory is published, how a fix reaches `main`, and which
checks replace CI while the work is private.

The intake channels, response targets and disclosure order come from the
[security policy](../../SECURITY.md). This page follows that order: the fix
merges first, the patch release ships at once, and the advisory is published
after it, naming the released patched version.

## Optionality and maturity levels

Whether the steps in this page are optional follows a method, not a level or
field name, so the rule survives a rename of either: they are required for a
gear whose declared level promises support for production use, or for one that
products may still depend on (still available); they are recommended for a
level that promises no stability yet. The method reads what a level promises in
the [GDL reference][gdl], the live source for the levels and what each
promises.

The outcome is never optional: the [security policy](../../SECURITY.md) sets the
response targets, and this page delivers the outcome for every gear at every
maturity level — every report is acknowledged within the response target and
gets a severity and a fix decision; every security fix ships within the fix
target for its severity, and each published advisory names the affected and
fixed versions.

As of 2026-12-17, every gear with code — and every plugin — declares its
maturity in `gear.gdl` (`maturity = ...`; [GEARBOX.md](../GEARBOX.md) shows
one), and the [GDL reference][gdl] defines what each of the field's four
values — `experimental`, `preview`, `stable` and `deprecated` — promises the
users of a gear; applying the method gives:

| Maturity | What the gear promises its users | This page's steps |
|---|---|---|
| `experimental` | Code exists; the API and the behaviour can change | Recommended |
| `preview` | Usable, not declared stable | Recommended |
| `stable` | Supported for usual production use | Required |
| `deprecated` | Still available, not for new products | Required while it is available |

When the field or its levels are renamed, the method decides the new mapping,
and this table is updated with that change.

A gear with `implementation = "design"` has no code and declares no maturity;
this page has nothing to fix for it until its crate exists. For the rest, the
declared level is visible where it matters: Gearbox tells the product that
links a gear whose level does not promise production support ([GDL
reference][gdl]).

The steps can be scaled to the project's size: one person can hold several
roles.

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

## When we publish an advisory — and when not

Publish an advisory for every security fix that reaches users through a
released version. The advisory names the affected and fixed versions — that is
how users learn which version makes them safe. This includes flaws found
internally, not only reported ones.

Do not publish an advisory in these cases:

- **The report is not a security vulnerability.** Handle it as a normal bug.
- **The report duplicates an existing advisory.** Point the reporter to the
  existing advisory; do not open a second one.
- **The flaw exists only in unreleased code and is fixed before any release.**
  No released version was affected, so there is nothing for users to update
  from.

Decide at triage (step 1), because the decision chooses the path: with an
advisory, the fix goes through the private fork described below; without one,
it is a normal bug fix. When unsure, open a draft advisory — it is private,
and it can be closed with a reason if the report turns out not to be a
vulnerability. A flaw that was already public before the fix still gets an
advisory: it records the affected and fixed versions, but there is no embargo.

## The flow, from report to merged fix

1. **Intake and triage.** The report arrives through one of the private
   channels in the [security policy](../../SECURITY.md#reporting-vulnerabilities).
   Acknowledge it within the published response target. Assign a severity and
   a fix decision, decide whether an advisory is needed (previous section),
   and record the report in the project's intake register with its received
   and first-response dates. Until the intake register is in place, the draft
   advisory is that record — a draft advisory is private
   ([GitHub docs][gh-advisory-create]) — so put both dates in its description
   or first comment. If the fix target for the severity cannot be met, record
   a time-limited risk decision with the reason instead of leaving the report
   silently overdue.

2. **Temporary private fork.** Create it from the advisory page
   ([GitHub docs][gh-fork-create]). The advisory admin adds the reporter, the
   code owner and the reviewer as collaborators
   ([GitHub docs][gh-fork-collab]).

3. **Fix branch inside the fork.** Push the regression test — it fails
   without the fix and passes with it — and the fix on one branch. Open the
   pull request **inside the fork, against the fork's `main`**, never against
   the public repository ([GitHub docs][gh-fork-pr]). Nothing in the fork is
   public.

4. **Verification.** CI does not run in temporary private forks
   ([GitHub docs][gh-fork-create], [GitHub docs][gh-fork-merge]), so run the
   checks in "Verification before merge" locally, and post the results as a
   comment on the fork's pull request.

5. **Approval.** One maintainer reviewer approves the fork's pull request.
   The approval and the posted verification report are the merge decision
   (see "Who decides a fix is mergeable").

6. **Merge to `main`.** An advisory admin merges from the advisory page with
   **Merge pull request(s)** — the only path from the fork to `main`
   ([GitHub docs][gh-fork-merge]). The button merges every open pull request
   in the fork at once, so close all other open fork pull requests first. The
   release checks in "Verification before merge" pass before the merge;
   they keep the merge push itself from publishing the fixed crate, so the
   patch release happens in the Release PR merge that follows.

## Verification before merge

CI does not run in temporary private forks ([GitHub docs][gh-fork-create]),
so run these checks locally in the fork checkout, before the merge. `<gear>`
is the affected gear and `<test>` the name of the regression test.

- **While iterating:** `make GEAR=<gear> gear-ci` runs the formatting and
  clippy lanes on the gear's own crates, and the test lane on those crates
  and on every workspace crate that depends on them (`--include-rdeps`;
  [gears.mk](../../.gears-dna/gears.mk)). This is the same command
  [gear-scoped-ci.yml](../../.github/workflows/gear-scoped-ci.yml) runs on
  public pull requests.
- **Red and green:** `make GEAR=<gear> GEAR_TEST_ARGS='<test>' test` runs the
  regression test over the gear's crates and their dependents. It fails
  before the fix and passes after it.
- **Before approval:** `make GEAR= GEAR_TEST_ARGS= check` runs the
  repository's full local gate: formatting, Constructor Studio validation,
  Docker pins, clippy, link check, dependency and FIPS policy, architecture
  lints, GTS docs and the workspace tests. The empty overrides matter:
  `GEAR` and `GEAR_TEST_ARGS` are make variables with `?=` defaults
  ([gears.mk](../../.gears-dna/gears.mk)), so a value exported in a
  gear-scoped shell would narrow the test lane and still report a pass. A
  docs-only change needs only `make lychee`, which is what
  [docs.yml](../../.github/workflows/docs.yml) runs.

Three release checks have no make target:

- **The fix changes no crate version.** `git diff <public-main>...HEAD --
  '*Cargo.toml'` shows no `version` change, where `<public-main>` is the
  public `main` commit merged into the fix branch (see "Who decides a fix is
  mergeable").
- **Every affected crate release-plz can publish already has its manifest
  version on crates.io.** `cargo info <crate>@<version> --registry crates-io`
  succeeds for each of them; a version absent from crates.io fails with
  `could not find`. The `--registry crates-io` flag matters: inside the fork
  workspace, `cargo info <crate>@<version>` without it resolves a workspace
  member to its local manifest and prints `(from ./)` instead of querying
  crates.io. Crates with `publish = false` or no `version` field are never
  published to crates.io
  ([RELEASING.md](../RELEASING.md#what-gets-published)) — record them as
  skipped, not passed, unless the next check covers them.
- **Every `git_only` package already has the tag for its manifest version on
  public `main`.** For each `git_only` entry in
  [`release-plz.toml`](../../release-plz.toml), affected or not, `git
  ls-remote --exit-code --tags https://github.com/constructorfabric/gears-rust
  refs/tags/<name>-v<version>` succeeds; record it as passed, not as skipped.
  Such a package is versioned by its tags, and one with no matching tag is
  released as new ([release-plz docs][rp-git-only]), with its image and chart
  built from that release
  ([release-plz.yml](../../.github/workflows/release-plz.yml)).

Why the release checks: release-plz publishes every manifest version not yet
on crates.io, and tags every untagged `git_only` version, on every push to
`main`
([RELEASING.md](../RELEASING.md#releasing-automated)). A version bump merged
with the fix would publish the fixed crate on the merge itself, before the
patch release is cut. A manifest version left on `main` by a failed publish
would be published by the merge itself, ahead of the Release PR that cuts the
patch release ([RELEASING.md](../RELEASING.md#how-the-flow-works)). An
untagged `git_only` version would likewise ship its image and chart from the
merged fix. So: no bump, every affected publishable crate already on crates.io and every
`git_only` version tagged; release a missing one first
([RELEASING.md](../RELEASING.md#emergency--manual-release)), then merge. Rerun
the second and third checks if a manifest version they cover changed on `main`
after the report was posted — a Release PR merging is one way that happens.

**Who runs it:** the code owner, or a collaborator on request, whenever the
fix branch changes. **Where the results go:** a comment on the fork's pull
request before the merge, each check with pass/fail. That comment is the
record the merge decision relies on.

## Who decides a fix is mergeable

A fix is mergeable when two things are in place: the maintainer reviewer's
approval, and a posted verification report in which every applicable check
passes. The advisory admin then merges. A report that records a failed check
is not a pass: correct the check and post a fresh report before the merge.

Both cover the current head of the fork's pull request. After a new commit,
rerun the checks, post a new report and get a fresh approval. GitHub dismisses
stale approvals only under branch protection, and the advisory merge enforces
none ([GitHub docs][gh-fork-merge]) — so this is a rule the maintainer
reviewer follows, not one GitHub enforces. GitHub also runs no status checks
on the fork's pull requests
([GitHub docs][gh-fork-create], [GitHub docs][gh-fork-merge]); the approval
and the report take their place.

The fork was created from public `main` as it was then, and public
development continues while the advisory is private, so the fix is verified
together with the public `main` it will land on. Before posting the report,
merge current public `main` into the fix branch and run the checks on that
tree; the base for the release checks is the public `main` commit you
merged, not `origin/main`: in a clone of the private fork, `origin` is the
fork, whose `main` stays at the fork point, so public version bumps would
otherwise read as the fix's own. If public `main` gains commits after the
report, repeat: merge them, rerun the checks, post a fresh report and get a
fresh approval. GitHub blocks only a textual merge conflict ([GitHub
docs][gh-fork-merge]) — a semantic conflict with the new `main`, such as a
moved API or a changed test, is caught here or not at all, because no
status check runs in the fork and public CI runs after the merge, gating
neither the release nor the advisory (step 5 below).

Merging is blocked while any open fork pull request has merge conflicts, and
only one pull request can target the fork's `main`
([GitHub docs][gh-fork-merge]).

## What to do when we publish an advisory

1. **Complete the advisory before the merge.** Affected versions, severity,
   CWE, a description a user can understand, and credit for the reporter if
   they want it. One field waits for the release flow: the patched version is
   the one the Release PR publishes, so add it when that PR opens or updates
   (step 3), and check it against the published release before publishing.
   Publishing without it leaves users with no safe version to update to
   ([GitHub docs][gh-publish]).
2. **Merge the fix** (step 6 of the flow). The merge puts the fix on public
   `main`.
3. **Ship the patch release at once.** The merge makes release-plz open or
   update a Release PR with the version bump for the fix; merging it is what
   releases — that push publishes the crates and creates the GitHub release
   ([RELEASING.md](../RELEASING.md#how-the-flow-works)). Keep the window
   between the merge and the release as short as possible: the merged diff
   already reveals the fix, so users need the upgrade to exist.

   **When the fix touches only crates release-plz does not release.** Crates
   with no `version` field, or with `publish = false` and no `git_only`
   entry in [`release-plz.toml`](../../release-plz.toml), are skipped
   completely — no version bump, no tag, no changelog, no release
   ([RELEASING.md](../RELEASING.md#what-gets-published)). The Release PR
   carries no patched version for them, so the patched version is the one of
   each released artifact that contains the fix: a `git_only` package is
   version-managed and tagged from the Release PR, and its image and chart
   are published from that tag. Check the release's tree for the fix before
   the advisory names it (step 4), and the affected releases' trees for the
   vulnerable code separately: an advisory is due whenever a released
   artifact contains the vulnerable code, even before a released artifact
   carries the fix. Ship the fix in a released artifact (the Release PR tag,
   and the image and chart built from it), then publish. Only when no
   released artifact ever contained the vulnerable code is it [the
   unreleased-code
   case](#when-we-publish-an-advisory--and-when-not): no advisory is
   published, and the fix report records that.
4. **Publish the advisory** from the advisory page
   ([GitHub docs][gh-publish]), naming the affected and the patched versions
   that the release has just published. This is the disclosure, and it comes
   after the patch release, as the [OpenSSF guide][ossf-vd] and the
   [RustSec guide][rustsec-guide] advise: publish the advisory only once a
   fixed version is there to upgrade to. Publishing deletes the temporary
   private fork ([GitHub docs][gh-publish]); after that the fix lives only on
   public `main`. The advisory and the GitHub release notes are the
   notification — there is no separate announcement.
5. **Watch the first public CI run.** It runs on `main` after the merge and
   does not gate the release or the advisory. If it fails, fix it with a
   follow-up pull request against `main`. Do not revert the fix: a revert puts
   the vulnerable code back on `main`.
6. **Answer the reporter,** with the published advisory and the fixed version.
7. **Optional CVE.** Request one from the advisory page
   ([GitHub docs][gh-cve]) and add the ID to the advisory when it is assigned.
8. **Corrections later.** Edit the advisory; never delete it.

## While the advisory is private

- Until the advisory is published, nothing public names or hints at the flaw:
  no public pull request, issue, commit message or changelog entry. The fork
  and its pull requests are visible only to the advisory's collaborators
  ([GitHub docs][gh-fork-collab]); integrations, including CI, cannot access
  them ([GitHub docs][gh-fork-create]).
- The regression test merges only together with the fix, on the same fork
  branch and in the same merge — never as a separate public commit.
- The merge to public `main` makes the fix public. The patch release follows
  at once and the advisory right after it, in the order the [security
  policy](../../SECURITY.md#disclosure-process) publishes.

## Sources

- [GDL reference][gdl] — the four gear maturity levels and what each promises
- [Collaborating in a temporary private fork to resolve a repository security vulnerability][gh-fork-create] — GitHub Docs (section anchors cited inline above)
- [Creating a repository security advisory][gh-advisory-create] — GitHub Docs (the draft advisory is private until published; the interim intake record)
- [Publishing a repository security advisory][gh-publish] — GitHub Docs
- [Guide to implementing a coordinated vulnerability disclosure process for open source projects][ossf-vd] — OpenSSF (cut a release and publicly disclose the issue)
- [RustSec advisory-db maintainer's guide][rustsec-guide] — RustSec (publish once the fix ships; ask upstream for a point release if the fix is only in git)
- [Security policy](../../SECURITY.md) — intake channels, response targets, disclosure order
- [docs/RELEASING.md](../RELEASING.md) — release automation
- [release-plz configuration, the `git_only` field][rp-git-only] — release-plz docs (versions come from git tags)
- [release-plz.toml](../../release-plz.toml), [.github/workflows/release-plz.yml](../../.github/workflows/release-plz.yml) — the `git_only` packages and their release run
- [.github/workflows/gear-scoped-ci.yml](../../.github/workflows/gear-scoped-ci.yml), [docs.yml](../../.github/workflows/docs.yml) — the CI lanes the checks mirror
- [gears-rust.mk](../../gears-rust.mk) and [.gears-dna/gears.mk](../../.gears-dna/gears.mk) — the make targets

[gdl]: https://github.com/constructorfabric/gearbox/blob/main/docs/gdl.md
[gh-fork-create]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#creating-a-temporary-private-fork
[gh-advisory-create]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/creating-a-repository-security-advisory#creating-a-security-advisory
[gh-fork-collab]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#adding-collaborators-to-a-temporary-private-fork
[gh-fork-pr]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#creating-a-pull-request-from-a-temporary-private-fork
[gh-fork-merge]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/collaborating-in-a-temporary-private-fork-to-resolve-a-repository-security-vulnerability#merging-changes-in-a-security-advisory
[gh-publish]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/publishing-a-repository-security-advisory#publishing-a-security-advisory
[gh-cve]: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/publishing-a-repository-security-advisory#requesting-a-cve-identification-number-optional
[ossf-vd]: https://github.com/ossf/oss-vulnerability-guide/blob/main/maintainer-guide.md
[rustsec-guide]: https://github.com/rustsec/advisory-db/blob/main/MAINTAINERS_GUIDE.md
[rp-git-only]: https://release-plz.dev/docs/config#the-git_only-field
