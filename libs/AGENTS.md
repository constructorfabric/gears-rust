# libs/

ToolKit and shared crates. Every gear depends on them, and they are published to crates.io.

- New publishable crate: add a `[[package]]` entry to `release-plz.toml` with `changelog_update = false` and `git_release_enable = false` (libs are released under `cf-gears-toolkit`). `make check-release-config` fails without it.
- Each crate has its own explicit `version`; nothing uses `version.workspace`. A dev-dependency that would form a cycle is path-only, with no version (`docs/RELEASING.md` § Dependency ordering).
- Public API changes follow SemVer (`CONTRIBUTING.md` § 3).
- Macro tests are split out: `make test-macros` runs the macro test crates, `make test-no-macros` the rest of the workspace. The two targets in `gears-rust.mk` define the split; update both when you add a macro test crate that belongs in the first.
- Database code is tested against every engine through integration lanes: `make test-db` runs all the `toolkit-db` lanes, `make test-integration LANE=<lane>` one of them (list in `gears-rust.mk` `INTEGRATION_LANES`).
- Design records for these crates: `docs/adrs/toolkit/` and `docs/arch/`; usage guides: `docs/toolkit_unified_system/`.
