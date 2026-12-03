Created:  2026-12-03 by Constructor Tech
Updated:  2026-12-03 by Constructor Tech

# Checking the move to CredStore v2 on a development environment: a brief for a coding agent

This file is written to be handed, as is, to an AI coding agent (or an engineer)
working in the installation's own repositories: the server build, the
deployment and the source of the installation's CredStore storage plugin. It
says what to take, how to build it, how to run it and how to tell that the
migration worked, in the order the work should happen. It is stage 1 of
[rollout-plan.md](rollout-plan.md).

Two documents go with it and are referred to below:

- [agent-brief.md](agent-brief.md): what to implement (the v2 plugin, the
  operator binary, the type map, the grants, the server configuration);
- [value-migration.md](value-migration.md), the runbook: the procedure, the
  exit codes, the failure table and the rollback. Where this brief and the
  runbook differ, the runbook wins; report the difference.

## Ground rules

- Pin the branch by commit (`rev = "<SHA>"`), never by `branch =`. We name the
  commit to use; the branch may get new commits, and each one is announced with
  what it changes.
- Never run `cleanup` against the real old store before the values were
  verified in the running v2 gear of that same environment. In the rehearsal,
  run `cleanup` only when the old store is a copy.
- Never point the new store at the old store's location (same mount and
  prefix, same table, same bucket). Use a scratch location for the rehearsal.
- Never `migrate` a live database without a snapshot taken after the v1 server
  stopped.
- Never put a secret value, a token, a key or a connection string with a
  password into a log you keep, a report, a ticket or a chat.
- Do not change the tool's phases, progress tables or SQL to get past an error.
  Stop and report it.

## 0. What to take

**Source.** `https://github.com/constructorfabric/gears-rust`, branch
`credstore-v2-migration`, at the commit we named:

```bash
git clone https://github.com/constructorfabric/gears-rust.git
cd gears-rust
git checkout <SHA>
```

**What the branch builds** (the final names, see
[rollout-plan.md](rollout-plan.md)):

- `cf-gears-credstore` 0.10.0: the v2 gear. Not the 0.9.0 on crates.io, which
  is the last v1.
- `cf-gears-credstore-sdk` 0.3.0: the client API and the plugin contract
  `CredStorePluginClientV2`, with the conformance suite (feature
  `conformance`).
- `cf-gears-vault-credstore-plugin` 0.1.0: the Vault / OpenBao store.
- `cf-gears-static-credstore-plugin` 0.3.0: in-memory, development only.
- The tool: the engine `cf-gears-credstore-value-migration`
  (`gears/credstore/credstore-value-migration`) and the front
  `credstore-value-migration-v1` (`gears/credstore/credstore-value-migration-v1`,
  its own Cargo workspace). Neither is published.

The old side stays on crates.io: the installation's v1 plugin keeps compiling
against `cf-gears-credstore-sdk` 0.2.x.

**Tools on the machine that builds and rehearses:**

- Rust through `rustup`; the repository pins the toolchain in
  `rust-toolchain.toml` (1.98.1), so `cargo` installs it on first use.
- Docker, for the rehearsal tests of the tool (PostgreSQL and Vault
  containers).
