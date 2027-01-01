---
cf-studio: true
type: workflow
name: cf-gears-init
description: Invoke when setting up this kit for a project for the first time, or when {ci_commands}/{project_paths} look unconfigured for this project — missing, fully blanked, or still pointing at constructorfabric/gears-rust's own Makefile targets and paths in a project that doesn't have them. Discovers this project's real build/test commands and key paths and writes them into the kit's two facades. e.g. "set up the gears kit for this project", "configure ci-commands", "/cf-gears-init"
version: 1.0
purpose: Discover this project's actual build/lint/test commands and key reference paths, and populate {ci_commands}/{project_paths} so GearsCodeClose/GearsCodeChainSweep's gate commands and path-scoped checks actually run correctly here, instead of gears-rust's own shipped defaults.
---

# cf-gears-init - facade setup

Read-write setup workflow, run once per project (or re-run whenever this project's own
build system or layout changes). Discovers what this project's own build/test tooling and
key reference paths actually are, proposes a mapping for every entry in `{ci_commands}` and
`{project_paths}`, confirms it with the user, and writes only what was confirmed. Writes
nothing else — this workflow never touches artifact content, code, or any other kit file.

```pdsl
UNIT GearsInit
PURPOSE: Discover this project's real build/lint/test commands and key paths, and populate {ci_commands}/{project_paths} so the kit's facades actually match this project.
STATE:
  SET GEARS_INIT_PROJECT_KIND: configured | other-rust | non-rust | unset (default unset, scope workflow_run)
  SET GEARS_INIT_PROPOSED_COMMANDS: object | unset (default unset, scope workflow_run)
  SET GEARS_INIT_PROPOSED_PATHS: object | unset (default unset, scope workflow_run)
DO:
  EMIT "A facade file is missing. Back up local settings, reinstall the kit to restore the file, then re-run cf-gears-init." and STOP_TURN WHEN either facade file is absent
  LOAD {ci_commands} and {project_paths} and read their current values
  RUN GearsInitDetectProjectKind
  CONTINUE GearsInitAlreadyMatches WHEN GEARS_INIT_PROJECT_KIND == configured
  CONTINUE GearsInitDiscover WHEN GEARS_INIT_PROJECT_KIND != configured
RULES:
  NEVER write to {ci_commands} or {project_paths} without the user confirming the full proposed mapping first
  ALWAYS treat gears-rust-specific operations (openapi, gts_docs, test_fips, test_graph_storage, test_onnx_embedding_plugin, test_onnx_embedding_compile_check, test_magika, e2e_local) and gears-rust-specific paths (reference_gear_path, example_server_path, fips_lib_paths) as "leave empty" by default outside a genuinely gears-rust-shaped project; never invent a fictitious equivalent just to fill a field
  ALWAYS keep this workflow scoped to {ci_commands} and {project_paths} only; never propose editing modules/code-stage-router.md, codebase/rules.md, design-led-rules.md, or {testing_policy} to work around a facade gap — a real gap in what the facades can express is a kit bug, not something this workflow should route around
```

```pdsl
UNIT GearsInitDetectProjectKind
PURPOSE: Check the current mappings before offering to change them.
DO:
  RUN check for every key listed in GearsInitDiscover, including keys whose value may be empty
  RUN check each non-empty command without executing it. Check each executable, script, Make target or Just recipe it names, including commands behind wrappers and in chains. Follow included makefiles. Check package scripts, Cargo packages and features against the project manifests. For test_magika check that the command requires `ORT_DYLIB_PATH` and sets a timeout; an unset variable or a missing `timeout` program on this machine is a setup note, not an invalid mapping
  RUN check each non-empty path and each glob in {project_paths} against the project
  SET GEARS_INIT_PROJECT_KIND = configured WHEN both key sets are complete AND at least one command is non-blank AND every non-empty mapping resolves
  SET GEARS_INIT_PROJECT_KIND = other-rust when a root `Cargo.toml` exists, else non-rust WHEN GEARS_INIT_PROJECT_KIND == unset
RULES:
  ALWAYS prefer existing project targets or scripts over assembling new commands
  ALWAYS use discovery for missing keys, a fully blank command table or any mapping that cannot be verified. Allow individual empty values
```

```pdsl
UNIT GearsInitAlreadyMatches
PURPOSE: Offer to revisit skipped commands and paths even when the configured mappings resolve.
DO:
  EMIT "No gear_ci command is configured. Keep this gap or rediscover the project's checks." WHEN gear_ci is blank
  EMIT_MENU GearsInitRerunMenu

MENU GearsInitRerunMenu
TITLE: All configured commands and paths resolve. Keep them or look for new mappings?
OPTIONS:
  1 keep the current mappings -> CONTINUE GearsInitKeep
  2 rediscover commands and paths, including skipped entries -> CONTINUE GearsInitDiscover
  INVALID -> EMIT_MENU GearsInitRerunMenu

UNIT GearsInitKeep
PURPOSE: Finish without writing either file.
DO:
  EMIT "Nothing to change."
  LOAD {cf-studio-path}/.core/skills/studio/modules/ui/next-actions.md
  RUN NextActionsOffer
```

