Created:  2026-12-02 by Constructor Tech
Updated:  2026-12-02 by Constructor Tech

# Moving an installation with its own CredStore plugin to CredStore v2: a brief for a coding agent

This file is written to be handed, as is, to an AI coding agent that works in the
operator's own repositories: the deployment, the server build and the source of
the installation's own CredStore storage plugin. The repository and branch below
are public; the plugin source is not, and nothing here needs it to be.

## The goal

The installation runs the CredStore gear v1 (`cf-gears-credstore` 0.9 and below)
with its own storage plugin, which implements `CredStorePluginClientV1` of the
published `cf-gears-credstore-sdk` 0.2. Move it to CredStore v2 without losing a
stored secret value, first on a development environment. Afterwards the server
runs the v2 gear (`cf-gears-credstore` 0.10.0, SDK 0.3.0) on the same database,
its values are served by a v2 storage plugin, and the old store is retired.

## What the branch holds

Repository `https://github.com/constructorfabric/gears-rust`, branch
`credstore-v2-migration`: `main` with the switch to v2 applied ahead of time.
`main` gets the same switch later, after the installation's development run
([rollout-plan.md](rollout-plan.md)); the names and versions below are the
final ones. It holds:

- **v2 in place of v1.** `gears/credstore/credstore` (the gear),
  `gears/credstore/credstore-sdk` (the SDK with the plugin contract
  `CredStorePluginClientV2`), `gears/credstore/plugins/static-credstore-plugin`
  (in-memory, for development only) and
  `gears/credstore/plugins/vault-credstore-plugin` (HashiCorp Vault or OpenBao,
  KV v2). The consumers in the tree (oagw, settings-service, the Keycloak IdP
  plugin, github-mirror, model-registry) already use the v2 client.
- **The value-migration tool.** The engine
  `gears/credstore/credstore-value-migration` (phases, progress tables, commands)
  and the front `gears/credstore/credstore-value-migration-v1`, which takes an
  existing implementation of the published `CredStorePluginClientV1` directly.
- **The runbook** `gears/credstore/docs/migration/value-migration.md`: the
  procedure, the exit codes, the rollback and the rehearsal.

Read these before changing anything, in this order: the rollout plan
([rollout-plan.md](rollout-plan.md)) and the step-by-step brief with the exact
commands and checks ([verification-brief.md](verification-brief.md)); the runbook; the READMEs of
both tool crates; `gears/credstore/docs/DESIGN.md` §8; ADR-0006 (immutable value
versions) and ADR-0010 (the credential type and its six actions) in
`gears/credstore/docs/ADR/`; the contract in
`gears/credstore/credstore-sdk/src/plugin_api.rs`; the Vault plugin as a working
implementation of that contract.

## Steps

### 1. Choose the new store

The v2 gear stores values only through a `CredStorePluginClientV2` backend.
Either:

- **A.** port the installation's plugin to the v2 contract (step 2), when its
  backend must stay; or
- **B.** move the values into Vault or OpenBao through the Vault plugin of this
  branch, when such a server is available. Then only the old plugin is the
  installation's own, and step 2 is skipped. The mount requirements are in
  `gears/credstore/plugins/vault-credstore-plugin/docs/DESIGN.md` §4.2.

Ask the operator which one before writing code.

### 2. The v2 implementation of the plugin (choice A)

- Implement `CredStorePluginClientV2` from `cf-gears-credstore-sdk` 0.3 (this
  branch, by git or path): a versioned key-value store keyed by
  `StoreKey { tenant_id, record_id }`. Every `put` creates a new immutable
  version and returns its `ValueVersion`; `get(key, version)` returns exactly
  those bytes or `None`; `delete_key` removes every version and is idempotent.
  `destroy` is optional (`destroyer()`); offering it promises ordered versions
  per key, and the migration's `tidying` phase uses it. The guarantees are
  listed at the top of `plugin_api.rs`.