- `git`, `curl`, `jq`, `psql`/`pg_dump`/`pg_restore` (or the tools of the
  installation's database), `sha256sum` (on macOS `shasum -a 256`).
- Network access to the database and the stores of the development
  environment, from the host that will run the operator binary.

## 1. Build and test the branch as it is

Before any code of the installation is involved, prove the toolchain and Docker
on the branch itself. From the root of the checkout:

```bash
cargo test -p cf-gears-credstore-sdk --all-features
cargo test -p cf-gears-vault-credstore-plugin
cargo test -p cf-gears-credstore-value-migration --all-features
CREDSTORE_MIGRATION_REQUIRE_DOCKER=1 \
  cargo test -p cf-gears-credstore-value-migration --all-features -- --ignored

cargo test --manifest-path gears/credstore/credstore-value-migration-v1/Cargo.toml
CREDSTORE_MIGRATION_REQUIRE_DOCKER=1 \
  cargo test --manifest-path gears/credstore/credstore-value-migration-v1/Cargo.toml -- --ignored
```

Every command must pass. The last one is the tool's own end-to-end rehearsal:
an old store in Vault written through a reference v1 plugin, credential rows with
real fingerprints in PostgreSQL, `migrate` into the real Vault plugin, every
credential read back, then `cleanup`. `CREDSTORE_MIGRATION_REQUIRE_DOCKER=1`
turns a missing Docker into a failure instead of a skip.

If a test fails here, stop and report it with the command and its output: the
problem is on our side or in the machine, not in the installation's code.

## 2. Take stock of the installation

Write these down; the report needs them.

1. **The old plugin's SDK line.** In the workspace that builds the old plugin:
   `cargo tree -i cf-gears-credstore-sdk` and `cargo tree -i cf-gears-toolkit-security`.
   The front of the tool is set to the last v1 line: `cf-gears-credstore-sdk`
   0.2.27 with `cf-gears-toolkit-security` 0.16. The operator binary needs the
   old plugin, the old SDK and the front on one line (step 5).
2. **The new store.** Choice A (the installation's plugin ported to the v2
   contract) or B (Vault / OpenBao through `cf-gears-vault-credstore-plugin`).
   See [agent-brief.md](agent-brief.md), step 1.
3. **The installation's own secret types**: every type registered under
   `gts.cf.core.credstore.secret.v1~` besides the ten built-in ones. Each needs
   a line in the `--type-map` file and a registration under
   `gts.cf.core.credstore.credential.v1~` (runbook, "Type ids of the rows").
4. **The grants** on `gts.cf.core.credstore.secret.v1~` (`read`, `write`,
   `delete`) and who holds them. v2 needs new ones on
   `gts.cf.core.credstore.credential.v1~` with six actions
   ([agent-brief.md](agent-brief.md), step 5).
5. **The consumers** the installation uses: OAGW routes with `cred://`
   references, settings-service secrets, the Keycloak IdP plugin of account
   management, github-mirror, model-registry, and its own services that call
   the CredStore client.
6. **How the database is reached.** The tool holds a PostgreSQL session
   advisory lock: a direct connection or a pooler in session mode, never
   PgBouncer in transaction mode.
7. **How the database and the old store are backed up and restored**, and how
   long a restore takes. The rehearsal needs a copy of both, the rollback needs
   the snapshots.

## 3. Make the installation's workspace build against the branch

Every `cf-gears-*` crate of one build must come from one source: a v2 gear from
the branch next to a toolkit from crates.io gives two copies of the toolkit, and
the gear never registers. Keep the version requirements as they will be after
the release, and redirect them to the branch commit with `[patch.crates-io]` in
the root `Cargo.toml` of the workspace that builds the server (and the operator
binary, if it lives there):

```toml
[workspace.dependencies]
cf-gears-credstore = "0.10"
cf-gears-credstore-sdk = "0.3"
cf-gears-vault-credstore-plugin = "0.1"   # choice B only

[patch.crates-io]
cf-gears-credstore = { git = "https://github.com/constructorfabric/gears-rust", rev = "<SHA>" }
cf-gears-credstore-sdk = { git = "https://github.com/constructorfabric/gears-rust", rev = "<SHA>" }
cf-gears-vault-credstore-plugin = { git = "https://github.com/constructorfabric/gears-rust", rev = "<SHA>" }
cf-gears-toolkit = { git = "https://github.com/constructorfabric/gears-rust", rev = "<SHA>" }
# ... one line for every other cf-gears-* crate the build uses, same rev
```

Write the URL and the `rev` exactly the same way in every patch line and every
git dependency (the operator binary's too): Cargo treats `.../gears-rust` and
`.../gears-rust.git` as two sources, and the crates of two sources never unify.

The list of `cf-gears-*` crates the build uses:

```bash
cargo metadata --format-version 1 | jq -r '.packages[].name' | grep '^cf-gears-' | sort -u
```

The other `cf-gears-*` requirements of the workspace must be satisfied by the
versions on the branch (its root `Cargo.toml`, `[workspace.dependencies]`); the
branch follows the latest platform release, so a workspace on that release needs
no change there. After `cargo update`:

```bash
cargo tree -d | grep cf-gears-
```

The only duplicates allowed are `cf-gears-credstore-sdk` (0.2 for the old plugin
next to 0.3) and what the old SDK line drags in when it is not the last one
(step 5). Any other duplicate means a missing patch line.

The patch block is temporary: after the release it is deleted and the same
requirements resolve from crates.io (rollout plan, stage 3).

## 4. The new store

**Choice A, the installation's plugin on the v2 contract.** Implement it as
[agent-brief.md](agent-brief.md), step 2 says, then prove it with the
conformance suite of the SDK:

```toml
[dev-dependencies]
cf-gears-credstore-sdk = { version = "0.3", features = ["conformance"] }
tokio = { version = "1", features = ["rt", "macros"] }
```

```rust
use credstore_sdk::credstore_plugin_conformance;

credstore_plugin_conformance!(build_the_plugin_for_tests().await);
```

`cargo test -p <plugin crate>` must pass every generated test. The SDK README
("Plugin conformance suite") shows how to keep a suite that needs Docker out of
a default run. Keep the v1 implementation of the plugin compiling: the operator
binary is its last user.

**Choice B, Vault / OpenBao.** Nothing to implement. Prepare a KV v2 mount with
`delete_version_after = 0s` and `cas_required = false`, a token with the policy
of the plugin's README, and a `path_prefix` that the old store does not use
(runbook, Prerequisite 1).

## 5. The operator binary

A small crate of the installation's, outside the server. It constructs the old
plugin and the new store directly, with the deployment's own configuration, and
hands both to the front of the tool. Start from
`gears/credstore/credstore-value-migration-v1/examples/migrate.rs` and the
README of the front ("The operator's binary").

```toml
[package]
name = "credstore-migrate"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
credstore-value-migration-v1 = { git = "https://github.com/constructorfabric/gears-rust", rev = "<SHA>" }
# The new store's contract (patched to the branch, step 3).
credstore-sdk = { package = "cf-gears-credstore-sdk", version = "0.3" }
# The old contract, on the line the front is set to.
credstore-sdk-v02 = { package = "cf-gears-credstore-sdk", version = "=0.2.27" }
toolkit-security-v02 = { package = "cf-gears-toolkit-security", version = "0.16" }
# The installation's old v1 plugin, and the new store:
# choice A: the installation's v2 plugin; choice B:
vault-credstore-plugin = { package = "cf-gears-vault-credstore-plugin", version = "0.1" }
anyhow = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

```rust
use std::process::ExitCode;
use std::sync::Arc;

use credstore_sdk::CredStorePluginClientV2;
use credstore_sdk_v02::CredStorePluginClientV1;

async fn old_store() -> anyhow::Result<Arc<dyn CredStorePluginClientV1>> {
    // The installation's v1 plugin, built with the deployment's own configuration
    // (endpoint, credentials, encryption key), without the ClientHub and without a gear.
    anyhow::bail!("construct the old plugin here")
}

fn new_store() -> anyhow::Result<Arc<dyn CredStorePluginClientV2>> {
    // Choice A: the installation's v2 plugin, built the same way.
    // Choice B: `vault_credstore_plugin::client_from_config(&cfg)`, with the SAME
    // `address`, `mount`, `path_prefix` and `namespace` the v2 server will use, and the
    // token read from the environment (`client_from_config` does not expand `${VAR}`).
    anyhow::bail!("construct the new store here")
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let old = old_store().await?;
    let new = new_store()?;
    credstore_value_migration_v1::run(old, new).await
}
```

**One line for the old side.** The front is set to `cf-gears-credstore-sdk`
0.2.27 and `cf-gears-toolkit-security` 0.16. If the old plugin builds on
another 0.2 release, either move the old plugin to 0.2.27 (the front builds
unchanged against 0.2.17 and 0.2.27), or check out the branch, set the two
dependencies `credstore-sdk-v02` and `toolkit-security-v02` in
`gears/credstore/credstore-value-migration-v1/Cargo.toml` to the old plugin's
line and depend on the front by `path`. The pairs of the recent releases:

- SDK 0.2.15 to 0.2.17: toolkit-security 0.11;
- SDK 0.2.18 to 0.2.21: toolkit-security 0.12;
- SDK 0.2.22 and 0.2.23: toolkit-security 0.13;
- SDK 0.2.24: toolkit-security 0.14;
- SDK 0.2.25 and 0.2.26: toolkit-security 0.15;
- SDK 0.2.27: toolkit-security 0.16.

A compile error of the kind "expected `SecurityContext`, found
`SecurityContext`" in the front means the lines differ.

Build and look at it. The command line is parsed inside `run`, after both
stores are constructed, so even `--help` needs the constructors to succeed: give
them their environment. The Vault store's `client_from_config` sends nothing to
Vault, so placeholder values are enough for the help:

```bash
cargo build --release -p credstore-migrate
export VAULT_ADDR=http://127.0.0.1:8200 VAULT_TOKEN=placeholder   # choice B, help only
./target/release/credstore-migrate --help
./target/release/credstore-migrate migrate --help
./target/release/credstore-migrate cleanup --help
```

The database is given by `--database-url` or by
`CREDSTORE_MIGRATION_DATABASE_URL` (prefer the variable: the URL carries a
password). Exit codes: `0` done, `1` aborted (the reason is on stderr; fix it
and run the same command again, it resumes), `2` a decision is needed (read the
report).

## 6. Rehearsal on a copy

The rehearsal is the only dry run the tool has. Do it until it is boring.

**Prepare.**

1. While the development environment still runs v1, take the "before" hashes
   of a sample of credentials (below). Pick, per tenant you can act as: a
   tenant record, a private record (as its owner), a shared record, a value
   read through inheritance in a child tenant, and one record of every own
   secret type.
2. Copy the development database of the credstore gear into a scratch
   database (`pg_dump -Fc` and `pg_restore` into a new database, or the
   installation's own way).
3. Old store: a copy if the backend allows it. If not, the rehearsal reads the
   real old store (`migrate` only reads it), and `cleanup` is **not** run in
   the rehearsal.
4. New store: a scratch location (choice B: a separate `path_prefix` or mount),
   empty.
5. Write the type map file, one `<old gts id> = <new gts id>` per own type.
6. Issue the v2 grants in the policy store the rehearsal server will use.

**Migrate.**

```bash
export CREDSTORE_MIGRATION_DATABASE_URL='postgres://...the scratch copy...'
./credstore-migrate migrate --type-map types.map; echo "exit $?"
```

Repeat until it exits `0`, writing down every exit code in order. At exit `2`,
read the list. Rows of an unknown type: add the type to the file and run again.
Rows without a value (`missing`, `fp_mismatch`, `unknown_fence_key`): understand
each one, then decide; `--accept-losses` is persisted and is a real decision on
the real environment, so rehearse it the way you mean to run it.

**Check the database** (the scratch copy):

```sql
-- the phase must be 'done'
SELECT phase, accept_losses, discard_values FROM credstore_value_migration;

-- every row that did not get its value, with the reason (expected: only what the report listed)
SELECT state, tenant_id, reference, error FROM credstore_value_migration_rows
WHERE state NOT IN ('copied', 'unverified_copied');

-- rows copied without a fingerprint to check them against: look at each one
SELECT tenant_id, reference FROM credstore_value_migration_rows WHERE state = 'unverified_copied';

-- the type ids now in use: only v2 ids, plus the types you chose to leave unmapped
SELECT DISTINCT secret_type_uuid FROM credstore_secrets;

-- must return nothing: a row without a value that would inherit an ancestor's value
SELECT id FROM credstore_secrets WHERE value_version IS NULL AND fallback = 1 LIMIT 1;
```

**Start v2 on the copy.** Start the installation's server built in step 3 with
the `credstore` gear on the scratch database and the new store's plugin on the
scratch location: the same plugin section and `vendor` the real configuration
will have, only the location differs. The server must start; if it refuses with
an error about `m0002`, `migrate` has not finished. A
`static-credstore-plugin.config.secrets` block left in the configuration stops
the start too (runbook, Prerequisite 4).

**Check through the API.** With the gateway's base URL in `BASE` (including its
prefix, for example `https://host/cf`) and a token per tenant you act as:

```bash
# list: one reduced record per reference, never a secret
curl -s -H "Authorization: Bearer $TOKEN" "$BASE/credstore/v1/credentials?limit=200" | jq .

# one record, then its value
curl -si -H "Authorization: Bearer $TOKEN" "$BASE/credstore/v1/credentials/<ref>"
curl -s  -H "Authorization: Bearer $TOKEN" "$BASE/credstore/v1/credentials/<ref>?\$select=secret" | jq -j .secret | sha256sum
```

Then write through v2 once, on a record created for the test: create it
(`PUT` with `If-None-Match: *`), rotate it (`PATCH` with
`Content-Type: application/merge-patch+json`, `If-Match` set to the `ETag` of
the read) and read it back, then delete it (`DELETE` with `If-Match: *`). The
gear's [QUICKSTART](../../QUICKSTART.md) has each request.

**Compare the values.** The same script takes the "before" hashes from v1 and
the "after" hashes from v2; it keeps only hashes, never a value. Each line of
`sample.tsv` names the environment variable that holds the token to use, and
the reference: `TOKEN_TENANT_A partner-openai-key`.

```bash
#!/usr/bin/env bash
# usage: hashes.sh v1|v2 < sample.tsv > hashes-<v1|v2>.txt ; needs BASE and the token variables
set -uo pipefail
mode=$1
while read -r var ref; do
  if [ "$mode" = v1 ]; then
    url="$BASE/credstore/v1/secrets/$ref"; field=.value
  else
    url="$BASE/credstore/v1/credentials/$ref?\$select=secret"; field=.secret
  fi
  if h=$(curl -sf -H "Authorization: Bearer ${!var}" "$url" | jq -je "$field" | sha256sum); then
    echo "$var $ref ${h%% *}"
  else
    echo "$var $ref unreadable"
  fi
done
```

Run `hashes.sh v1` against the development environment while it still runs v1,
`hashes.sh v2` against the rehearsal server, and `diff` the two files. Every
line must match, except the references the tool's report listed as left without
a value.

**Check the consumers** that the installation uses, against the rehearsal
server: an OAGW route whose upstream authenticates with a `cred://` reference,
a settings-service value kept as a secret, a Keycloak IdP operation of account
management, a github-mirror sync, the installation's own callers. Each must
work without a change of its configuration.

**Rehearse the rollback.** Stop the v2 server, restore the scratch database
from the dump of step 2, start the v1 server on it, run `hashes.sh v1` against
it and compare with the "before" file. This is the rollback of the real run.

**Rehearse `cleanup`, only with a copy of the old store.**

```bash
./credstore-migrate cleanup --dry-run; echo "exit $?"
./credstore-migrate cleanup; echo "exit $?"
./credstore-migrate cleanup --include-fence-key --drop-state; echo "exit $?"
```

Write down how long `migrate` took and the size of the data: it sizes the
downtime window of the real run.

## 7. The development environment

Follow the runbook, "The migration (downtime)", with the binary and the type
map file of the rehearsal; only the database URL and the store locations change
to the real ones.

1. Before the window: the "before" hashes (step 6), the v2 grants, the own
   types registered, the server build and its configuration ready, the v1 build
   kept for the rollback.
2. Stop the v1 server. Snapshot the database and the old store.
3. `migrate` until it exits `0`. Every exit code goes into the report.
4. The database checks of step 6.
5. Start the v2 server. The API checks, the hash comparison and the consumer
   checks of step 6.
6. If anything is wrong and cannot be fixed at once: roll back (the runbook,
   "Rollback"), and report.
7. Leave the environment on v2 in normal use for some days. Run `cleanup`
   only then (the runbook, "After the migration"); it is the point of no return
   for the old store.

## 8. The report

Send it to us after the rehearsal and again after the development run. No
secret value, token, key or password in it.

- The commit of the branch that was used, the old plugin's SDK line, choice A
  or B.
- Step 1: the commands and that they passed (or the failing output).
- Choice A: the conformance run of the v2 plugin.
- Every `migrate` and `cleanup` run: the command line, the exit code, the
  tool's final report (row counts per state, remapped types, the decisions
  taken at exit `2`). The stderr of every exit `1`.
- The results of the SQL checks.
- What was verified after v2 started and how: the API checks, the result of the
  hash comparison (the number of matching lines and every line that differs),
  each consumer.
- The rollback rehearsal and its result.
- How long `migrate` took, and the number of credential rows.
- Everything in the contract, the tool, the runbook or these briefs that did not
  match the installation, and what was done about it.

## Troubleshooting

- **The front does not compile, two `SecurityContext` types.** The old plugin
  and the front are on different 0.2 lines: step 5.
- **`cargo tree -d` lists two copies of a `cf-gears-*` crate**, or the v2 gear
  is missing from the running server. A `[patch.crates-io]` line is missing:
  step 3.
- **`migrate` exits `1` at once saying another run holds the lock.** Another
  `migrate` runs on the same database, or the connection goes through a pooler
  in transaction mode.
- **`migrate` exits `1` naming a credential row that appeared after the
  snapshot.** Something wrote to the database during the run: the v1 server was
  not stopped. Restore the snapshot and start over.
- **The v2 server refuses to start, naming the tool.** The `m0002` guard: the
  database still holds v1 values the tool has not moved. Run `migrate`.
- **Every v2 call answers 403 or 404.** The v2 grants are missing (step 2,
  item 4).
- **Records of one type answer 404 while others work.** The type was not
  remapped (it is not in the type map, or it is not registered under the v2
  base type).
- **A read answers 500.** The store cannot return the version the row points
  at: the server's store configuration differs from the binary's (address,
  mount, prefix, namespace, key).
- **Local tests built with the FIPS feature fail with `FipsUnavailable`.** The
  operating system is not on the FIPS module's validated list. Only for a local
  run, `CF_GEARS_FIPS_OE_OVERRIDE=1` lifts the check; never set it on a server.
