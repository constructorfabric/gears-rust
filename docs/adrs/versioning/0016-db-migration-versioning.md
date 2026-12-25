---
description: "For Gears: how database migrations affect crate versions, upgrades and backports."
status: proposed
date: 2026-12-15
---

# Version a crate by whether its database upgrade is drop-in


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Migration classes](#migration-classes)
  - [Version bump per class](#version-bump-per-class)
  - [Expand, then contract](#expand-then-contract)
  - [Heavy migrations](#heavy-migrations)
  - [Shipped migrations are immutable](#shipped-migrations-are-immutable)
  - [Backports and LTS lines](#backports-and-lts-lines)
  - [Rules per gear level and version form](#rules-per-gear-level-and-version-form)
  - [Release notes](#release-notes)
  - [ToolKit changes](#toolkit-changes)
  - [Industry practice](#industry-practice)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Any migration bumps at least the minor; the class decides minor or major](#a-any-migration-bumps-at-least-the-minor-the-class-decides-minor-or-major)
  - [B. Classify by compatibility only; compatible migrations may ship in a patch](#b-classify-by-compatibility-only-compatible-migrations-may-ship-in-a-patch)
  - [C. Any migration is a breaking bump](#c-any-migration-is-a-breaking-bump)
  - [D. Migrations never affect the version](#d-migrations-never-affect-the-version)
  - [E. A separate schema version per gear](#e-a-separate-schema-version-per-gear)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-db-migration-versioning`

## Context and Problem Statement

A crate that owns persistent data ships SeaORM migrations through `DatabaseCapability::migrations()`. This is usually the gear implementation crate or a storage plugin. At start-up the runtime applies the pending ones with a privileged connection and records each name in a per-gear history table, `toolkit_migrations__<prefix>__<hash8>` ([database patterns](../../toolkit_unified_system/11_database_patterns.md#database-migrations)).

The other ADRs version a crate by the contract it exposes to Rust callers ([ADR 0006](0006-gear-sdk-plugin-compatibility.md)), by API levels ([ADR 0007](0007-api-maturity-levels.md)) and by GTS identifiers ([ADR 0013](0013-gts-maturity.md)). None of them covers the database. Cargo cannot see a schema, so a crate can publish a patch release whose migration stops the previous release from running on the same database, or locks a large table for hours. That matters during a rolling deploy, when old and new replicas share one database, and when an operator rolls back.

The current runner (`libs/toolkit-db/src/migration_runner.rs`) behaves as follows:

- It sorts migrations by name and applies those whose name is not yet in the history.
- It applies only `up()`, inside a best-effort transaction. `down()` is never run ([R11](../../toolkit_unified_system/14_db_behavior_testing.md#r11-down-says-what-it-does)).
- It does not notice a recorded migration that the running binary does not know. An older binary therefore starts on a newer schema without any warning.
- It takes no lock. Replicas that start together can both try to apply the same migration.
- It records names, not content. An edited migration that was already applied goes unnoticed.

When does a migration change a crate's version, and how do upgrades, rollbacks and backports stay safe?

## Decision Drivers

- Any patch release must be safe to take without a schema change.
- An operator must be able to tell from the version and release notes whether an upgrade is drop-in and whether it can be rolled back.
- Old and new replicas must be able to run together during a rolling deploy of a compatible release.
- An additive migration must not force consumers onto a breaking version.
- A migration that may take a long time on a large data volume, needs a manual step, or needs a prerequisite must be named as such in the release notes before anyone upgrades.
- A published migration must mean the same thing on every database that applied it.
- Backports to LTS lines ([ADR 0014](0014-release-line-support.md), [ADR 0015](0015-branching-backports.md)) must not make migration histories diverge.

## Considered Options

* **A. Any migration bumps at least the minor; the class decides minor or major**
* **B. Classify by compatibility only; compatible migrations may ship in a patch**
* **C. Any migration is a breaking bump**
* **D. Migrations never affect the version**
* **E. A separate schema version per gear**

## Decision Outcome

Chosen option: "A. Any migration bumps at least the minor; the class decides minor or major", because operators need two facts before an upgrade: whether it is drop-in, and whether it can be rolled back. A patch then always answers both with yes. The schema is the crate's contract with the deployments that run it. Version it in the crate that owns the migrations. An SDK crate without migrations is never bumped for a schema change, and a schema change never implies an API or GTS change.

### Migration classes

A migration is **drop-in** when the previous release of the crate still works on the migrated schema, still reads everything the new release writes, and the upgrade runs quickly at start-up with no manual step and no prerequisite.

| Class | Test | Examples | Rollback |
|---|---|---|---|
| **None** | no migration | | yes |
| **Light** | drop-in | new table; new nullable column or column with a default; new non-unique index on a small table | yes |
| **Heavy** | the previous release still works, but the upgrade may take a long time on a large data volume, needs a manual step, or needs a prerequisite | see [Heavy migrations](#heavy-migrations) | yes |
| **Contract** | the previous release no longer works | drop or rename a table or column; `NOT NULL` or a new unique constraint on existing data; type change; changing what a stored value means | no |

Light and Heavy are both compatible. Contract is not.

A data backfill is compatible when the previous release can read both the old and the new form, and Contract otherwise. The same applies to what the new release writes at run time. A new enum value or a new stored format is Contract unless the previous release reads it. An irreversible migration is always Contract, and its `down()` returns an explicit error (R11).

`ADD CONSTRAINT .. NOT VALID` on PostgreSQL is not compatible by default. It skips existing rows, but it checks every new insert and update, so the previous release fails when it writes a row that violates the constraint. It is compatible only when the previous release already respects the constraint.

### Version bump per class

If the changed code adds any migration, the release bumps at least the minor version. In `0.0.z`, where every release is its own line, it takes the next snapshot. A patch of a `0.y.z` or `x.y.z` crate never includes a migration. The version ranges are those recommended in [ADR 0005](0005-maturity-version-constraints.md).

| Class | `0.0.z` | `0.y.z` | `x.y.z` |
|---|---|---|---|
| None | by the code change | by the code change | by the code change |
| Light | next snapshot, `0.0.2 → 0.0.3` | next minor, `0.1.2 → 0.2.0` | minor, `1.2.3 → 1.3.0` |
| Heavy | next snapshot | next minor, plus the [impact in the release notes](#heavy-migrations) | minor, plus the impact in the release notes |
| Contract | next snapshot; a fresh database may be required | next minor, plus an [upgrade floor](#expand-then-contract) | major, `1.2.3 → 2.0.0`, plus an upgrade floor |

The table sets the version bump for every gear. The upgrade floor applies only where there is an upgrade promise: a Sandbox gear states "requires a fresh database" instead ([Rules per gear level and version form](#rules-per-gear-level-and-version-form)).

- **`0.y.z`.** Every migration takes the next minor. Cargo has only two meaningful numbers below `1.0.0`, so a compatible migration cannot be told apart from a breaking one by the version. The `Schema:` line in the release notes tells them apart. The minor bump keeps patch versions free of migrations for every crate, and the manifest edit makes a schema change a deliberate step for the application that depends on the crate.
- **Heavy is a minor, not a major.** The code stays compatible and rollback stays safe, so Cargo needs no major. The `Schema: heavy` line in the release notes, not the version, says what makes the upgrade slow or what it needs. A major per heavy migration would also force unplanned majors, because a heavy change often cannot wait.
- **Contract is breaking** for operators even when the Rust API is unchanged. Grouping contract migrations into a planned major is recommended ([ADR 0004](0004-crate-versions.md#grouping-breaking-changes-into-a-planned-major)).
- **Who sets the bump.** release-plz cannot see a migration. `cargo gears` raises the proposed bump to the minimum this table requires when the release adds a migration, and never lowers it ([planned work](../../../guidelines/VERSIONING.md#42-cargo-gears)). A Contract change also carries the breaking-change marker that release-plz reads: `!` after the commit type, or a `BREAKING CHANGE: Schema: contract` footer.

### Expand, then contract

A Contract change is split across three releases. [TRADEOFFS](../../arch/database/TRADEOFFS.md#migrations-on-populated-tables) describes the database side.

```text
1.3.0  Expand    add new_col (nullable), write both columns, read new_col with fallback, backfill
1.3.x            old and new replicas run together; rollback to 1.2.x is safe
1.4.0  Stop use  no schema change: read and write only new_col, never touch old_col
1.4.x            1.3.x and 1.4.x replicas run together; rollback to 1.3.x is safe
2.0.0  Contract  drop old_col, tighten new_col to NOT NULL
                 "upgrade from >= 1.4.0, with no 1.3.x replica still running"

0.y.z: the same steps as 0.3.0, 0.4.0 and 0.5.0.
```

- The runner applies a migration when the first new replica starts, while old replicas may still be serving. A Contract release must therefore never be the one that stops using the old shape. Dropping `old_col` in the same release that stops writing it breaks every old replica that is still running during the rollout.
- The Contract release names its **upgrade floor**: the oldest release an operator may upgrade from, which is the release that stopped using the old shape. Skipping the floor is not supported, and every replica must run the floor release or later before the Contract release starts.
- Publish the floor in the release notes and as a note on the line in the [support table](0014-release-line-support.md).
- The Contract migration checks its own precondition, for example that no row still lacks `new_col`. It fails with a message that names the floor, instead of corrupting data.
- The Contract step is never urgent. It can wait for the next planned major.
- The split is required only where there is an upgrade promise: an Incubating or Graduated gear whose crate is at `0.1.0` or later. For a Sandbox gear at any crate version, and for any `0.0.z` crate, it is optional ([Rules per gear level and version form](#rules-per-gear-level-and-version-form)).

### Heavy migrations

A migration is heavy when any of these holds:

- it rebuilds, copies or locks a table whose size grows with customer data, for example most column type changes on PostgreSQL, or a MySQL `ALTER` that cannot use `ALGORITHM=INSTANT` or `ALGORITHM=INPLACE, LOCK=NONE`;
- it creates an index on such a table. `CREATE INDEX CONCURRENTLY` cannot run through the runner, which wraps `up()` in a transaction, so a plain `CREATE INDEX` blocks writes ([TRADEOFFS](../../arch/database/TRADEOFFS.md#migrations-on-populated-tables));
- it needs an online schema-change tool (`pt-online-schema-change`, `gh-ost`) or any other manual step;
- it runs a long backfill instead of a batched background task;
- it needs a prerequisite in the environment: a new database extension, a minimum database version, or a privilege the runner's connection does not have.

Rules:

- Do not run a long backfill inside `up()`, because `up()` blocks start-up and runs in one transaction. Use a background task (`WithLifecycle`, see [lifecycle](../../toolkit_unified_system/08_lifecycle_stateful_tasks.md)) that copies data in batches. Tighten constraints in a later Contract release.
- State in the release notes why the migration is heavy: how long it may take on a large data volume, which manual step it needs, or which prerequisite it needs. Those who run the upgrade can then plan it.

### Shipped migrations are immutable

- A shipped migration is never edited, renamed or deleted. [R9](../../toolkit_unified_system/14_db_behavior_testing.md#r9-a-shipped-migrations-up-is-never-edited) states the rule. Fix a mistake with a new migration.
- A migration is shipped once it is in a published release. For a crate with `publish = false` there is no published release, so a migration is shipped once it is merged to `main`.
- Exception: a Sandbox gear at any crate version, and any `0.0.z` crate, promises no upgrade path, so it may squash or reset its migrations between releases. Its release notes then say "requires a fresh database".
- Names keep the existing `mYYYYMMDD_NNNNNN_<description>` form, so the runner's order by name stays chronological.
- A migration must not depend on a later migration being present.

### Backports and LTS lines

- A backport never includes a migration, because a maintenance line publishes patch versions only. A fix that needs a migration ships on a newer line.
- An LTS line's commitment ([ADR 0014](0014-release-line-support.md)) covers its schema. The schema of a line is fixed by its first release.

### Rules per gear level and version form

Two things are decided separately:

- **The version bump follows the crate version**, because Cargo reads it. The [bump table](#version-bump-per-class) applies to every gear at every level.
- **The upgrade promise follows the gear's project level** ([ADR 0001](0001-project-maturity-levels.md)), because it is made to the operators who run a database, and the level says who they are. A Sandbox gear is run only by its developing team or its vendor, so an upgrade path protects nobody.

The promise cannot follow the version. Most existing gears were published at `0.1.0` or later before this policy, and a version does not go back to `0.0.z` ([ADR 0004](0004-crate-versions.md)). An exploratory gear at `0.4.x` would then owe three releases and an upgrade floor for every dropped column.

| Gear level and crate version | Migration rule |
|---|---|
| **Sandbox** gear at any crate version, and any `0.0.z` crate | No upgrade promise. Migrations may be squashed or reset between releases. The three-release split and the upgrade floor are optional. Say so in the release notes ("requires a fresh database"). |
| **Incubating** or **Graduated** gear, `0.y.z` or `x.y.z` | Forward-only, never squash. Contract changes follow expand, stop using, then contract, with a documented floor. |

- **ToolKit libraries** (`libs/**`) have no `gear.gdl`. Their level follows their crate version ([ADR 0002](0002-maturity-names.md)), so a library with migrations is exempt only in `0.0.z`.
- **Promotion from Sandbox to Incubating freezes the migrations.** The owner may squash or reset them before the promotion pull request. From the first release after it, a shipped migration is immutable.
- **A published Sandbox crate at `0.1.0` or later** says in its README that it has no database upgrade path, because its version does not say so.

A Graduated gear also runs a CI job that applies the previous release's tests to the schema migrated by the candidate.

### Release notes

Every release of a crate with migrations adds one line to its changelog entry:

```text
Schema: none | light | heavy (impact: ...; requires: ...) | contract (no rollback; upgrade from >= X.Y.Z)
```

### ToolKit changes

The runner needs three additions, in order of value.

1. **Compatibility guard.** Record the class of each migration in the history table with a new `class` column (`light`, `heavy` or `contract`). A migration declares its class with a `MigrationClass` trait next to `MigrationTrait`, and the default is `contract`. At start-up the runner looks for history entries that the binary does not know:
   - unknown Light or Heavy entries: log a warning and start, because a rolling deploy or a rollback of a compatible release is in progress;
   - unknown Contract entries: refuse to start, naming the migration and the floor.

   Only binaries built after this change perform the check. A history entry recorded before this change has no class. The guard treats it as Contract.
2. **Migration lock.** Replicas of one gear start at the same time during a rolling deploy. The runner takes a per-gear lock before it reads the history and holds it until the last pending migration is recorded, so that one replica migrates and the others wait and then skip. `toolkit-db` already provides advisory locks (`advisory_locks`) for PostgreSQL, MySQL and SQLite. Today `run_migrations_for_gear` takes no lock, so two replicas can both try to apply the same migration and one fails at start-up.
3. **Immutability check.** `cargo gears` compares the migration sources of each crate with its baseline (the latest published tag, or `main` for `publish = false` crates) and fails if a shipped migration was changed, renamed or deleted. Sandbox gears and `0.0.z` crates are exempt; the check reads the level from `gear.gdl`. A content checksum in the history table could add the same check at runtime later.

### Industry practice

Each rule above has precedent in widely deployed projects. The table lists what each project documents.

| Rule in this ADR | Projects that follow it | What they document |
|---|---|---|
| A patch never changes the schema | Gitea | `a.b.x` to `a.b.y` shares one database structure. A newer `a.b` upgrades the database and "can not be used for an old Gitea" ([upgrade guide](https://docs.gitea.com/installation/upgrade-from-gitea/#backup-for-downgrade)). |
| | Kubernetes | Patch releases take only security, regression and critical fixes, so that they stay "easy and safe to consume" ([cherry picks](https://github.com/kubernetes/community/blob/master/contributors/devel/sig-release/cherry-picks.md)). |
| | SPIRE | Upgrades and downgrades are expressed in minor versions. Server skew is supported within one minor, so an older server can run on a schema written by a server one minor newer ([upgrading](https://github.com/spiffe/spire/blob/main/doc/upgrading.md)). |
| Expand, then contract, in separate releases | GitLab | Every breaking schema change is split into expand, migrate and contract phases, and the phases "must be part of different milestones, to allow zero-downtime updates" ([multi-version compatibility](https://docs.gitlab.com/development/multi_version_compatibility/)). Removing or renaming a column follows the same split ([avoiding downtime](https://docs.gitlab.com/development/database/avoiding_downtime_in_migrations/)). |
| | Kubernetes | A compatible API change must allow a rollback to the previous server version without affecting objects that do not use the change ([API changes guide](https://github.com/kubernetes/community/blob/main/contributors/devel/sig-architecture/api_changes.md#on-compatibility)). A stored version is dropped only after every object has been rewritten ([storage version migration](https://kubernetes.io/blog/2026/08/31/kubernetes-v1-37-storage-version-migration-ga/)). |
| | Pattern references | Fowler's [Parallel Change](https://martinfowler.com/bliki/ParallelChange.html) (expand, migrate, contract), [Prisma's expand and contract guide](https://www.prisma.io/dataguide/types/relational/expand-and-contract-pattern), [Wellhausen's pattern paper](https://www.tim-wellhausen.de/papers/ExpandAndContract/ExpandAndContract.html) for persistent data. |
| Contract migrations run only after the code has stopped using the old shape | GitLab | Post-deployment migrations drop columns and tables only after the new version is deployed. Gears has no separate post-deployment step, because the runner migrates at start-up, so it reaches the same safety with a separate release that stops using the old shape ([post deployment migrations](https://docs.gitlab.com/development/database/post_deployment_migrations/)). |
| Upgrade floor for a Contract release | GitLab | Required upgrade stops. An operator must upgrade to each stop, and let background migrations finish, before moving on ([upgrade paths](https://docs.gitlab.com/update/upgrade_paths/#required-upgrade-stops)). |
| Destructive schema changes are not rollbackable; roll-forward only | Harbor | Schema changes come with minor releases. Rolling back means restoring a backup. "Harbor does not support downgrades", and `helm rollback` is unsupported because the schema cannot be downgraded ([roll back](https://goharbor.io/docs/main/administration/upgrade/roll-back-upgrade/), [Helm upgrade](https://goharbor.io/docs/main/administration/upgrade/helm-upgrade/)). |
| Shipped migrations are immutable; unknown history entries are detected | Flyway | Stores a checksum per applied migration. `validate` fails when a checksum changed, or when an applied version is no longer resolved locally. The docs advise rolling forward with a new migration ([validate](https://documentation.red-gate.com/flyway/reference/commands/validate), [versioned migrations](https://documentation.red-gate.com/flyway/flyway-concepts/migrations/versioned-migrations)). |
| | Gitea Enterprise | An older release refuses to start on a database that a newer release migrated ([upgrade](https://docs.gitea.com/enterprise/installation/upgrade/)). This matches the compatibility guard. |
| Long backfills run outside `up()` | GitLab | Batched background migrations copy data in batches after the schema step ([batched background migrations](https://docs.gitlab.com/development/database/batched_background_migrations/)). |

Where this ADR differs:

- **Granularity.** Gitea ties database compatibility to the `a.b` line, so every minor may break the schema. This ADR keeps compatible migrations in a minor and only Contract migrations in a major.
- **No downgrade path.** Harbor and Gitea offer none. This ADR keeps `down()` unused and lets compatible releases roll back by running the older binary on the migrated schema.
- **Heavy migrations.** GitLab moves long data changes into background migrations. This ADR asks for the same (batched background tasks) and requires the release notes to name what makes a migration heavy.
- **Checksums.** Flyway verifies content at runtime. This ADR starts with a check against the baseline and leaves the runtime checksum as a later option.
- **Versioning scheme.** None of these projects expresses the class as a Cargo-style bump. The mapping to `0.y` and `x.y.z` is specific to Gears.

### Consequences

- Any patch release can be taken without a schema change. A minor can be rolled back. A major with `Schema: contract` cannot.
- In `0.y.z` the version shows that a migration exists, not its class. The `Schema:` line shows the class.
- Schema-breaking changes cost three releases: expand, stop using the old shape, contract. This is the price of zero-downtime rolling deploys. Sandbox gears and `0.0.z` crates can skip it.
- A Sandbox gear published at `0.y.z` or `x.y.z` can require a fresh database in a minor or major release. The version does not show this; the `Schema:` line and the README do.
- SDK crates and API contracts are unaffected by internal schema changes, in line with [ADR 0006](0006-gear-sdk-plugin-compatibility.md).
- A gear on an LTS line cannot receive a fix that needs a migration. The fix ships on a newer line.
- `cargo gears` must implement the bump floor for migrations, the migration-in-patch check and the immutability check ([planned work](../../../guidelines/VERSIONING.md#42-cargo-gears)). Until then the class, the bump, the floor and the release-notes line are reviewed by hand.
- The ToolKit work above is needed before the guard and the lock are enforced.

### Confirmation

- Review: each PR that adds a migration states its class. A Contract PR carries the breaking-change marker and names the floor. A Heavy PR states the impact and any prerequisite.
- `cargo gears`: a release that adds a migration with a patch bump fails. A changed, renamed or deleted shipped migration fails.
- Runner tests: two concurrent runs against one empty database apply each migration once and both succeed. With an unknown Light entry in the history, start-up succeeds with a warning. With an unknown Contract entry, start-up fails and names the migration.
- For Graduated gears, a compatibility job runs the previous release's integration tests against a database migrated by the candidate. It fails if a migration declared compatible is in fact Contract.

## Pros and Cons of the Options

### A. Any migration bumps at least the minor; the class decides minor or major

* Good, because any patch can be taken without a schema change, and a check can enforce it from the file list alone.
* Good, because compatible migrations, which are the most common kind, never force a breaking release in `x.y.z`.
* Good, because the version tells whether a rollback is safe, and the release notes say which upgrades are heavy and why.
* Bad, because in `0.y.z` every migration takes a minor, which Cargo treats as breaking.
* Bad, because authors must classify every migration correctly, and a misclassified Contract migration breaks rollbacks.
* Bad, because the guard and the checks need ToolKit and `cargo gears` work.

### B. Classify by compatibility only; compatible migrations may ship in a patch

* Good, because it follows Cargo strictly: a compatible change goes in the compatible slot.
* Bad, because a patch may then change the schema, so an operator cannot take a patch without reading its notes.
* Bad, because heavy migrations look like any other compatible change.

### C. Any migration is a breaking bump

* Good, because the rule is trivial and cannot be misclassified.
* Bad, because every new table or index forces consumers onto a new Cargo line, even when nothing they use changed.
* Bad, because breaking versions become frequent and stop carrying a signal.

### D. Migrations never affect the version

* Good, because there is nothing to decide and nothing to build.
* Bad, because a patch release can contain a migration that breaks the previous release, which the operator only discovers during a rollback.
* Bad, because the rolling-deploy risk stays invisible.

### E. A separate schema version per gear

For example, `schema_version = 7` in `gear.gdl`, bumped with each migration.

* Good, because the schema state is visible independently of the crate version.
* Bad, because it is a second version number, with its own compatibility rules, next to the crate version.
* Bad, because the migration history table already records the exact schema state. A counter adds no information unless it encodes compatibility, and then it duplicates option A.

## More Information

External practice is summarized in [Industry practice](#industry-practice). Primary sources: [GitLab multi-version compatibility](https://docs.gitlab.com/development/multi_version_compatibility/) · [Kubernetes API changes: compatibility](https://github.com/kubernetes/community/blob/main/contributors/devel/sig-architecture/api_changes.md#on-compatibility) · [Kubernetes cherry picks](https://github.com/kubernetes/community/blob/master/contributors/devel/sig-release/cherry-picks.md) · [SPIRE upgrading](https://github.com/spiffe/spire/blob/main/doc/upgrading.md) · [Gitea upgrade and downgrade](https://docs.gitea.com/installation/upgrade-from-gitea/#backup-for-downgrade) · [Flyway validate](https://documentation.red-gate.com/flyway/reference/commands/validate) · [Fowler: Parallel Change](https://martinfowler.com/bliki/ParallelChange.html)

[Database patterns: migrations](../../toolkit_unified_system/11_database_patterns.md#database-migrations) · [Database tradeoffs: migrations on populated tables](../../arch/database/TRADEOFFS.md#migrations-on-populated-tables) · [R9: a shipped migration's up() is never edited](../../toolkit_unified_system/14_db_behavior_testing.md#r9-a-shipped-migrations-up-is-never-edited) · [R11: down() says what it does](../../toolkit_unified_system/14_db_behavior_testing.md#r11-down-says-what-it-does) · [Object namespacing ADR](../../arch/database/ADR/0001-cpt-cf-database-adr-object-namespacing.md) · [Release process](../../web-docs/contribute/release-process.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [crate versions](0004-crate-versions.md), [maturity version constraints](0005-maturity-version-constraints.md), [gear sdk plugin compatibility](0006-gear-sdk-plugin-compatibility.md), [release line support](0014-release-line-support.md), [branching backports](0015-branching-backports.md).
