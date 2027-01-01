# Gears Kit Sanity Check (dev-only — NOT a kit resource)

Not registered in `.cf-studio-kit.toml` on purpose: this is a maintainer tool for
regression-testing `studio-kit-gears/` itself (the concrete instance of
[gears-rust#5197](https://github.com/constructorfabric/gears-rust/issues/5197),
"Automated regression runs of the kit workflows"), not something a standalone kit
install should ship. It packages, as pinned/reproducible scenarios, everything that
was verified by hand across the session that produced
[gears-rust#5326](https://github.com/constructorfabric/gears-rust/pull/5326).

**Reproducibility rule**: every scenario below pins a concrete PR number, commit, file
path, or hypothetical condition. Never substitute "a small recent PR" or "pick
something" — re-running this suite on an unchanged kit must give the same pass/fail
result every time, which is the entire point of a regression check. If a pinned PR
or its required diff is unavailable, mark the affected scenarios **Blocked** in
[Reporting](#reporting) and record the missing input. Leave the suite incomplete
until those scenarios run against the documented pins. Never substitute a PR during a run.

## How to run

Start with DNA initialized in the source checkout. Dispatch one background agent per
scenario in parallel. Give each agent the full prompt, including any steps it cites.
For read-only checks, set `<WORKTREE_PATH>` to the shared checkout's absolute path.
Tell those agents to change nothing there: no edits, checkout, branch, commit, stash or reset.
For Scenarios 2 and 4–7, use `isolation: "worktree"`, one clean worktree each.
Resolve `<WORKTREE_PATH>` **inside the agent** with `git rev-parse --show-toplevel`.
Stop if it is the shared path. Run all commands and edits in the assigned worktree
unless the scenario calls for a separate scratch directory.

An isolated worktree may start from the default branch. Pass the current kit branch's
tip SHA to each isolated agent. In its own worktree the agent first runs
`git checkout --detach <SHA>`, then verifies `git rev-parse HEAD` and lists
`studio-kit-gears/workflows/`. If the tip or a required file still differs, stop and
report Blocked. Report that SHA first. Never reset
the shared worktree. Keep the kit checkout at that revision even when reviewing another
branch. Collect results as described in [Reporting](#reporting).

In Scenarios 4–7, run `python3 studio-kit-gears/scripts/ensure-dna.py` after checkout.
For 5–7 only, then run `cfs init --yes` and `cfs generate-agents --agent claude -y`.
In those three worktrees, check for `.cf-studio/.core/skills/studio/SKILL.md`
and each required wrapper's
`.claude/skills/cf-gears-<name>/SKILL.md`. Report Blocked if setup fails or a
required file is missing.

---

## Scenario 1 — Repo-wide `{variable}` citations resolve to real, matching content

> Run `cfs resolve-vars --kit gears --flat` from `<WORKTREE_PATH>`. For each of these 17
> variables — `{gears_md}`, `{architecture_manifest}`, `{toolkit_unified_system}`,
> `{toolkit_pr_review_docs}`, `{repo_adrs}`, `{repo_arch}`, `{repo_playbook}`,
> `{guidelines_security}`, `{guidelines_dependencies}`, `{guidelines_gts}`, `{dna_root}`,
> `{iso_29148}`, `{testing_policy}`, `{fips_requirements}`,
> `{gears_security}`, `{ensure_dna_script}`, `{e2e_guide}` — confirm it resolves to a real
> path, open the resolved file/directory, and judge whether the real content genuinely
> supports what cites it in
> `studio-kit-gears/codebase/{rules.md,design-led-rules.md,checklist.md}` and
> `studio-kit-gears/artifacts/*/{rules.md,checklist.md}`. Flag any `{var}` that fails
> to resolve, any mismatch between a citation's claim and the real content, or any
> redundancy between two variables (e.g. check `{gears_security}` vs
> `{guidelines_security}`, and `{repo_playbook}` vs `{gears_md}`, specifically — these
> were previously confirmed distinct, confirm that's still true). Report pass/fail per
> variable, under 350 words total.

**Expected**: all 17 PASS, no broken resolution, no redundancy between the two named
pairs. (Last confirmed: 17/17 PASS at an earlier, different 17-variable set — see PR #5326;
`{e2e_guide}` was then added, then `{dna_rust}`/`{dna_rest}` were consolidated into one
`{dna_root}` directory resource, landing back on 17 by coincidence, not by reverting
anything — re-confirm `{dna_root}` and `{e2e_guide}` specifically on the next pass.)

## Scenario 2 — `ensure-dna.py`, all 3 real install states

> In the fresh isolated `<WORKTREE_PATH>` with DNA not yet initialized, run
> `python3 studio-kit-gears/scripts/ensure-dna.py`. Confirm it initializes the submodule
> and `guidelines/DNA/languages/RUST.md` is non-empty. Run the same command again
> immediately and check it reports `present`, exits 0 and leaves the file unchanged.
> With a clean DNA checkout, move just that file to a fresh scratch path. Run the
> script again. It must restore just the missing file from the submodule commit.
> Compare it with the saved copy and restore the original on failure.
> In another fresh scratch directory run `git init -q`, `mkdir -p guidelines/DNA/languages`
> and the script by absolute path. Report each output and exit code. Under 250 words.

**Expected**: initialization and single-file recovery both report `fetched` and exit 0.
The intervening no-op reports `present`. The standalone run reports no DNA submodule
and exits non-zero.

## Scenario 3 — Standalone copy-mode install bundles everything with real content

> In a fresh scratch directory (not `<WORKTREE_PATH>`), run: `git init -q`, then
> `cfs init --yes`, then `cfs kit install --path <WORKTREE_PATH> --install-mode copy --kit
> gears` (add `--force --approve-overwrite scripts --approve-overwrite
> ensure_dna_script` plus any other resource ids it names as changed, if this isn't the
> first install there). For the tool permission prompt, see Scenario 12.
> Then run `cfs resolve-vars --kit gears --flat` from that scratch
> directory. Check the 17 variables in Scenario 1 plus `{workflow_toolkit_review}`,
> `{workflow_gear_creator}`, `{skill_toolkit_pr_review}` and `{skill_gear_creator}`.
> Resolve real paths, including symlinks. Every installed file must be under this
> scratch project's `.cf-studio/config/kits/gears/`, outside `<WORKTREE_PATH>`.
> Compare each file byte-for-byte with its source and reject empty or blank copies.
> For a directory, use `git ls-files` inside its source directory (including the DNA
> submodule) and check every listed file at the same relative path in the copy.
> Check each skill's `SKILL.md` explicitly. Report file counts and total file bytes
> per variable, with any discrepancies. Under 300 words.

**Expected**: all 21 resources resolve locally with matching, non-empty contents.

## Scenario 4 — `toolkit-pr-review` skill, live, pinned PR

> In `<WORKTREE_PATH>`, run the `toolkit-pr-review` skill in local mode against the
> *merged* PR **#5213** (`fix(settings-service): walk live tenants only under the
> subtree budget`, constructorfabric/gears-rust — 5 Rust/manifest files). Since it's
> already merged, get the merge SHA with `gh pr view 5213 --repo
> constructorfabric/gears-rust --json mergeCommit --jq .mergeCommit.oid`.
> If `git rev-parse --verify <sha>^1` fails, run
> `git fetch --depth=2 https://github.com/constructorfabric/gears-rust.git <sha>`.
> If another fetch holds `shallow.lock`, wait for it to finish, then repeat the
> parent check and fetch only if still needed.
> Report Blocked if the merge or its first parent is still unavailable.
> Create a uniquely named local branch at that SHA with `git branch <branch> <sha>`
> without switching the kit checkout. Run `toolkit-pr-review local <branch> --base
> <parent>` with the first parent from `git rev-parse <sha>^1`. Return the merge and
> parent SHAs, reviewed files and findings with rule IDs and locations for comparison.
> Confirm all 7 sub-agents (errors, security, async, design, tests, toolkit,
> architecture) run and produce findings that cite real file:line locations in the diff
> (not generic filler) — specifically expect something resembling the `RUST-TYPE-001`
> finding on a hardcoded `TenantStatus` vec previously found here. Report pass/fail and
> whether the findings still look grounded. Under 250 words.

**Expected**: PASS, 7 sub-agents, grounded findings. (Last confirmed: PR #5326.)

## Scenario 5 — Full `cf-gears-pr-review` end-to-end, pinned PR

> In `<WORKTREE_PATH>`, follow `studio-kit-gears/workflows/pr-review.md` literally, in
> order, exactly as `/cf-gears-pr-review 5288` would, against PR **#5288**
> (`fix(quota-enforcement): build GTS ids with gts_id! and document the canonical
> resources`, constructorfabric/gears-rust — 4 files): `python3
> studio-kit-gears/scripts/pr.py fetch 5288`, select the "Code Review" prompt, run the
> architecture pass, reviewer-comment analysis, the guardrail pass, then step 4c3 (which
> should now say to run `cf-gears-toolkit-review` rather than invoking the underlying
> skill directly — confirm the wording actually says that). Confirm the resulting
> `.prs/5288/review.md` has the mandatory "Architecture" section, and that step 4c3
> fired and populated the Correctness/Conformance/Style/Performance/Tests/Security
> sections from real findings, not generic filler. Report pass/fail and the final
> verdict reached. Under 300 words.

**Expected**: PASS, Architecture section present, step c3 fires via `cf-gears-toolkit-review`,
verdict ✅ APPROVE. (Last confirmed: PASS. Found HIGH `RUST-TYPE-001` — the `FromStr`
refactor loses a compile-time duplicate-GTS-id guard — and LOW `TEST-QUALITY-5`; neither
merge-blocking. Confirmed step c3's wording explicitly delegates to `cf-gears-toolkit-review`
and never calls `toolkit-pr-review` directly.)

## Scenario 6 — `cf-gears-toolkit-review` workflow + `{skill_toolkit_pr_review}` bundling, live, pinned PR

> In your own isolated `<WORKTREE_PATH>`, read `studio-kit-gears/workflows/toolkit-review.md`.
> Check that it forwards arguments to `{skill_toolkit_pr_review}` and resolves the
> bundled agent names, docs and scripts. Independently repeat Scenario 4's branch
> setup for #5213 with a different branch name. Run `cf-gears-toolkit-review local
> <branch> --base <parent>` with that same merge's first parent. Check the base in
> `prepare`'s `meta.json` and return the same evidence as Scenario 4. Under 200 words.

**Expected**: the wrapper passes the base through. Compare both reports and check
the standalone copy as described in [Reporting](#reporting).

## Scenario 7 — `cf-gears-gear-creator` workflow, live, pinned edit

> In `<WORKTREE_PATH>`, read `studio-kit-gears/workflows/gear-creator.md` in full — confirm
> it forwards arguments to `{skill_gear_creator}` and respects the project's reference
> gear and lint mappings. Exercise it against this exact pinned edit: add field
> `min_display_name_length: usize` (default `1`)
> to `pub struct ServiceConfig` in
> `examples/toolkit/users-info/users-info/src/domain/service/mod.rs`, plus the required
> call-site update in `examples/toolkit/users-info/users-info/src/gear.rs`'s `ServiceConfig`
> struct literal (no `..Default::default()` there, so the new field must be added
> explicitly). Confirm `git status --porcelain` is clean before starting. Run the real
> skill's verify step with `cargo build -p users-info`, `cargo clippy -p users-info`,
> `cargo gears lint --dylint -P users-info` and `cargo test -p users-info`. Restore only those two files
> in this isolated worktree when done. Confirm `git status --porcelain` is clean
> afterward. Report pass/fail. Under 200 words.

**Expected**: PASS. All 4 verify commands green, scoped to `users-info`; the wrapper forwards
arguments and uses the reference-gear and lint mappings; both files restored and the
worktree clean. (Last confirmed: PASS on this pinned edit with an earlier wrapper;
re-confirm with the current one.)

## Scenario 8 — Smart CI routing: fact-detection and `{testing_policy}` routing

> Read the full current `studio-kit-gears/modules/code-stage-router.md`, specifically
> `GearsCodeDispatchContext` and `GearsCodeClose`/`GearsCodeStageRoute`, plus
> `docs/toolkit_unified_system/15_testing_and_ci.md` section "7.4 Local CI Routing".
> Hand-trace these 4 fixed hypothetical slices as a PDSL interpreter would (do not substitute different ones):
> (a) a slice that only edits `gears/<gear>/src/domain/service/foo.rs`, in a gear
> without REST endpoints — expect ONLY
> `gear-ci`+`dylint` (+`cfs validate` if feature-led), nothing routed;
> (b) a slice that adds `gears/<gear>/src/api/rest/handlers/new_thing.rs` where the gear
> has a server feature — expect `make openapi GEAR=<gear>` additionally routed;
> (c) a slice that bumps a dependency version in `gears/<gear>/Cargo.toml` — expect
> `make deny` AND `make shear` both routed (not just deny — confirm the shear row's
> wording no longer requires an undetectable "added/removed, not bumped" distinction);
> (d) a slice to `libs/toolkit/src/some_file.rs` — expect `make test-fips` routed (confirm
> the git-status scope in `GearsCodeDispatchContext` actually includes `libs/toolkit/`
> now, not just `gears/<gear>/`). Report pass/fail per scenario. Under 300 words.

**Expected**: all 4 PASS. (Last confirmed: PR #5326, after 2 rounds of bugfixes — this
scenario exists specifically because the first version silently failed (c) and (d).)

## Scenario 9 — `GearsCodeChainSweep`: last-feature detection and blocked-routing

> Read the full current `studio-kit-gears/modules/code-stage-router.md`'s
> `GearsCodeClose`/`GearsCodeChainSweep`. Hand-trace these 4 fixed hypothetical closes:
> (a) a FEATURE slice finishes but the FEATURE has more unimplemented slices — expect
> `GEARS_LAST_FEATURE_IN_CHAIN=false`, no sweep, same `cf-git-commit` pin as always;
> (b) a FEATURE finishes its last slice but siblings in its DECOMPOSITION are still
> pending — expect no sweep, `cf-git-commit` pinned;
> (c) a design-led (`cf-gears-coding`) run finishes its last slice — expect the sweep TO
> run (design-led has no DECOMPOSITION/FEATURE layer, so "every slice implemented" alone
> means chain-complete — confirm this branch is separate from the feature-led backreference
> check, not conflated with it);
> (d) a feature-led run's FEATURE has a missing/malformed DECOMPOSITION backreference —
> expect `GEARS_LAST_FEATURE_IN_CHAIN=false` (NOT treated as chain-complete) and the same
> `cf-git-commit` pin as if there were more features pending.
> Then confirm: when `GearsCodeChainSweep` returns `blocked` with a finding naming a
> specific FEATURE, the re-routed `validate` stage's payload carries THAT feature's path/
> slice, not the just-closed one; when a finding names DESIGN itself, it routes to
> `cf-gears-doc-design` instead; and confirm the findings riding in `NEXT_ACTION_PAYLOAD`
> use the canonical `review-findings` key, NOT a `GEARS_*`-prefixed one (check this
> specifically — `GearsCodeStageResolve` strips `GEARS_*` fields when building
> `GEARS_FORWARD_PAYLOAD`, which would silently drop a `GEARS_*`-named payload field).
> Report pass/fail per check. Under 350 words.

**Expected**: all PASS. (Last confirmed: PR #5326, after 3 rounds of bugfixes — (c)/(d)'s
mode-conflation and the `GEARS_*`-stripping issue were both real bugs caught by this exact
scenario shape; re-running it is specifically meant to catch a regression if either ever
comes back.)

## Scenario 10 — Manifest structural integrity

> In `<WORKTREE_PATH>`, run `cfs kit validate` and confirm 0 errors (note the exact
> warning count — compare it to the last known baseline of 8 warnings across
> ADR(1)/DECOMPOSITION(1)/DESIGN(2)/FEATURE(2)/PRD(2), all pre-existing frontmatter/
> heading issues unrelated to this kit's generation-rules work; a NEW warning beyond
> these is a regression to flag). At the repository root parse the manifest:
>
> ```sh
> python3 - <<'PYTHON'
> import tomllib
> with open(".cf-studio-kit.toml", "rb") as f:
>     kit, = (k for k in tomllib.load(f)["kits"] if k["slug"] == "gears")
> bindings = [(r["id"], sorted(r["artifacts"])) for r in kit["resources"] if "artifacts" in r]
> print(bindings)
> assert bindings == [("constraints", ["ADR", "DECOMPOSITION", "DESIGN", "FEATURE", "PRD", "UPSTREAM_REQS"])]
> PYTHON
> ```
>
> Report pass/fail. Under 150 words.

**Expected**: 0 errors, the 8 known template warnings and all six artifact bindings
on `constraints` alone.

## Scenario 11 — Full-chapter and `docs/arch` citation coverage (the "what did we miss"
check)

> This scenario exists because the kit's own citation mechanism was twice found to be
> silently incomplete — not broken, just never extended to cover everything it should
> have (see PR #5326's history: #5301's original finding, then a chapter-routing gap, then
> a `docs/arch` gap, each found only because someone asked "are we sure we didn't miss
> anything" rather than trusting the previous pass). Treat this as the standing check for
> a regression of that same failure mode, not a one-off.
>
> **Part A — `docs/toolkit_unified_system` full coverage**: list every file in
> `docs/toolkit_unified_system/`. For each numbered chapter, `grep -rl` its basename
> (without extension) across `studio-kit-gears/*.md`, `studio-kit-gears/codebase/*.md`,
> `studio-kit-gears/artifacts/*/*.md`, and `studio-kit-gears/workflows/*.md` (exclude
> `studio-kit-gears/dev/sanity-check.md` itself). Every chapter must appear at least once;
> confirm `{testing_policy}` resolves to chapter 15 with the local routing table.
> `16_defect_class_to_control_map.md` is expected to appear ONLY from
> `codebase/checklist.md` (review-stage-only is correct for it, not a gap). Report any
> chapter with zero hits.
> **Part B — `docs/arch` subsystem coverage of what the kit already asserts**: read
> `studio-kit-gears/codebase/rules.md`'s and `design-led-rules.md`'s `{repo_arch}`
> Structural bullet (the one naming `errors/`, `authorization/`, `toolkit-oop/`,
> `toolkit-contract-binding/`, `database/TRADEOFFS.md`, `throttling/DESIGN.md`). Confirm
> every path segment it names still exists on disk at the stated location, then
> hand-trace the same two scenarios already confirmed once (don't invent new ones): (i) a
> FEATURE slice adding a new "failed precondition"-style wire error — confirm
> `docs/arch/errors/categories/09-failed-precondition.md` is still the file that matches,
> and that the bullet's wording still points specifically at `errors/categories/` and not
> a vaguer "errors/" reference; (ii) a new out-of-process/gRPC gear — confirm
> `docs/toolkit_unified_system/09_oop_grpc_sdk_pattern.md` still has zero `docs/arch/`
> links of its own (i.e. the kit bullet is still the only route there, not a now-redundant
> duplicate of something the chapter started linking itself). Report pass/fail for both
> parts, under 350 words.

**Expected**: Part A — every chapter ≥1 hit, `16` only from `checklist.md`. Part B — all
named paths exist, both scenarios still PASS, chapter `09` still has 0 internal
`docs/arch/` links (if it ever gains one, the kit bullet's `toolkit-oop`/
`toolkit-contract-binding` clause may need re-checking for redundancy, not automatically
removed). (Last confirmed: this session, pre-commit for PR #5326's third commit — see that
PR's "Tested" section for the two cold-read sub-agent reports this scenario condenses.)

## Scenario 12 — Standalone install actually generates real, dispatchable agents

**Why this exists**: bundling a resource via the manifest (confirmed correct by Scenario 3)
is not the same question as whether `cfs generate-agents` turns it into something a live
Claude Code session can actually invoke. This scenario exists because checking that
distinction once already found two real, non-obvious gaps: the kit's own `workflow_*`
resources DO become invocable skills (`cf-gears-toolkit-review`, `cf-gears-gear-creator`,
etc.) via `generate-agents`, but the bundled `{skill_toolkit_pr_review}`/`{skill_gear_creator}`
directories do NOT — `generate-agents` only processes the kit's own workflow-shaped
resources, never the arbitrary skill directories bundled alongside them; and the 7 bundled
`{agent_toolkit_pr_review_*}` resources originally generated with broader default tools
than the real agents they're copies of, because `KitResource`'s `tools`/`mode` fields
(confirmed in `kit_model.py`) were left unset, so `generate-agents` fell through to its
`mode="readwrite"` default (`Bash, Read, Write, Edit, Glob, Grep`) instead of the real
agents' `Read, Bash`. Fixed by setting `mode = "readonly"` and `tools = ["Read", "Bash"]`
directly on all 7 resource entries — empirically confirmed to produce an exact `tools:`
match post-fix (diffed all 7 against their live sources).

> In a FRESH scratch directory (create one under your own scratchpad, NOT inside
> `<WORKTREE_PATH>`), run: `git init -q`, `cfs init --yes`, then `cfs kit install --path
> <WORKTREE_PATH> --install-mode copy --kit gears` (add `--force --approve-overwrite
> workflow_toolkit_review --approve-overwrite workflow_gear_creator --approve-overwrite
> scripts --approve-overwrite ensure_dna_script`, or whatever resource ids it names as
> changed, if this isn't a first install there — an explicit `tools`/`mode` declaration on a
> resource also triggers a one-time `⚠ Dangerous tool permissions require approval` gate;
> pass the `--approve-tool-risk <hash>` it prints). Then run `cfs generate-agents --agent
> claude -y` and confirm, by listing `.claude/agents/` and `.claude/skills/` in that scratch
> directory:
> (a) `cf-gears-toolkit-review` and `cf-gears-gear-creator` exist under `.claude/skills/`
> and are real, non-trivial PDSL bootstrap files (not stubs) that load
> `{cf-studio-path}/config/kits/gears/workflows/{toolkit-review,gear-creator}.md` as their
> controlling protocol. Run `cfs resolve-vars --kit gears --flat` here. Open each
> installed workflow and follow its `LOAD` to `{skill_toolkit_pr_review}` or
> `{skill_gear_creator}`. Check both installed `SKILL.md` files as in Scenario 3.
> (b) no bare `toolkit-pr-review` or `gear-creator` skill exists under `.claude/skills/`;
> (c) all 7 of `cf-gears-toolkit-pr-review-{architecture,async,design,errors,security,tests,toolkit}.md`
> exist under `.claude/agents/`; for each, diff its `tools:` line against the live source at
> `<WORKTREE_PATH>/.claude/agents/toolkit-pr-review-<area>.md` and confirm an EXACT match
> (`Read, Bash`) — a regression back to the broader `generate-agents` default would mean the
> resource's `mode`/`tools` fields were dropped or the `kit_model.py` default-fallback
> behavior changed. `name` (prefixed) and `description` (generic auto-generated, not the
> real one) are still expected to differ — that part is cosmetic, not a permissions concern,
> and not something this scenario needs to fix.
> Report pass/fail for (a)/(b)/(c), under 300 words.

**Expected**: (a) PASS — both kit skills generated and load the right controlling protocol.
(b) PASS — no bare-named skill generated. (c) PASS — all 7 agents generated under the
`cf-gears-` prefix with an EXACT `tools: Read, Bash` match (not broadened). (Last confirmed:
PASS on all three post-fix, in this session — all 7 agents' `tools:` lines diffed
individually against their live sources, all matched exactly; `cf-gears-gear-creator` and
`cf-gears-toolkit-review` spot-checked for (a).)

---

## Reporting

Collect every scenario's agent result into one table in the run's report. The table
below is its template; a run does not edit this file. Once Scenarios 4 and 6 return,
check that their kit SHAs, merge SHAs, bases and reviewed files match. Compare the
findings by rule and diff location and record any differences in row 6. Mark the
comparison Blocked if either report is unavailable. For the bundled skills in rows 6
and 7, use the scratch checks in rows 3 and 12. A local run alone cannot verify a copy.

| # | Scenario | Pass/Fail/Blocked | Notes (new findings since last pinned run) |
|---|---|---|---|
| 1 | Citation resolution + content match | | |
| 2 | ensure-dna.py (3 states) | | |
| 3 | Standalone copy-mode install | | |
| 4 | toolkit-pr-review live (PR #5213) | | |
| 5 | cf-gears-pr-review end-to-end (PR #5288) | | |
| 6 | cf-gears-toolkit-review live (PR #5213) | | |
| 7 | cf-gears-gear-creator live (baseline) | | |
| 8 | Smart CI routing (4 traces) | | |
| 9 | GearsCodeChainSweep (4 traces + routing) | | |
| 10 | Manifest structural integrity | | |
| 11 | Full-chapter + `docs/arch` citation coverage | | |
| 12 | Standalone install generates real, dispatchable agents | | |

Treat a completed scenario that differs from its expected result as a regression.
Record any proposed baseline change in the run notes. Once a quarter, kit maintainers
review blocked runs and proposed baselines since the last review. If a pin is still
unavailable, validate a specific replacement and update the scenario, expected result
and reporting table together. Adopt confirmed baseline changes at that same review.
