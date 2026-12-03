Created:  2026-12-03 by Constructor Tech
Updated:  2026-12-03 by Constructor Tech

# Moving an existing v1 installation to CredStore v2: the rollout plan

This plan is for an installation that runs the CredStore gear v1 with a storage
plugin of its own, and for us. It says who does what, in which order, and what
each side needs from the other before the next stage starts. The hands-on part
for the installation is in [verification-brief.md](verification-brief.md); what
to implement is in [agent-brief.md](agent-brief.md); the procedure itself, with
the exit codes and the rollback, is in the runbook
[value-migration.md](value-migration.md).

## Where things are now

**`main`** holds both generations side by side:

- v1 in place: `gears/credstore/credstore` (`cf-gears-credstore`, last release
  0.9.0 on crates.io), `gears/credstore/credstore-sdk` (`cf-gears-credstore-sdk`,
  last release 0.2.27, plugin contract `CredStorePluginClientV1`) and the static
  plugin. This is what the installation runs today.
- v2 under `gears/credstore/v2/`, under the names `cf-gears-credstore-v2`,
  `cf-gears-credstore-v2-sdk` and `cf-gears-vault-credstore-plugin-v2`. It is
  complete, but nothing is published from it and no consumer uses it yet.

**The branch `credstore-v2-migration`** is `main` plus three things:

- the switch as `main` will get it: v2 under the v1 names and paths
  (`cf-gears-credstore` 0.10.0, `cf-gears-credstore-sdk` 0.3.0 with the
  contract `CredStorePluginClientV2`, `cf-gears-static-credstore-plugin` 0.3.0,
  `cf-gears-vault-credstore-plugin` 0.1.0), v1 removed, every consumer in the
  tree moved to the v2 client;
- the value-migration tool: the engine
  `gears/credstore/credstore-value-migration` and the front
  `gears/credstore/credstore-value-migration-v1`, which takes an existing v1
  plugin as it is;
- these documents and the runbook.

The names and versions in the branch are the final ones. Code written against
the branch does not change when `main` gets the switch; only the place the
dependencies come from changes (stage 3).

Do not mix the branch with `cf-gears-credstore` 0.9.0 from crates.io: that
release is the last **v1**. v2 starts at 0.10.0.

## Stage 1. The installation checks the migration on its development environment

Owner: the installation. Input: the branch at a commit we name, and
[verification-brief.md](verification-brief.md).

1. Build the branch and run its own tests, including the Docker rehearsal of
   the tool, on the installation's machines. This proves the toolchain before
   any code of the installation is involved.
2. Choose the new store: the installation's plugin ported to the v2 contract,
   or Vault / OpenBao through the plugin of this repository.
3. For a ported plugin: implement `CredStorePluginClientV2` and pass the SDK
   conformance suite in full.
4. Build the operator binary: the installation's old plugin plus the new store,
   handed to the front of the tool.
5. Rehearse on a copy of the development database (with a scratch new store),
   start the v2 server on the copy and verify through the REST API and the
   consumers. Rehearse the rollback too.
6. Migrate the development environment itself, in a downtime window, following
   the runbook. Verify. Keep the v1 build and the snapshots until stage 3.
7. Send us the report the brief describes: every exit code, the tool's final
   report, what was verified and how, every mismatch with the documents.

Done when: the development environment runs v2 for some days of normal use
without an open problem, and we have the report.

Anything we fix during this stage lands in the branch as a new commit; we name
the new commit and what it changes, and the installation moves its pin to it.

## Stage 2. We move v2 into the v1 place on `main`

Owner: us. Input: the report of stage 1.

1. Fix in the branch whatever the report found.
2. Bring the switch to `main` through pull requests: v2 takes the v1 paths and
   package names, `gears/credstore/v2/` and the v1 code disappear, the consumers
   move to the v2 client. The tool crates and the documents of
   `docs/migration/` land on `main` too: the installation still needs them for
   its other environments.
3. Release. The crates appear on crates.io under the versions above (a version
   may move forward if something else is released in between; the changelogs of
   the release name the exact ones).
4. Tell the installation the released versions and the `main` commit of the
   release, with the list of changes since the branch commit it verified (we
   expect none that touch its code).

Nothing in the database changes between the branch and the release: the gear's
schema migrations are the same, so an environment migrated in stage 1 stays
migrated.

## Stage 3. The installation moves from the branch to the release

Owner: the installation. Input: the release of stage 2.

1. **Dependencies.** Remove the `[patch.crates-io]` entries (or git
   dependencies) that pointed at the branch. The version requirements stay as
   they were written in stage 1 (`cf-gears-credstore = "0.10"`,
   `cf-gears-credstore-sdk = "0.3"`, `cf-gears-vault-credstore-plugin = "0.1"`)
   and now resolve from crates.io. Run `cargo update` for these crates and
   rebuild.
2. **The plugin.** Run the SDK conformance suite again against the released SDK.
3. **The operator binary.** The front of the tool is not published: move its
   git dependency from the branch commit to the release commit on `main`, and
   rebuild.
4. **The development environment.** Deploy the server built from the release.
   There is nothing to migrate again: `migrate` on that database only reports
   `done`. Run `cleanup` there if it was not run yet, once the values are
   verified (the runbook, "After the migration").
5. **Every other environment, one at a time** (staging first, production last):
   issue the PDP grants for the v2 credential type before the window, rehearse
   on a copy of that environment's database, then the downtime migration,
   verification, some days of observation, and `cleanup`.
6. **When the last environment is done:**
   - `cleanup --include-fence-key --drop-state` on every environment;
   - remove the v1 implementation of the plugin and the dependency on
     `cf-gears-credstore-sdk` 0.2 from the installation's code;
   - delete the operator binary and its copies from the hosts it ran on;
   - retire the old store, or its old entries where the backend stays;
   - remove the old grants on `gts.cf.core.credstore.secret.v1~`;
   - tell us that the installation is done.

## Stage 4. We remove the tool

Owner: us. Input: every installation that held v1 data has finished stage 3.

Delete the two tool crates and the `docs/migration/` directory from `main`, and
delete the branch `credstore-v2-migration`.

## What stays the same through all stages

- The REST surface of the gear, `/credstore/v1/credentials`.
- The plugin contract `CredStorePluginClientV2` and the conformance suite.
- The database schema after `migrate` (`m0001`, `m0002`).
- The gear's configuration section `credstore` and the plugin selection by
  `vendor`.