```pdsl
UNIT GearsInitDiscover
PURPOSE: Propose a grounded mapping for every {ci_commands}/{project_paths} entry, confirm it, then write it.
DO:
  RUN inspect the project's Makefile, Justfile and native build manifests, including Cargo.toml and package.json scripts. Use the project's own package manager
  SET GEARS_INIT_PROPOSED_COMMANDS = for each of {ci_commands}'s 13 operations (gear_ci, dylint, full_check, deny, shear, openapi, gts_docs, test_fips, test_graph_storage, test_onnx_embedding_plugin, test_onnx_embedding_compile_check, test_magika, e2e_local):
    a generically-meaningful operation (gear_ci, dylint, full_check, deny, shear) -> this project's own closest real equivalent, using its own tooling (for gear_ci, combine the available build, lint and test commands; `cargo deny check` for deny only when a `deny.toml` is actually present here; "" when nothing comparable exists)
    a gears-rust-specific operation (openapi, gts_docs, test_fips, test_graph_storage, test_onnx_embedding_plugin, test_onnx_embedding_compile_check, test_magika, e2e_local) -> "" (no equivalent) unless this project genuinely has the matching concept (an OpenAPI-generating surface, a GTS-like schema system, a FIPS build lane, a graph-storage-shaped component, ONNX/Magika feature flags, an e2e suite directory) — never invent a fictitious equivalent just to fill the field
  SET GEARS_INIT_PROPOSED_PATHS = for each of {project_paths}'s 3 entries (reference_gear_path, example_server_path, fips_lib_paths):
    this project's own real equivalent when one genuinely exists (a canonical example module/service, a dev/example server binary, library crates with a real FIPS or equivalent security-build concept) -> that real path/list
    "" (or `[]` for fips_lib_paths) when nothing comparable exists here, rather than guessing
  SET the proposal to retain valid non-empty mappings. For each empty entry show any real alternative and let the user keep the skip before confirming. Show missing keys as absent and propose values for them, even when the proposed value is empty
  EMIT the full proposed mapping for both facades as two tables (operation/entry | current value | proposed value | reasoning) for the user to review
  EMIT_MENU GearsInitConfirmMenu
RULES:
  ALWAYS show a blank gear_ci as a gap to confirm in the proposed and revised tables. Name any missing build, lint or test step
  ALWAYS require a compatible ONNX Runtime library via `ORT_DYLIB_PATH` and a timeout for a non-empty test_magika command, including a replacement
  ALWAYS ground every non-empty proposal in something actually observed in this project (a real file, a real target or package script, a real Cargo feature, a real directory) — never propose a command or path that was merely guessed
  ALWAYS propose empty for an entry with no observed real equivalent, and say why in the reasoning column, rather than silently omitting it from the table

MENU GearsInitConfirmMenu
TITLE: Review the proposed {ci_commands}/{project_paths} mapping above. Write it, edit specific entries first, or cancel?
OPTIONS:
  1 write as proposed -> CONTINUE GearsInitWrite
  2 edit some entries -> RUN interactively revise the flagged entries per the user's corrections, then EMIT_MENU GearsInitConfirmMenu again with the updated tables
  3 cancel -> EMIT "No changes written." and STOP_TURN
  INVALID -> EMIT_MENU GearsInitConfirmMenu
```

```pdsl
UNIT GearsInitWrite
PURPOSE: Write the confirmed mapping and spot-check it before declaring success.
DO:
  WRITE the confirmed mappings into {ci_commands} and {project_paths}. Replace existing values in place and add missing keys at the top level in the order listed in GearsInitDiscover. Preserve comments and unrelated entries
  RUN re-read both TOML files and repeat the key, command and path checks from GearsInitDetectProjectKind. Report missing keys, an all-blank command table and unresolved mappings as named follow-ups
  EMIT a summary: what changed in each facade, what was left empty and why, and which spot-checks passed/failed
  LOAD {cf-studio-path}/.core/skills/studio/modules/ui/next-actions.md
  RUN NextActionsOffer
RULES:
  NEVER silently drop an existence-check failure; report it as a named follow-up item, since a wrong command or path is worse than an honestly-empty one
```

---

## Validation Criteria

- [ ] `{ci_commands}`/`{project_paths}` read before any proposal is made
- [ ] Every expected key included, and every proposed non-empty entry is grounded in something actually observed in this project, never guessed
- [ ] Every gears-rust-specific operation/path defaults to empty unless this project genuinely has the matching concept
- [ ] Nothing was written without the user confirming the full proposed mapping first
- [ ] Every non-empty command/path was spot-checked to actually resolve, and any that didn't are flagged, not silently accepted
- [ ] No kit prompt file (`modules/code-stage-router.md`, `codebase/rules.md`, `design-led-rules.md`, `{testing_policy}`) was edited by this workflow

---

## Next Steps

### Options
- [ ] Run `cf-gears-coding` or `cf-gears-implement` on a small slice to exercise the newly-configured gates for real
- [ ] Re-run this workflow later if this project's own build system or layout changes