- Errors are `CredStorePluginError`: `Unavailable` (transient), `CredentialsRejected`
  (the backend refused the plugin's own credentials), `Internal` (permanent). No
  secret value, key material or token may appear in an error text or a log line.
- Register it as a gear the way `static-credstore-plugin` does
  (`src/gear.rs`): `gts_publication(entities = ...)` publishing one
  `PluginV1::<CredStorePluginSpecV2>` instance with the configured `vendor` and
  `priority`; the gear selects a plugin by vendor.
- Run the SDK conformance suite against it: dev-dependency on
  `cf-gears-credstore-sdk` with the `conformance` feature and
  `credstore_plugin_conformance!(...)` (see the SDK README). It must pass in full.
- Keep the old V1 implementation compiling against the published 0.2 SDK. The
  migration's operator binary is its only user from now on. The front is set to
  the last v1 line, `cf-gears-credstore-sdk` 0.2.27 with
  `cf-gears-toolkit-security` 0.16, and the V1 implementation must be on the
  same line in the binary; how to move either side is in
  [verification-brief.md](verification-brief.md), step 5.

### 3. The operator binary

A small binary, outside the server, as described in the README of
`credstore-value-migration-v1` ("The operator's binary") and shown by its
`examples/migrate.rs`:

- `old`: the installation's existing V1 plugin, constructed directly with the
  deployment's own configuration (`Arc<dyn CredStorePluginClientV1>`);
- `new`: the v2 store, constructed directly with **the same configuration the v2
  gear will use** (the step 2 plugin, or `vault_credstore_plugin::client_from_config`);
  a different mount, prefix or key makes the copy useless;
- `credstore_value_migration_v1::run(old, new).await` as `main`'s result.

The command line is the engine's: `migrate`, `cleanup` and their flags (the
engine's README); the database is given by `--database-url` or
`CREDSTORE_MIGRATION_DATABASE_URL`, the same database the gear uses.

### 4. The installation's own secret types

v2 renames the base type `gts.cf.core.credstore.secret.v1~` to
`gts.cf.core.credstore.credential.v1~`. The ten built-in types are remapped by
the tool. For every type the installation registered itself, register its new id
under the new base type (runbook, Prerequisite 2), write one line
`<old gts id> = <new gts id>` into a file and pass it as
`migrate --type-map FILE`. A row whose type the tool cannot map stops `migrate`
with exit code `2` and a list of the rows; the runbook section "Type ids of the
rows" says what to do.

### 5. Authorization grants

Grants on `gts.cf.core.credstore.secret.v1~` (`read`, `write`, `delete`) match
nothing in v2. Issue new ones against `credential.v1~` with its six actions
(`list`, `read`, `write`, `delete`, `read_secret`, `write_secret`) as ADR-0010,
"Consequences", maps them. They are inert while v1 runs, so issue them before
the downtime window (runbook, Prerequisite 3): without them every call to the
v2 gear fails, however well the values migrated. There is no period when both
sets work; the old grants can be removed once v2 runs.

### 6. The server build and its configuration

Build the server against this branch with the v2 plugin of step 2 linked in (or the
Vault plugin, choice B): every `cf-gears-*` crate from the same commit
([verification-brief.md](verification-brief.md), step 3). In the configuration: the `credstore` gear section
(see `gears/credstore/credstore/README.md`) and the plugin's own section with
the `vendor` the gear selects. The static plugin keeps values in memory only and
must not be configured on the environment being migrated; a
`static-credstore-plugin.config.secrets` block left in the configuration stops
the server at boot (runbook, Prerequisite 4). For the Vault plugin the token
comes only from `token` (in production `${VAULT_TOKEN}` from a secret), see its
README.

### 7. Rehearsal, then the development environment

The commands, the checks after each step and the rollback rehearsal are in
[verification-brief.md](verification-brief.md), steps 6 and 7.

1. Restore a copy of the development database and of the old store into a
   scratch environment, with an empty new store. Run `migrate` until it exits
   `0`, start the v2 server, read every kind of credential back through the
   REST API and through the consumers. The tool has no separate dry run; this
   rehearsal is it.
2. On the development environment, follow the runbook section
   "The migration (downtime)": stop the v1 server, snapshot the database and the
   old store, run `migrate` until exit `0`, re-issue the grants, start the v2
   server, verify.
3. Run `cleanup` only after the values were verified in the running gear; it is
   the point of no return for the old store. Until then the rollback is the
   database snapshot plus the v1 server.

Constraints that the runbook explains in detail:

- stop-the-world: nothing may write to the database or the old store while
  `migrate` runs, and only one `migrate` runs at a time;
- on PostgreSQL the tool's connection must be direct or through a session-mode
  pooler (it holds a session advisory lock), never a transaction-mode one;
- the old and the new store must not share a mount and a prefix;
- never run a schema `down` migration against live data.

## What to report back

For the rehearsal and for the development run: the tool's final report (row
counts per state, remapped types, decisions taken at exit `2`), every exit code
in order, what was verified after the start of v2 and how, and anything in the
contract, the tool or the runbook that did not match the installation. Never
include a secret value, a token or a fence key in the report.

## Do not

- change the engine's phases or progress tables to get past an error; report
  the error instead;
- run `cleanup` before the verification, or `migrate` against the live database
  without a snapshot;
- point the new store at the old store's mount and prefix;
- configure the static plugin on an environment that holds real values.
