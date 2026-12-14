<!-- @cf:root-agents -->
```toml
cf-studio-path = ".cf-studio"
```

ALWAYS resolve and enforce prerequisites of skills/workflows/commands BEFORE applying user intent.
<!-- /@cf:root-agents -->

# gears-rust

## Layout

The tree changes; list it yourself (`ls`, `cargo metadata`). This section holds only what the tree does not say.

- `libs/` — ToolKit and shared crates. They are published to crates.io and every gear depends on them.
- `gears/` — the gears; `gears/system/` holds the platform gears. A gear is a gear crate plus, usually, an `-sdk` crate that is its public API. Directories are kebab-case.
- `apps/` — binaries that compose gears into a server; `examples/` — reference gears. `examples/toolkit/users-info` is the canonical one.
- `testing/e2e/` — Python E2E suites; `tools/` — the scripts and helper crates behind the make targets.
- A directory may have its own `AGENTS.md`. Read it before you work in that directory or below it.

## Commands

All through make. `make help` lists every target and its parameters; trust it over any list in a document.

- `GEAR=<name>` scopes `fmt`, `clippy`, `test` and `build` to one gear and its SDK; `test` also runs every crate that depends on them. Without `GEAR` they cover the workspace, and `build` builds the example server (release).
- `make gear-ci GEAR=<name>` — what gear-scoped CI runs (fmt, clippy, test).
- `make dylint` — architecture lints (`cargo gears lint`).
- `make check` — the local quality gate for the workspace; its prerequisites are on the `check:` line in `gears-rust.mk`. CI runs more than it does: when adding or renaming crates also run `make check-release-config check-packaging-metadata validate-gear-names`.
- Windows: `python tools/scripts/ci.py <command>` covers part of the targets, with no `GEAR` scoping; `--help` lists the commands.

## Rules CI enforces

- Workspace lints in the root `Cargo.toml`: clippy `pedantic` is deny; no `unwrap`/`expect` outside tests; `unsafe_code` forbidden; `non_ascii_literal` deny, so no em-dashes or curly quotes in string literals. `clippy.toml` disallows raw SeaORM execution methods; use the secure query builders.
- Unused dependencies are caught in CI only by the nightly cargo-shear run (`shear-nightly.yml`), after merge. Remove a dependency when you remove its last use, and run `make shear` (nightly toolchain, cargo-shear) before opening the PR.

## Conventions

- Commits are signed off (`git commit -s`, DCO) and use `<type>(<scope>): <imperative summary>`; types are in `CONTRIBUTING.md` §2.8.
- Unit tests go in sibling `*_tests.rs` files (`docs/toolkit_unified_system/12_unit_testing.md`). A few older modules, some of them in `users-info`, use another layout; do not copy it.
- Published crates must build on the MSRV (`rust-version` in the root `Cargo.toml`), which is older than the toolchain in `rust-toolchain.toml`. No CI job builds on the MSRV, and clippy flags only standard-library APIs that are newer than it, so do not use newer language features.
- Do not copy lists into these files (directories, gears, targets, lanes). Name the command or file that owns the list.

## Where to read more

Load only what the task needs.

- Gear or ToolKit work: the routing table in `docs/toolkit_unified_system/README.md`.
- Adding or changing dependencies: `guidelines/DEPENDENCIES.md`.
- GTS types and IDs: `guidelines/GTS.md`.
- Reviewing a PRD or DESIGN: `guidelines/DESIGN_REVIEW.md`.
- Security controls, FIPS, credentials: `docs/security/SECURITY.md`.
- Releases and versioning: `docs/RELEASING.md`.
- Other guideline entry points: `guidelines/README.md`.

`guidelines/DNA/` (submodule) is a stack-agnostic baseline. Where it conflicts with the ToolKit docs, the ToolKit docs and `docs/arch/errors/DESIGN.md` win: routes go through `OperationBuilder`, not `#[utoipa::path]`; validation errors are `InvalidArgument` → 400, not 422 (only the `toolkit::api::rest::extract` rejections still use 413/415/422).

## Generated or shared files

- Do not edit: `Makefile` (driver), `CHANGELOG.md` (release-plz), `docs/toolkit-pr-review/RULES.md` (`tools/scripts/toolkit-pr-review/lint.py --write-index`), `docs/api/api.json` (`make openapi`), `guidelines/DNA/**` (submodule; changes go to its own repository).
- Repository-specific make targets go in `gears-rust.mk`. `.gears-dna/gears.mk` is the source other gear projects copy: keep it project-agnostic and raise `Version:` and `GEARS_MK_VERSION` together when you change it (`.gears-dna/docs/GEARS_MK.md`).
