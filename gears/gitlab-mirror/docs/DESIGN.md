---
description: "Technical design of the gitlab-mirror gear: how it reads GitLab in batches, detects changes, identifies items, stores them per tenant and connection, and serves them in GitLab's format."
---

# Technical Design — GitLab Mirror

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-design-gitlab-mirror`

<!-- toc -->

- [1. Architecture Overview](#1-architecture-overview)
  - [1.1 Architectural Vision](#11-architectural-vision)
  - [1.2 Architecture Drivers](#12-architecture-drivers)
  - [1.3 Architecture Layers](#13-architecture-layers)
- [2. Principles & Constraints](#2-principles--constraints)
  - [2.1 Design Principles](#21-design-principles)
  - [2.2 Constraints](#22-constraints)
- [3. Technical Architecture](#3-technical-architecture)
  - [3.1 Domain Model](#31-domain-model)
  - [3.2 Component Model](#32-component-model)
  - [3.3 API Contracts](#33-api-contracts)
  - [3.4 Internal Dependencies](#34-internal-dependencies)
  - [3.5 External Dependencies](#35-external-dependencies)
  - [3.6 Interactions & Sequences](#36-interactions--sequences)
  - [3.7 Database schemas & tables](#37-database-schemas--tables)
  - [3.8 Core Algorithms](#38-core-algorithms)
- [4. Additional context](#4-additional-context)
  - [Sync Phases](#sync-phases)
  - [Priority Tiers](#priority-tiers)
  - [Request Budget](#request-budget)
  - [Security](#security)
  - [Deletion, Retention and Audit](#deletion-retention-and-audit)
  - [CLI](#cli)
  - [Configuration](#configuration)
  - [Points to Check During Implementation](#points-to-check-during-implementation)
- [5. Traceability](#5-traceability)

<!-- /toc -->

## 1. Architecture Overview

### 1.1 Architectural Vision

GitLab Mirror keeps a copy of GitLab projects for each tenant and serves it. A tenant names a connection and a project; the gear queues a sync, reads the project's lists, reads the details of what changed, and writes everything to its own `gitlab_mirror__*` tables. Reads never call GitLab.

The gear has the same structure as [GitHub Mirror](../../github-mirror/docs/DESIGN.md): a ToolKit gear in the DDD-light layout, a sync made of small tasks, a queue in memory, and state in the database that lets a stopped sync continue. This document describes in full only what differs. Where it says "as in GitHub Mirror", that design applies with GitLab's names.

Three facts about GitLab shape the design:

| GitLab fact | Consequence | Section |
|---|---|---|
| There is no list of all comments, only a list per item | Comments are read through GraphQL, many items per request | [3.8.1](#381-reading-comments-in-batches) |
| An unchanged page (`304`) still costs a request, and `updated_at` misses some changes | The gear asks only for changed items, and reads recently changed items once more | [3.8.2](#382-change-detection) |
| Issues and merge requests are numbered separately | Every key and every reference to an item holds its type | [3.8.3](#383-item-identity) |

The numbers in this document were measured without a token on the public project `gitlab-org/cli` on gitlab.com in December 2026.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|---|---|
| `cpt-cf-gitlab-mirror-fr-connection` | `gitlab_mirror__connections`; every table has `connection_id` in its key |
| `cpt-cf-gitlab-mirror-fr-allowed-servers` | `allowed_servers` in the configuration, host and port, checked when a connection is saved and again before each sync; see [Security](#security) |
| `cpt-cf-gitlab-mirror-fr-session-init` | A check before Discovery reads the token's scopes and user and the server's version and edition; `gitlab_mirror__active_syncs` holds the settings a second request is compared with |
| `cpt-cf-gitlab-mirror-fr-session-resume` | `gitlab_mirror__project_sync_status` stays `in_progress` until a run completes; resume queues those projects again |
| `cpt-cf-gitlab-mirror-fr-sync-deadline` | `sync_deadline_minutes` cancels the run in order |
| `cpt-cf-gitlab-mirror-fr-idempotent` | Every write is an upsert on tenant, connection and GitLab id |
| `cpt-cf-gitlab-mirror-fr-sync-scope` | `ScopeConfig`: object kinds, plus `jobs`, `reactions` and `activity` as `all`, `open` or `none` |
| `cpt-cf-gitlab-mirror-fr-project-discovery` | Discovery reads `/projects/:id` by path and stores the numeric id and the ids of all groups above the project; later syncs use the id; one path leads to one project, see [3.8.3](#383-item-identity) |
| `cpt-cf-gitlab-mirror-fr-issue-refinement` | Issue batches of 50 through GraphQL; see [3.8.1](#381-reading-comments-in-batches) |
| `cpt-cf-gitlab-mirror-fr-mr-refinement` | Merge request batches of 20 through GraphQL, two queries each, and REST for the diffs, 100 files per call |
| `cpt-cf-gitlab-mirror-fr-commit-ci-refinement` | Commits through REST, their authors' accounts through GraphQL; see [3.8.2](#382-change-detection) |
| `cpt-cf-gitlab-mirror-fr-contributor-derivation` | Built from stored rows at the end of a run |
| `cpt-cf-gitlab-mirror-fr-sync-order` | Task priorities; `opened` and `locked` count as open, `merged` and `closed` as finished |
| `cpt-cf-gitlab-mirror-fr-cost-efficiency` | Lists filtered by `updated_after`, batches, stored validators; see [Request Budget](#request-budget) |
| `cpt-cf-gitlab-mirror-fr-change-detection` | The settle rule of [3.8.2](#382-change-detection) |
| `cpt-cf-gitlab-mirror-fr-rate-limit` | One controller per server and GitLab user; see [3.8.5](#385-rate-limits) |
| `cpt-cf-gitlab-mirror-fr-memory-efficiency` | Page-by-page writes; the queue stops taking list pages at 10,000 waiting tasks |
| `cpt-cf-gitlab-mirror-fr-parallel-fetch` | `max_concurrent_syncs`, `max_concurrent_tasks`, `max_concurrent_requests`, and smaller limits per server; see [3.8.5](#385-rate-limits) |
| `cpt-cf-gitlab-mirror-fr-stale-refresh` | A refresh interval per kind and state; see [3.8.2](#382-change-detection) |
| `cpt-cf-gitlab-mirror-fr-completeness-check` | Counts against stored rows, at most 3 repairs, a list of gaps in the summary; see [3.8.9](#389-verification) |
| `cpt-cf-gitlab-mirror-fr-removed-items` | The full listing, and the rule for a project that is gone, of [3.8.4](#384-full-listing-and-removed-items) |
| `cpt-cf-gitlab-mirror-fr-raw-storage` | `ResponseStore`, always per tenant and connection |
| `cpt-cf-gitlab-mirror-fr-normalized-storage` | One table per kind; see [3.8.3](#383-item-identity) |
| `cpt-cf-gitlab-mirror-fr-multi-db` | SeaORM with migrations for PostgreSQL, MariaDB and SQLite |
| `cpt-cf-gitlab-mirror-fr-persistence-plugins` | `ResponseStore` has a database and a file implementation |
| `cpt-cf-gitlab-mirror-fr-gitlab-api` | Routes under `/gitlab-mirror/{connection}/api/v4` |
| `cpt-cf-gitlab-mirror-fr-extended-api` | Routes under `/gitlab-mirror/v1` |
| `cpt-cf-gitlab-mirror-fr-multi-tenancy` | `tenant_id` in every table, added to every query by the secure ORM |
| `cpt-cf-gitlab-mirror-fr-access-control` | Policy check per operation; `PRIVATE-TOKEN` from callers is dropped unread; every item that GitLab returns for the token is treated in the same way, see [2.2](#22-constraints) |
| `cpt-cf-gitlab-mirror-fr-public-api` | `Service` in Rust, and `GitlabMirrorClientV1` in the SDK |
| `cpt-cf-gitlab-mirror-fr-env-independence` | Settings come only from the gear's config; only the CLI crate reads the environment |
| `cpt-cf-gitlab-mirror-fr-logging` | `tracing` spans that carry the session id |
| `cpt-cf-gitlab-mirror-fr-log-redaction` | One redaction function that every logged URL, header and error passes through |
| `cpt-cf-gitlab-mirror-fr-sync-summary` | `SyncSummary`, stored as the session's `summary_json` |
| `cpt-cf-gitlab-mirror-fr-progress` | Weighted phases, written with the heartbeat |
| `cpt-cf-gitlab-mirror-fr-telemetry` | Totals in the session row, updated with the heartbeat; one JSON line per request when `telemetry_dir` is set |
| `cpt-cf-gitlab-mirror-fr-cli-crate` | `gitlab-mirror-cli` starts the gear in its own process |
| `cpt-cf-gitlab-mirror-fr-cli-sync` | Maps to the same `Service` call as the REST route; see [CLI](#cli) |
| `cpt-cf-gitlab-mirror-fr-cli-query` | Reads stored rows; `--type issue` or `--type mr` goes with `--number` |
| `cpt-cf-gitlab-mirror-fr-cli-management` | `status`, `check-rate-limit`, `clear-cache` |
| `cpt-cf-gitlab-mirror-fr-cli-config` | One TOML file over the built-in template |
| `cpt-cf-gitlab-mirror-fr-cli-global-opts` | `GITLAB_TOKEN` or `--token-file`, handed to the gear as an in-memory credential |
| `cpt-cf-gitlab-mirror-fr-cli-output` | One renderer for `table`, one for `json` |
| `cpt-cf-gitlab-mirror-fr-cli-access-control` | The CLI runs the same AuthN, AuthZ and tenant resolvers as the server |

#### NFR Allocation

| NFR ID | Allocated To | Design Response | Verification Approach |
|---|---|---|---|
| `cpt-cf-gitlab-mirror-nfr-reliability` | Sync engine, storage | One transaction per task; upserts; progress marks move only after a complete walk | Tests that stop a run at every phase and compare the final rows |
| `cpt-cf-gitlab-mirror-nfr-rate-compliance` | `RateController` | A request starts only when its budget allows it; 10% of each limit is kept free | Sync against a fake server that counts `429` answers |
| `cpt-cf-gitlab-mirror-nfr-memory-efficiency` | `GitlabClient`, queue | Page-by-page writes; 64 MiB cap per response, and 128 MiB for all responses being read at one time; bounded queue | Memory measured on a generated project of 150,000 items |
| `cpt-cf-gitlab-mirror-nfr-code-coverage` | CI | A coverage job with `--fail-under-lines 85`, copied from GitHub Mirror | The CI job itself |
| `cpt-cf-gitlab-mirror-nfr-security` | Connections, `ContentFilter`, storage | Tokens only in the credential store; only listed fields of a project are stored; nothing shared between tenants | Tests that search all output for a known token and a known `runners_token`, and tests with two tenants |
| `cpt-cf-gitlab-mirror-nfr-parallel-sync` | `SyncPoolRunner` | One queue per tenant, served in turn | Timed run of 10 projects against a fake server, with `max_concurrent_syncs` and `max_concurrent_syncs_per_server` set to 10 |
| `cpt-cf-gitlab-mirror-nfr-data-governance` | `ContentFilter`, `Service` | See [Deletion, Retention and Audit](#deletion-retention-and-audit) and [3.8.7](#387-erasing-a-person) | Test that searches the database, except the list of erased people, and the raw responses after an erasure, also one that is asked for while a sync is writing a file |

#### Key ADRs

| ADR ID | Decision Summary |
|---|---|
| `cpt-cf-gitlab-mirror-adr-gitlab-shaped-routes` | The GitLab-shaped routes keep GitLab's paths, and GitLab's body for the gear's own errors, as an exception to two platform rules |

### 1.3 Architecture Layers

| Layer | Responsibility | Where |
|---|---|---|
| REST API | GitLab-shaped reads, the gear's own endpoints, OpenAPI | `src/api/rest` |
| In-process API | `GitlabMirrorClientV1` for other gears | `src/domain/local_client.rs`, `gitlab-mirror-sdk` |
| Service | Authorization, connections, sessions, the queue, resume, deletion | `src/domain/service.rs` |
| Sync engine | Phases, tasks, change gate, full listing, verification, the pool | `src/domain/sync` |
| Ports | `GitlabPort`, `SyncWriter`, `ResponseStore` and the repositories | `src/domain/ports`, `src/domain/repo.rs` |
| GitLab client | REST and GraphQL calls, paging, batches, rate limits | `src/infra/gitlab` |
| Storage | SeaORM entities, repositories, migrations | `src/infra/storage` |

## 2. Principles & Constraints

### 2.1 Design Principles

#### Ask for Less

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-principle-ask-for-less`

GitLab counts every request, a `304` included. Requests are saved by filtering lists on the server and by reading many items per request, not by asking again and hoping for `304`. Stored validators save only bandwidth.

#### REST for the Item, GraphQL for What Hangs on It

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-principle-rest-items-graphql-children`

Lists of issues, merge requests and pipelines come from REST, because the mirror serves REST and gets the exact fields 100 items at a time. Comments, approvals, commits and other children come from GraphQL, because REST gives them only one item at a time.

#### An Item Is a Type and a Number

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-principle-typed-identity`

No function, key, column or CLI option takes an `iid` without the item's type. In Rust the pair is one type, `ItemRef`, so leaving the type out does not compile.

#### Filter Before Storing

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-principle-filter-before-store`

Data that must not be kept is removed before the first write, raw responses included. Nothing relies on a filter at read time, with one exception: a project that is gone from GitLab is hidden for at least `gone_project_hours` before its data is deleted, see [3.8.4](#384-full-listing-and-removed-items).

#### Everything Is Resumable

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-principle-resumable`

Only the task queue lives in memory. Marks, fingerprints and the run status are in the database, so the next run continues where the last one stopped.

### 2.2 Constraints

#### Runs as a ToolKit Gear

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-toolkit-gear`

The framework starts and stops the gear. `stop()` cancels the pool and waits for running syncs. A session cut short is set to `interrupted` by the next start.

#### Credentials Come from the Credential Store

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-credentials`

A connection holds the name of a secret, never the token. The secret is read for every sync, as the caller, so a changed token is used from the next sync on. A secret that is private to one user is refused, because everyone in the tenant can read what it brings in.

The gear treats every item that GitLab returns for this token in the same way, whoever can read it in GitLab. It does not look for the reason when GitLab does not return an item.

#### Tenant Isolation in Storage

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-tenant-isolation`

Every table has `tenant_id`, and every query goes through the secure ORM with the caller's `AccessScope`. There is no shared part for public projects, unlike in GitHub Mirror.

#### Limits of GitLab's GraphQL API

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-graphql-limits`

A query may have a complexity of at most 250 with a token (200 without), may run for at most 30 seconds, may be at most 10,000 characters long, and returns at most 100 items per list. Self-hosted servers can set other values.

#### Limits of GitLab's REST Paging

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-rest-paging`

Page numbers work only up to 50,000 rows on gitlab.com, and merge requests and pipelines have no other REST paging. A longer list is read in parts: when a walk reaches row 40,000, it starts again at page 1 with `updated_before` set to the oldest `updated_at` seen. That bound includes rows with the same time, so rows at the border are read twice and none is skipped. If all 40,000 rows of a part have the same time, the walk cannot go on: it ends as incomplete, and the gap is reported.

#### Storage Engines

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-storage-engines`

SeaORM through toolkit-db, with migrations for SQLite, PostgreSQL and MariaDB. Several gears may share a database, so every table carries the gear's own name, as the platform's decision on [database object names](../../../docs/arch/database/ADR/0001-cpt-cf-database-adr-object-namespacing.md) wants it. The gear's `db_namespace` is `gitlab_mirror`:

- **Tables**: `gitlab_mirror__<table>`, for example `gitlab_mirror__issues`
- **Indexes and constraints**: `idx_`, `uq_`, `fk_` or `ck_`, then the table and a purpose, for example `idx_gitlab_mirror__issues__updated_at`

A name has at most 63 bytes. The gear macro cannot declare a `db_namespace` yet, so the full names are written in the entities and migrations.

## 3. Technical Architecture

### 3.1 Domain Model

| Type | What it is |
|---|---|
| `Connection` | Name, server URL, secret name |
| `ItemRef` | `{ item_type: ItemType, iid }`, where `ItemType` is `Issue` or `MergeRequest` |
| `ProjectRef` | `Id(278964)` or `Path("group/subgroup/project")` |
| `SyncSession` | One run: project, status, progress, error, summary, times |
| `ScopeConfig` | Which kinds to read, and `all`, `open` or `none` for `jobs`, `reactions` and `activity` |
| `ExtractionTask` | One unit of work: kind, items, priority, attempts |
| `TaskKind` | `Discover`, `Index(Family)`, `RefineBatch(ItemType, Vec<iid>)`, `RefineCommit`, `RefinePipeline`, `FullListing`, `Verify` |
| `ItemMark` | What the change gate knows about an item: `updated_at`, stated comment count, when it was last read |
| `CountGap` | A difference between GitLab's count and the stored rows |
| `SyncSummary` | Counts, requests, gaps and duration of a finished run |

**Relationships**:

- `Connection` → `Project`: one to many; a project belongs to one connection
- `Project` → issue, merge request, commit, pipeline: one to many
- issue or merge request → `Discussion` → `Note`: one to many; each holds the `ItemRef` of its item

### 3.2 Component Model

```mermaid
graph TD
    REST[REST handlers] --> S[Service]
    SDK[LocalClient] --> S
    CLI[gitlab-mirror-cli] --> S
    S -->|queue| P[SyncPoolRunner]
    P --> R[ProjectPhaseRunner]
    R --> W[MirrorWorker]
    W --> G[ChangeGate]
    W --> B[BatchReader]
    B --> C[GitlabClient]
    W --> C
    C --> L[RateController]
    C --> F[ContentFilter]
    F --> RS[ResponseStore]
    F --> SW[SyncWriter]
    S --> DB[(Database)]
    SW --> DB
    RS --> DB
    C --> GL[GitLab server]
```

#### Service

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-service`

Owns authorization, connections, sessions, the queue, resume, deletion and all reads. It does not call GitLab itself.

#### SyncPoolRunner

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-sync-pool-runner`

Takes queued syncs, keeps one queue per tenant, serves tenants in turn and runs up to `max_concurrent_syncs` at once, at most `max_concurrent_syncs_per_server` of them on one server.

#### ProjectPhaseRunner

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-project-phase-runner`

Takes one project through the phases. Before the first phase it deletes the data of projects that are gone from GitLab, see [3.8.4](#384-full-listing-and-removed-items). Hands out tasks by priority, in turn from three lanes: merge requests, issues, everything else.

#### MirrorWorker

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-mirror-worker`

Runs one task: reads through `GitlabPort`, writes through `SyncWriter` in one transaction.

#### ChangeGate

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-change-gate`

Decides which listed items need their details read, by the rules in [3.8.2](#382-change-detection).

#### BatchReader

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-batch-reader`

Groups items into GraphQL queries, continues inner lists that have more pages, and makes batches smaller when GitLab answers too slowly. Turns GraphQL results into the shape of GitLab's REST API.

#### GitlabClient

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-gitlab-client`

REST and GraphQL calls to one server with one token: paging, retries, validators and the response size cap. Follows links and redirects only when scheme, host and port are those of the connection.

#### RateController

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-rate-controller`

Decides when a request may start. One controller exists for each pair of server and GitLab user, because GitLab counts per user. The user's id comes from the token check at the start of a sync, so two tokens of one user share a controller.

#### ContentFilter

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-content-filter`

Every GitLab answer passes through it before anything is stored. It replaces the names of people who were erased with `POST /people/erase`, drops secrets such as `runners_token` from a project, and removes `_links` from an issue. It has no access to the database other than the list of erased people.

Of a project it keeps only the fields on a fixed list. With a maintainer's token, `GET /projects/:id` also returns `runners_token`, a secret that registers CI runners, and everybody who can read the project in the mirror would see it. These fields are kept:

- **Names and addresses**: `id`, `name`, `name_with_namespace`, `path`, `path_with_namespace`, `namespace`, `web_url`, `http_url_to_repo`, `ssh_url_to_repo`, `readme_url`, `avatar_url`
- **Description**: `description`, `topics`, `tag_list`, `visibility`, `default_branch`, `archived`, `empty_repo`
- **Times and counts**: `created_at`, `updated_at`, `last_activity_at`, `star_count`, `forks_count`
- **Features**: `issues_enabled`, `merge_requests_enabled`, `jobs_enabled`, `wiki_enabled`, `snippets_enabled`, `merge_method`, `squash_option`

Every other field is dropped before the raw response and the row are written, also a field that a later GitLab version adds. Examples are `runners_token`, `import_url`, the CI/CD settings, and `permissions`, which holds the rights of the token's owner and not of the caller.

#### ResponseStore

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-response-store`

Keeps raw responses, compressed, in `gitlab_mirror__responses` or in files, always under one tenant and one connection. It stores what `ContentFilter` let through, and the hash is computed over that.

### 3.3 API Contracts

#### GitLab-Shaped API

- **Interface**: `cpt-cf-gitlab-mirror-interface-gitlab-rest`
- **Contracts**: `cpt-cf-gitlab-mirror-contract-mirror-api`
- **Technology**: REST, `/gitlab-mirror/{connection}/api/v4/...`

The endpoint families are listed in `cpt-cf-gitlab-mirror-fr-gitlab-api`. Rules for all of them:

- `{id}` accepts `278964` and `group%2Fsubgroup%2Fproject`. The route matches the encoded path as one segment, so a proxy in front of the gear must not decode `%2F`.
- `/groups/{id}/...` accepts the id or the path of any group above a mirrored project, not only of the nearest one, and covers all groups inside it, as in GitLab. Both are looked up in `gitlab_mirror__project_groups`.
- Paging takes `page` and `per_page` (at most 100) and answers with `Link`, `x-page`, `x-per-page`, `x-next-page`, `x-prev-page`, `x-total` and `x-total-pages`.
- Errors of the gear have GitLab's body, for example `{"message":"404 Project Not Found"}`. Errors that the API gateway gives before the request reaches the gear, such as `401` for a missing login or `429` for too many requests, have the platform's body.
- An unknown or unsupported query parameter answers `400` with its name.
- The paths and error bodies are an exception to platform rules, recorded in `cpt-cf-gitlab-mirror-adr-gitlab-shaped-routes`.

Where each family gets its data:

| Endpoints | Source |
|---|---|
| Projects | The REST object with only the fields that `ContentFilter` keeps, stored in `data_json` |
| Issues | The REST object without `_links`, stored in `data_json` and served as it is |
| Commits, branches, tags, releases, milestones, labels, pipelines, jobs, deployments | The REST object, stored in `data_json` and served as it is |
| Merge requests | The REST list object; `diff_refs`, `head_pipeline`, `changes_count` and `detailed_merge_status` come from the batch, because the list is older than the details |
| `/notes`, `/discussions` | The batch, rebuilt as below |
| `/approvals` | The batch: `approved`, `approved_by`, and on EE `approvals_required` and `approvals_left`. On CE these two are left out, as CE itself does |
| `/merge_requests/:iid/commits` | The batch, stored in `gitlab_mirror__merge_request_commits` and rebuilt as below. `gitlab_mirror__commits` is not enough, because it holds only the default branch |
| `/merge_requests/:iid/pipelines` | The batch gives the list; pipelines are taken from their own table when they are there |
| `/diffs`, `/diff`, `/statuses`, `/comments`, `/award_emoji`, `/resource_*_events` | The REST object of the same endpoint |

The full table, field by field, is written together with these routes ([gears-rust#6765](https://github.com/constructorfabric/gears-rust/issues/6765)). Tests compare every route with recorded answers of GitLab 18.4 and of the current version, and a field that is missing fails the test unless the table names it as a gap.

Fields of comments that GraphQL does not return are rebuilt from what it does return:

| REST field of a comment | Where it comes from |
|---|---|
| `id` = `4558400597` | The number at the end of `gid://gitlab/Note/4558400597` |
| `type` = `DiscussionNote`, `DiffNote` or `null` | The type name inside the same id: `gid://gitlab/DiscussionNote/...`; `Note` becomes `null` |
| discussion `id` | The end of `gid://gitlab/Discussion/0de0701d...` |
| `individual_note` | `true` when the discussion's `replyId` contains `IndividualNoteDiscussion` |
| `noteable_type`, `noteable_id`, `noteable_iid` | The item the batch was read for |

The fields of a merge request's commit come from the batch too. What GraphQL names differently or does not return is rebuilt:

| REST field of a commit | Where it comes from |
|---|---|
| `id`, `short_id` | `sha`, and its first 8 characters |
| `title` | The first line of `message`. The GraphQL field `title` is not used, because GitLab cuts long titles there |
| `created_at` | The same as `committed_date` |
| `web_url` | The project's `web_url` with `/-/commit/` and the `sha` |

`head_pipeline` is built from `headPipeline`: `web_url` is the server's URL with `path`, `project_id` is the number in `project.id`, `yaml_errors` is `yamlErrorMessages`, and `status` is written in lower case.

**Known gaps**: the mirror leaves these fields out, because GraphQL does not return them, except where another reason is given:

- `position.line_range`, the start and end of a comment on several lines; `new_line` and `old_line` are present
- `parent_ids`, `trailers` and `extended_trailers` of a merge request's commit, unless the commit is also in `gitlab_mirror__commits`
- `tag` of `head_pipeline`
- `detailed_status` of `head_pipeline`, because it would take the second query of [3.8.1](#381-reading-comments-in-batches) above the limit of 200 without a token
- `archived` of `head_pipeline`, and `locked` of a person, such as the pipeline's `user` or the author of a comment. Only GitLab's REST API returns them, and reading them there would take one more request for every merge request
- `_links` of an issue, because its addresses lead to GitLab's API and not to the mirror. **Example:** issue 8901 comes with `"notes": "https://gitlab.com/api/v4/projects/34675721/issues/8901/notes"`. A program that follows it leaves the mirror and may send its platform token to GitLab. The `_links` of a release stay, because they are web pages, like `web_url`

#### Gear API

- **Interface**: `cpt-cf-gitlab-mirror-interface-extended-rest`
- **Contracts**: `cpt-cf-gitlab-mirror-contract-mirror-api`
- **Technology**: REST, `/gitlab-mirror/v1/...`, with the platform's error body

| Method and path | What it does |
|---|---|
| `GET /health` | Name and version of the gear; needs no login |
| `GET /connections`, `POST /connections` | List and create connections |
| `GET`, `PATCH`, `DELETE /connections/{connection}` | Read, change or delete one, with all its data; deleting answers `409` while one of its syncs is queued or running |
| `POST /connections/{connection}/projects/{id}/sync` | Queue a sync; `202` with the session id. The same request again joins the running sync; one with other settings gets `409` |
| `DELETE /connections/{connection}/projects/{id}` | Delete everything stored for a project; `409` while a sync of it is queued or running |
| `DELETE /data` | Delete everything the caller's tenant has in the gear, except the list of erased people |
| `POST /sync/resume` | Queue every project that is still `in_progress` and not `gone` |
| `GET /sync-status` | Per project: last run, result, time; for a project that is `gone`, only its id, the state and since when |
| `GET /sessions`, `GET /sessions/{id}` | Sessions with progress, summary and telemetry totals |
| `POST /people/erase` | Erase one person by GitLab account or user id, in all connections to the same server |

#### SDK

- **Interface**: `cpt-cf-gitlab-mirror-interface-sdk`
- **Technology**: Rust trait `GitlabMirrorClientV1`, resolved from `ClientHub`

First version: `list_connections`, `list_projects`, `sync_project`, `sync_status`, and reads of issues, merge requests, discussions and pipelines. A read of one item takes an `ItemRef`.

### 3.4 Internal Dependencies

| Dependency | Interface Used | Purpose |
|---|---|---|
| credstore | `credstore-sdk` | Reads the token of a connection as the caller |
| authn-resolver, authz-resolver, tenant-resolver | SDK clients | Who calls, what they may do, which tenants they see |
| account-management | `account-management-sdk`, `TenantLifecycleHookV1` | Tells the gear that a tenant is removed, see [3.8.7](#387-erasing-a-person) |
| toolkit-db | Secure ORM, advisory locks, migrations | Storage |
| toolkit | `OperationBuilder`, canonical errors, `ClientHub` | Routes, OpenAPI, errors, SDK |

### 3.5 External Dependencies

#### GitLab REST API

- **Contract**: `cpt-cf-gitlab-mirror-contract-gitlab-rest`

`{server_url}/api/v4`, also when the server runs under a path such as `https://example.com/gitlab`. The token goes in the `PRIVATE-TOKEN` header. Lists ask for 100 items per page and are complete only when there is no next page.

#### GitLab GraphQL API

- **Contract**: `cpt-cf-gitlab-mirror-contract-gitlab-graphql`

`{server_url}/api/graphql`. Every query asks for `queryComplexity { score limit }`, so the real limit of each server is known from its first answer. An answer with errors for some fields marks the items of that batch as incomplete, and they are read again.

### 3.6 Interactions & Sequences

#### First Sync

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-seq-first-sync`

**Use cases**: `cpt-cf-gitlab-mirror-usecase-full-sync`

```mermaid
sequenceDiagram
    participant C as Caller
    participant S as Service
    participant W as MirrorWorker
    participant G as GitLab
    C->>S: sync group/subgroup/project
    S-->>C: 202 session id
    W->>G: GET /personal_access_tokens/self, GET /metadata
    G-->>W: scopes, version
    W->>G: GET /projects/group%2Fsubgroup%2Fproject
    G-->>W: id 278964
    W->>G: GET /projects/278964/groups
    G-->>W: ids and paths of all groups above it
    loop every 100 merge requests, then every 100 issues
        W->>G: GET /projects/278964/merge_requests?page=n
        W->>W: store rows, queue batches
    end
    loop every 20 merge requests or 50 issues
        W->>G: GraphQL: discussions
        W->>G: GraphQL, merge requests only: approvals, commits, pipelines
        W->>W: filter, store
    end
    W->>G: GET diffs, 100 files per call
    W->>W: verify counts, build contributors
    W->>S: session complete
```

#### Repeat Sync

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-seq-repeat-sync`

**Use cases**: `cpt-cf-gitlab-mirror-usecase-incremental-refresh`

```mermaid
sequenceDiagram
    participant W as MirrorWorker
    participant A as ChangeGate
    participant G as GitLab
    W->>G: GET /projects/278964/issues?updated_after=(mark - 5 min)
    G-->>W: issues 8900 and 8873
    W->>A: 8900: updated_at 11:47:19, last read 11:47:40
    A-->>W: read again (not settled)
    W->>A: 8873: updated_at 09:10:02, last read 11:47:40
    A-->>W: skip
    W->>G: GraphQL: discussions of issue 8900
    opt last full listing is older than 24 h
        W->>G: GraphQL: numbers of all issues and merge requests
        W->>W: remove what is gone
    end
```

#### Read from the Mirror

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-seq-read`

**Use cases**: `cpt-cf-gitlab-mirror-usecase-dashboard`

```mermaid
sequenceDiagram
    participant D as Dashboard
    participant R as REST handler
    participant S as Service
    participant DB as Database
    D->>R: GET /gitlab-mirror/work/api/v4/groups/42/merge_requests?state=opened
    R->>S: caller, connection "work", filter
    S->>S: policy check
    S->>DB: query with the caller's AccessScope
    DB-->>D: GitLab-shaped list
```

### 3.7 Database schemas & tables

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-db-main`

All keys start with `tenant_id`. `connection_id` is a UUID of the gear; all other ids are GitLab's.

#### Table: gitlab_mirror__connections

**ID**: `cpt-cf-gitlab-mirror-dbtable-connections`

| Column | Description |
|---|---|
| `tenant_id`, `id` | Primary key |
| `name` | Unique inside the tenant; part of the URL |
| `server_url` | Base URL, stored in one form: host in lower case, no port 443, no `/` at the end; cannot change once a project was synced |
| `credential_key` | Name of the secret in the credential store |
| `version` | Raised by an erasure and by `DELETE /data`; see [3.8.6](#386-writes-during-a-deletion) |
| `state` | `active` or `deleting`; no sync starts on a connection that is being deleted |

#### Table: gitlab_mirror__projects

**ID**: `cpt-cf-gitlab-mirror-dbtable-projects`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id` | Primary key |
| `path_with_namespace` | Current full path; unique inside the connection; empty when another project took it and this one is gone |
| `state`, `gone_at` | `active` or `gone`, and since when; a `gone` project cannot be read, see [3.8.4](#384-full-listing-and-removed-items) |
| `visibility`, `default_branch`, `data_json` | From GitLab; `data_json` holds the REST object with only the fields that `ContentFilter` keeps |

#### Table: gitlab_mirror__project_groups

**ID**: `cpt-cf-gitlab-mirror-dbtable-project-groups`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `group_id` | Primary key |
| `group_path` | Full path of the group |

One row for each group above a project. The project itself names only its nearest group, so a list by the id of a higher group would find nothing. **Example**: project 24075172 is `gitlab-org/security-products/analyzers/semgrep`:

| `project_id` | `group_id` | `group_path` |
|---|---|---|
| 24075172 | 9970 | `gitlab-org` |
| 24075172 | 2452873 | `gitlab-org/security-products` |
| 24075172 | 2564205 | `gitlab-org/security-products/analyzers` |

`/groups/9970/merge_requests` and `/groups/gitlab-org/merge_requests` both find the project through the first row.

`GET /projects/:id/groups?per_page=100` returns all of them in one request, also groups that the token could not read by themselves. Each sync asks for them in Discovery and replaces the project's rows in the transaction that stores its path, so they are right after a move or after a group was renamed. A personal project has no groups and no rows.

#### Table: gitlab_mirror__issues and gitlab_mirror__merge_requests

**ID**: `cpt-cf-gitlab-mirror-dbtable-items`

Two tables with the same base columns; merge requests also have branches, approval and merge status columns.

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `iid` | Primary key |
| `id` | GitLab's id, unique on the server; unique index with tenant and connection |
| `state`, `created_at`, `updated_at`, `closed_at` | For filters and order |
| `confidential` | Issues only |
| `data_json` | The REST object, for an issue without `_links`; served as it is |
| `extracted_at` | When the row was read |

#### Table: gitlab_mirror__notes

**ID**: `cpt-cf-gitlab-mirror-dbtable-notes`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `id` | Primary key; a note id is unique on the server |
| `project_id`, `item_type`, `item_iid` | The item it belongs to; `item_type` is `issue`, `merge_request` or `commit`; for a commit, `item_sha` is set instead of `item_iid` |
| `discussion_id`, `note_type`, `system`, `internal` | GitLab's grouping and marks |
| `body`, `author_id`, `created_at`, `updated_at`, `position_json`, `resolved` | Content |
| `extracted_at` | When the row was read |

**Example**: the comments of issue 1330 and of merge request 1330 differ only in `item_type`:

| project_id | item_type | item_iid | id |
|---|---|---|---|
| 34675721 | `issue` | 1330 | 901 |
| 34675721 | `merge_request` | 1330 | 902 |

#### Table: gitlab_mirror__item_marks

**ID**: `cpt-cf-gitlab-mirror-dbtable-item-marks`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `item_type`, `iid` | Primary key |
| `updated_at` | The item's `updated_at` when it was last read |
| `stated_notes_count` | `user_notes_count` at that time |
| `read_at` | When its details were read, by GitLab's clock |
| `parts` | Which parts were read: discussions, reactions, activity events |
| `status` | `pending` until all details are stored, then `complete` |

#### Table: gitlab_mirror__sync_marks

**ID**: `cpt-cf-gitlab-mirror-dbtable-sync-marks`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `family` | Primary key |
| `newest_updated_at` | Newest `updated_at` on the first page of the last complete walk |
| `scope_json` | The scope that walk was made with |
| `page1_etag`, `last_head_sha` | For lists without a date filter, and for commits |
| `last_full_listing_at` | When this family was last read to the end |

#### Sync State Tables

`gitlab_mirror__sync_sessions`, `gitlab_mirror__project_sync_status` and `gitlab_mirror__active_syncs` have the columns of GitHub Mirror's `gm_sync_sessions`, `gm_repo_sync_status` and `gm_active_syncs`, with `connection_id` and `project_id` in place of the repository name.

#### Raw Responses

`gitlab_mirror__responses` has the columns of GitHub Mirror's `gm_http_cache`, with `connection_id` in the key, and `project_id` and `family` next to it, so that all responses that can hold issues of one project can be deleted together. The key is computed from method, URL and, for GraphQL, the query and its variables.

With `response_dir` set, the responses are files in `<response_dir>/<tenant_id>/<connection_id>/<version>/<project_id>/<family>/`, where `version` is the version of the connection.

#### Table: gitlab_mirror__erased_people

**ID**: `cpt-cf-gitlab-mirror-dbtable-erased-people`

| Column | Description |
|---|---|
| `tenant_id`, `kind`, `server_url`, `value` | Primary key; `kind` is `user_id`, `account`, `email` or `name`. `server_url` is set for `user_id` and `account`, because user 5 on another server is another person. It is an empty text for `email` and `name`, which count on every server. `value` is the user id, account, email or name itself |
| `erased_at` | When |

Rows have no `connection_id`, and deleting a project, a connection or all data of the tenant leaves them in place. They are deleted when the tenant itself is removed; see [3.8.7](#387-erasing-a-person).

#### Other Mirrored Tables

`gitlab_mirror__discussions`, `gitlab_mirror__approvals`, `gitlab_mirror__merge_request_commits`, `gitlab_mirror__merge_request_files`, `gitlab_mirror__reactions`, `gitlab_mirror__activity_events`, `gitlab_mirror__commits`, `gitlab_mirror__commit_files`, `gitlab_mirror__commit_statuses`, `gitlab_mirror__branches`, `gitlab_mirror__tags`, `gitlab_mirror__releases`, `gitlab_mirror__labels`, `gitlab_mirror__milestones`, `gitlab_mirror__pipelines`, `gitlab_mirror__jobs`, `gitlab_mirror__deployments`, `gitlab_mirror__contributors`. Each has `tenant_id`, `connection_id` and `project_id` in its key and an `extracted_at` time. Tables of things that hang on an issue or a merge request have `item_type` and `item_iid`.

`gitlab_mirror__merge_request_commits` holds each commit in full: `sha`, position in the list, message, name, email and date of the author and of the committer, and the author's account. A commit of an open merge request is not on the default branch yet, and after a squash it never gets there, so `gitlab_mirror__commits` may not have it.

#### Migrations

The first migration creates all tables. Later migrations only add to tables that hold rows, and each has a `down()`.

### 3.8 Core Algorithms

#### 3.8.1 Reading Comments in Batches

GitLab has no list of all comments of a project: `/projects/:id/notes` answers `404`. Over REST, 5,000 merge requests need 5,000 requests for their comments alone. Through GraphQL one request reads the comments of many items.

A batch names its items by number and asks for everything that hangs on them.

A batch of merge requests takes two queries. One query with all the fields has a complexity of 289, and GitLab refuses more than 250. The first query asks for the discussions:

```graphql
query($path: ID!, $iids: [String!]) {
  queryComplexity { score limit }
  project(fullPath: $path) {
    id
    mergeRequests(iids: $iids, first: 20) {
      nodes {
        id iid
        discussions(first: 100) {
          pageInfo { hasNextPage endCursor }
          nodes {
            id replyId
            notes(first: 100) {
              pageInfo { hasNextPage endCursor }
              nodes {
                id body system internal createdAt updatedAt
                author { ...person }
                resolvable resolved resolvedAt resolvedBy { ...person }
                position {
                  positionType newPath newLine oldPath oldLine x y width height
                  diffRefs { baseSha headSha startSha }
                }
              }
            }
          }
        }
      }
    }
  }
}
fragment person on User { id username name state avatarUrl webUrl }
```

The second asks for everything else:

```graphql
query($path: ID!, $iids: [String!]) {
  queryComplexity { score limit }
  project(fullPath: $path) {
    id
    mergeRequests(iids: $iids, first: 20) {
      nodes {
        id iid commitCount detailedMergeStatus
        diffRefs { baseSha headSha startSha }
        headPipeline {
          id iid sha beforeSha ref status source path yamlErrorMessages coverage
          createdAt updatedAt startedAt finishedAt committedAt duration queuedDuration
          project { id }
          user { ...person }
        }
        diffStatsSummary { fileCount }
        approved approvalsRequired approvalsLeft
        approvedBy(first: 100) { pageInfo { hasNextPage endCursor } nodes { ...person } }
        commits(first: 100) {
          pageInfo { hasNextPage endCursor }
          nodes {
            sha message authorName authorEmail authoredDate committerName committerEmail committedDate
            author { id username }
          }
        }
        pipelines(first: 20) { pageInfo { hasNextPage endCursor } nodes { id } }
        awardEmoji(first: 100) { pageInfo { hasNextPage endCursor } nodes { name user { id } } }
      }
    }
  }
}
fragment person on User { id username name state avatarUrl webUrl }
```

The batch for issues has `issues(iids: $iids)` with `discussions`. GraphQL has no reactions on `Issue`, so the same query also asks `workItems(iids: $iids)` for its award emoji widget. It must not filter by `types`: with `ISSUE`, 4 of 50 issues were missing.

Measured, unauthenticated:

| Batch | Complexity (limit 200, or 250 with a token) | Time |
|---|---|---|
| First query, 20 merge requests | 113 | 6 to 7 s |
| Second query, 20 merge requests | 191 | 2 s |
| 50 merge requests with discussions only | 76 | 20 s |
| 50 issues with discussions and reactions | 148 | 14 s |

The complexity depends on the fields a query asks for, not on how many items it names. The time depends on both.

Rules:

1. **Batch size**: 50 issues or 20 merge requests. Time sets this size, not complexity: GitLab stops a query after 30 seconds.
2. **Too slow**: a batch that times out is cut in half and sent again, down to one item. The smaller size stays for the rest of the run.
   **Too complex**: a query that a server still refuses for its complexity is split by fields into two. Fewer items would not help. The split stays for the rest of the run.
3. **Longer lists**: every inner list asks for `pageInfo`. When one has more pages, a query for that one item continues it from `endCursor`; for replies inside a discussion, a query for that one discussion does. A merge request with 21 pipelines needs one more query.
4. **Fallback**: when one item alone still fails, its comments are read through REST, `/merge_requests/:iid/discussions` or `/issues/:iid/discussions`.
5. **Replace, do not only add**: when an inner list was read to its end, the stored rows of that item that were not in it are deleted in the same transaction. If comments 901 and 902 are stored and GitLab returns only 901, then 902 goes. A list that was not read to its end deletes nothing. Comments read through REST (rule 4) come in numbered pages. When there was more than one page, a stored discussion that was not listed is asked for by itself first, `/discussions/:discussion_id`, as in [3.8.4](#384-full-listing-and-removed-items).
6. **Completeness**: an item is `complete` only when all its queries were answered and every inner list was read to its end.
7. **Right project**: GraphQL finds the project by its path, so the answer's project `id` is compared with the stored one. If it differs, or `project` is `null`, the answer is dropped and Discovery runs again. `null` does not mean that the project was deleted: GraphQL also returns it for the old path of a moved project.
8. **Diffs**: changed files are read through REST, `/merge_requests/:iid/diffs`, 100 files per page until there is no next page. They are read again only when one of the three commits in the merge request's `diffRefs` differs from the stored one, or when the last read of the merge request did not complete. **Example:** somebody changes the target branch of merge request 42 from `main` to `release`. `headSha` stays the same, but GitLab now compares with `release`, so `startSha` changes and the files are read again.
9. **Reactions**: GraphQL gives the emoji and the user of a reaction but not its `id`, which the mirror has to serve. So the batch is compared with the stored reactions, and only an item where they differ is read through REST, `/award_emoji`. In the measured data 7 of 50 issues had reactions.
10. **Edition**: `approvalsRequired` and `approvalsLeft` exist only in GitLab's Enterprise Edition (EE). On the Community Edition (CE) GitLab would refuse the whole second query for them, and the commits and pipelines would be lost too. `GET /metadata` at the start of each sync returns `enterprise`. Only when it is `true` does the second query contain these two fields; otherwise it is written without them, and the summary names them as not available. An `@include` directive does not help, because GraphQL checks every field before it looks at directives. All other fields of the batches are in CE's source of 18.4.

State, label and milestone events are read through REST, only when the `activity` scope asks for them.

#### 3.8.2 Change Detection

**What GitLab does.** An action on an item moves the item's `updated_at`, with these exceptions:

| Action | Moves `updated_at` | Source |
|---|---|---|
| New or edited comment, more than 1 minute after the last change | yes | GitLab source |
| New or edited comment within 1 minute of the last change | **no** | GitLab source (`ThrottledTouch`, 1 minute); gaps up to 48 s measured |
| System note such as "mentioned in merge request !42" | often not | measured |
| Deleted comment | no | GitLab source, not measured |
| Emoji reaction on an issue or merge request | no | GitLab source, not measured |

**Example.** Issue 8900 changes at 11:47:19. A person comments at 11:47:50; `updated_at` stays 11:47:19. A sync at 11:47:40 has read the issue without the comment. The next sync sees `updated_at` 11:47:19, the same value as before, and a gate that only compares values would skip the issue for good.

**The listing.** A sync asks for items with `updated_after` set to the family's mark minus 5 minutes, newest first. The mark is the newest `updated_at` on the first page of the last complete walk, so it is never later than the start of that walk. It moves only when the walk and all its details are finished.

**The mark and the scope.** The mark says "everything up to here was read", so it must be true:

- A sync with `since` does not move the mark. After a sync with `--since 2026-12-01`, the next sync without it lists from the old mark, or from the start, and the gate skips what is already stored.
- `scope_json` holds the scope the mark was made with. A sync that asks for more, for example activity events for the first time, does not use the mark and lists from the start.
- A kind of data that a sync leaves out keeps its mark as it was.

**The gate.** A listed item has its details read when one of these is true:

1. it is new, or its `updated_at` differs from the stored one
2. **it is not settled**: it was last read less than 90 seconds after its `updated_at`. After 60 seconds every new comment moves `updated_at` again; 30 seconds more cover delays
3. its last read did not complete
4. its stated comment count differs from the one stored at the last read
5. the scope asks for a part that is not in its `parts`
6. the run is forced

Times are compared by GitLab's clock, taken from the `Date` header of its answers, so a wrong clock on the mirror's host does no harm.

In the example, the issue was read 21 seconds after its `updated_at`, so it is not settled and the next sync reads it again.

**Refresh.** Some changes leave no sign in any list. So a sync that does a full listing also reads the details of stored items whose last read is older than the refresh interval, found in `gitlab_mirror__item_marks` without a request:

| Kind | Open or running | Finished |
|---|---|---|
| Issue, merge request | 24 hours | 30 days, spread by number so that about 1/30 is due each day |
| Pipeline | every sync | never |

The intervals are configurable. How often labels, releases and the other lists are read to the end is set per kind by `full_listing_hours_by_kind`.

**Pipelines of a merge request.** A pipeline that finishes changes the merge status of its merge request but not its `updated_at`. When a listed pipeline has the ref `refs/merge-requests/42/head` or `refs/merge-requests/42/merge`, merge request 42 is read again if it is open.

**Merge status `checking`.** At every sync, the mirror finds all merge requests with `checking` in its database and reads them from GitLab again.

**How each list finds changes** (checked for GitLab 18.4):

| List | Filter | Order | Between full listings |
|---|---|---|---|
| Issues, merge requests | `updated_after` | `updated_at`, newest first | changed items only |
| Pipelines, deployments | `updated_after` | `updated_at`, newest first; GitLab refuses the filter on deployments with another order | changed items only |
| Milestones | `updated_after`, with `include_ancestors=true` | any | changed items only |
| Releases, tags | none | newest first | first page only |
| Labels, branches | none | by name | first page only |

A first page is read with its stored `ETag`. A change on a later page is seen with the next full listing.

**Commits.** The sync compares the default branch's head with the stored one. When it moved, `GET /repository/compare?from=<old>&to=<new>` gives the commits in between, whatever their dates. When the old head is gone after a force push, the whole list is read again.

| Data of a commit | Source |
|---|---|
| Message, author, committer, parents, dates | REST list `/repository/commits`, 100 per request |
| The author's GitLab account | GraphQL `repository.commits`, 100 per request. This list is experimental: when it is missing or fails, the commits are stored with name and email only, and the session says so |
| Changed files | REST `/repository/commits/:sha/diff`, once, because they never change |
| Comments | REST `/repository/commits/:sha/comments`, once with the commit, and again when a new comment is found |
| Statuses | REST `/repository/commits/:sha/statuses`: with `jobs` set to `open`, for the head commits of open merge requests; with `all`, for every commit; read again when a pipeline of the commit changes |

A commit has no `updated_at`. New comments on commits are found through `GET /projects/:id/events?action=commented`, one request per sync, newest first, read back to the last sync. Only the commit's sha is taken from it, and the answer is not stored.

#### 3.8.3 Item Identity

| Level | Identity | Why |
|---|---|---|
| Server | `connection_id` | gitlab.com and a company's server can both have project 5 |
| Project | the numeric `project_id` | The path changes when a project is renamed or moved |
| Issue, merge request | project, **type** and `iid` | Issue 1330 and merge request 1330 both exist |
| Comment, pipeline, job | GitLab's `id` | Unique on the server |
| What hangs on an item | the item's type and `iid`, next to its own id | A comment has to say which 1330 it belongs to |

GitLab's own `id` is stored as well and served unchanged. It is not the key of issues and merge requests, because clients and GraphQL batches address them by `iid`.

A caller who gives a path is answered through `gitlab_mirror__projects.path_with_namespace`. When a sync by path gets a project whose id is already stored under another path, the stored path is updated and the data stays.

**A path that changed hands.** Project 7 moves from `a/b` to `c/b`, and a new project 8 is created at `a/b`. When a sync finds project 8 at a path that is stored for project 7, it first reads project 7 by its id:

- GitLab returns it: project 7 gets its new path `c/b`, then project 8 gets `a/b`, in one transaction.
- GitLab does not return it: the path of project 7 becomes empty, project 8 gets `a/b`, and project 7 is checked as in "A project that is gone" in [3.8.4](#384-full-listing-and-removed-items).

`path_with_namespace` is unique inside a connection, so two projects can never answer to one path.

#### 3.8.4 Full Listing and Removed Items

`updated_after` never shows what was deleted. When a family's `last_full_listing_at` is older than `full_listing_hours` (default 24), the sync also reads that family to its end. For issues and merge requests it reads only the numbers:

```graphql
issues(first: 100, sort: CREATED_ASC, after: $a) { pageInfo { hasNextPage endCursor } nodes { iid updatedAt userNotesCount } }
mergeRequests(first: 100, sort: CREATED_ASC, after: $b) { pageInfo { hasNextPage endCursor } nodes { iid updatedAt userNotesCount } }
```

Both lists fit in one request (complexity 44, 0.8 seconds), so a project with 10,000 issues and 5,000 merge requests needs 100 requests. The order is by creation date, which never changes, and paging is by cursor, so an item that changes during the walk does not move.

1. A listed item goes through the change gate. This finds deleted comments, whose count changed without a new `updated_at`.
2. A stored item that was not listed is asked for once more by number, in batches of 100. Only items GitLab still does not return are deleted.
3. A walk that did not reach the end deletes nothing, and `last_full_listing_at` stays.

What else the full listing covers:

| Family | How it is read | What is removed |
|---|---|---|
| Labels, milestones, releases, branches, tags, deployments | REST, to the last page | rows that were not listed, after the question below |
| Pipelines | REST, the newest 1,000 by `id` | rows with an `id` above the lowest one listed that were not listed, after the question below, with their jobs |
| Commits | not read | nothing; commits that a force push removed stay |

**Ask before deleting.** These lists come in numbered pages, and a page can lose a row while the list is read. **Example:** the gear reads page 1 with branches 1 to 100. Then somebody deletes branch 50 in GitLab. Branch 101 moves up to page 1, and page 2 now starts with branch 102. The gear never sees branch 101, although it still exists.

So a stored row that was not listed is asked for by itself before it is deleted:

| Family | Question |
|---|---|
| Labels | `GET /projects/:id/labels/:label_id` |
| Milestones of the project | `GET /projects/:id/milestones/:milestone_id` |
| Milestones of a parent group | GraphQL, `project(fullPath: $p) { id milestones(ids: ["gid://gitlab/Milestone/5948912"], includeAncestors: true) { nodes { id } } }`, because the route above does not know them. It asks by id, so the answer has this one milestone or none, and never a second page |
| Releases | `GET /projects/:id/releases/:tag_name` |
| Branches, tags | `GET /projects/:id/repository/branches/:name`, `GET /projects/:id/repository/tags/:name`, with the name URL-encoded |
| Deployments, pipelines | `GET /projects/:id/deployments/:deployment_id`, `GET /projects/:id/pipelines/:pipeline_id` |

| Answer | What happens |
|---|---|
| The row, with the same `id` or name | it stays and is updated with the answer; a milestone of a parent group stays as it is, because GraphQL does not return the REST object |
| `404` in GitLab's own form, `{"message":"404 ..."}`, or for a milestone of a parent group the right project with empty `nodes` | it is deleted |
| `404 Project Not Found`, or `project: null` from GraphQL | nothing is deleted; see "A project that is gone" below |
| Anything else, such as `403`, `5xx`, a timeout or GraphQL `errors` | it stays, and so does `last_full_listing_at`, so the next sync reads the list again |

A list that fits on one page cannot lose a row in this way, so its missing rows are deleted without a question. For longer lists it costs one request per missing row.

Removing an item deletes in one transaction its row, its comments, reactions, events, approvals and marks. The raw responses of its family and project are deleted too, so nothing of the item stays. This costs no requests later: a stored response saves only bandwidth.

**A project that is gone.** Project 7 is deleted in GitLab, or the token loses access to it. GitLab answers `404` in both cases, so a sync cannot get to its lists, and the rules above never run. This happens instead:

| Step | What happens |
|---|---|
| 1. Ask by id | A `404` for a path is never enough. The project is asked for by its stored id, `GET /projects/7`. When it only moved, GitLab returns it, and the sync goes on |
| 2. Confirm | The `404` counts only with GitLab's own body, `{"message":"404 Project Not Found"}`, because a proxy in front of GitLab can answer `404` too, and only when GitLab accepted the token in this sync. After 60 seconds the project is asked for once more |
| 3. Hide | After the second `404` the project's `state` becomes `gone`. From then on every read answers `404`, as for an unknown project: by path, by id, in lists of a group or of all projects, in the SDK and in the CLI |
| 4. End the sync | The session ends as `failed` with the reason "GitLab no longer shows this project". `resume` leaves out projects that are `gone` |
| 5. Ask again | Each sync, after its token check, looks for projects of its connection whose `gone_at` is older than `gone_project_hours` (default 24). GitLab is asked for each of them once more by its id, with the token of this sync |
| 6. Delete | Only when the answer is still a `404`, everything stored for the project is deleted, as with `DELETE /connections/{connection}/projects/{id}` |

**Example for step 5.** On Monday at 10:00 the connection has a wrong token, and a sync hides project 7. At 11:00 somebody corrects the token. On Tuesday at 12:00 project 8 of the same connection is synced. Without step 5, this sync would delete the data of project 7, although the project still exists.

| Answer in step 5 | What happens |
|---|---|
| `404` with GitLab's own body and an accepted token | The data is deleted |
| The project | Nothing is deleted. The project stays hidden until its own next sync brings it back, and `gone_at` is set to the current time |
| Anything else, such as `403`, `5xx` or a timeout | Nothing is deleted, a warning is logged, and the sync goes on. The next sync of the connection asks again |

- **No sync in between**: the project's row in `gitlab_mirror__active_syncs` is taken before step 5 and given back after step 6. A sync cannot bring the project back while it is being deleted. When another sync holds the row, the project is left for the next sync of the connection.
- **No timer**: nothing runs between two syncs. When nobody syncs the connection any more, the data stays hidden in the database until it is deleted by hand.
- **Why not delete at once**: a wrong token can hide many projects from the gear. When the token is corrected, the next sync finds the project again, sets it to `active`, and does a full listing instead of a first sync.
- **During a sync**: when a list answers `404` or a batch returns `project: null` in the middle of a sync, the sync stops reading and starts at step 1. It deletes no items, because no list was read to its end.
- **Other errors**: `401`, `403`, `5xx` and timeouts never set a project to `gone`.
- **Limit**: for a project that is not `gone`, the gear asks GitLab only during a sync. A project that nobody syncs any more stays readable until its next sync or until it is deleted by hand. `GET /sync-status` shows how old its data is.

#### 3.8.5 Rate Limits

`RateController` keeps one budget for each value of `RateLimit-Name`, because GitLab can apply several limits to one user, for example one per minute and one per hour. An answer names only the strictest one at that moment. Nothing about plans or numbers is built in.

| Situation | Behaviour |
|---|---|
| Answer has `RateLimit-*` headers | The budget is updated. Requests that are still on their way count as used. When less than 10% is left, new requests wait until `RateLimit-Reset` |
| Answer has no such headers | No budget; only the limits on parallel requests below apply |
| `429` | All requests for that server and user wait for `Retry-After`, or 60 seconds when it is missing. The number of parallel requests is halved and grows back slowly |
| `401` | The session stops at once as `failed` with the reason "GitLab refused the token". What was stored stays, the project stays `in_progress`, and the next sync reads the token again and continues |
| `403` on one kind of data | That kind is skipped and named in the summary, because the plan or the token does not allow it |
| `403` on the project itself | The session stops as `failed` with GitLab's message, and what was stored stays |
| `404` on the project itself | See "A project that is gone" in [3.8.4](#384-full-listing-and-removed-items) |
| `5xx`, timeout, broken connection | 3 retries, starting at 2 seconds; 10 seconds to connect, 60 seconds per request |

GitLab also has limits that no header shows, for example for some project endpoints. They are noticed only by their `429`, and the sync waits and continues.

`max_concurrent_requests` (default 8) counts across all syncs and servers and is always on.

**One slow server.** One server, meaning one host and port, never gets all the places:

| | In total | For one server |
|---|---|---|
| Syncs at the same time | `max_concurrent_syncs`, 4 | `max_concurrent_syncs_per_server`, 3 |
| Requests at the same time | `max_concurrent_requests`, 8 | `max_concurrent_requests_per_server`, 6 |

**Example:** `gitlab.example.com` needs 60 seconds for each answer, and five of its projects are queued. Three of them run and use at most 6 requests. A project on `gitlab.com` starts at once in the fourth place and has 2 requests for itself.

A queued sync whose server already has its 3 is passed over, and the next one in the queue starts. A request first waits for a place of its server and only then takes one of the 8, so a waiting request blocks nobody else.

#### 3.8.6 Writes During a Deletion

`POST /people/erase` and `DELETE /data` remove data while a sync may be running.

**Example.** At 10:00:00 a sync has read a comment by Alice Example and is about to store it. At 10:00:01 Alice Example is erased. Without a check, the comment would be written at 10:00:02 with the name in it.

- The deletion raises `version` in `gitlab_mirror__connections` for every connection of the tenant.
- Every write of a sync, a row or a file, happens in a transaction that first reads `version` with a shared lock on the connection's row. If it is not the version the sync started with, nothing is written and the sync ends as `interrupted`.
- The lock is held until the write is finished, for a file until it is complete on disk. Writes of syncs do not wait for each other, but a change of `version` waits for all of them. SQLite has no row locks, but lets only one transaction write at a time. There, the transaction itself is the lock. It has to take the right to write before it reads `version`, so the database needs toolkit-db's setting `transaction_mode=immediate`.
- Raw responses in files are kept in a folder per version. After the new version is committed, the old folder is deleted. No write into it can still be running: one that began before the change is finished, and a later one reads the new version and stops.
- A sync creates all its folders once, before it writes its first file, under the same lock as a file write. A file write never creates a folder, it expects the folder to exist. Example: a sync loses its lock, an erasure deletes the folder `4`, and then the sync writes a file into `4`. The file write fails because the folder is gone, and the sync ends as `interrupted`.
- When the connection to the database breaks during a file write, the lock is lost too early. The transaction then cannot commit, and the sync deletes the file that it has just written. If the gear stops before that, the file is still in an old folder: each start of the gear and of a sync deletes the folders of old versions that are left.

The deletion is reported as done after the old folder is deleted.

**Example with a file.** The connection has `version` 4, so its files go into the folder `4`:

| Time | Sync | Erasure |
|---|---|---|
| 10:00:00 | Locks the connection's row and reads `version`: 4 | |
| 10:00:01 | Is writing a file into folder `4` | Wants to raise `version`, has to wait |
| 10:00:02 | The file is complete, the lock is released | Raises `version` to 5 and commits |
| 10:00:03 | Wants to write the next file, reads 5 and stops | Deletes folder `4` with the file in it, reports "done" |

Without the lock, the file could land in folder `4` after the folder was deleted. The name would then be on disk although the erasure was reported as done.

#### 3.8.7 Erasing a Person

`POST /people/erase` takes a connection and a GitLab account or user id, and optionally an email and a full name. The connection only tells which server is meant: the person is erased in every connection of the tenant with the same `server_url`. The gear adds the names and emails that it has stored for that account in any of them.

**Example.** The connections `work` and `research` both lead to `https://gitlab.com`, and user 5 wrote a comment in each. An erasure through `work` stores one row for user 5 on `https://gitlab.com`:

| `gitlab_mirror__notes.id` | Connection | Server | `author_id` before | `author_id` after |
|---|---|---|---|---|
| 901 | `work` | `https://gitlab.com` | 5 | placeholder |
| 902 | `research` | `https://gitlab.com` | 5 | placeholder |
| 903 | `lab` | `https://gitlab.example.com` | 5 | 5, another person |

The steps:

1. In the same transaction it stores the person in `gitlab_mirror__erased_people` and raises `version` of every connection of the tenant. As in [3.8.6](#386-writes-during-a-deletion), this waits for writes that are running, files included, and stops running syncs.
2. In fields, such as the author of a comment or a commit, the person is replaced with a fixed placeholder.
3. In texts, `@account`, profile links, the email and the full name are replaced. The user id and the account are looked for in the connections to that server, the email and the full name in all connections of the tenant.
4. All raw responses of the tenant are deleted: rows in the same transaction, and files after it, with the old version folders of all connections of the tenant. They are read again when needed.

The erasure is reported as done after these folders are deleted.

`ContentFilter` does steps 2 and 3 with every later answer. It compares the fields with the list and searches the texts for the accounts, emails and names in it. Upper and lower case and repeated spaces make no difference: the erased name "Alice Example" is also found in "alice example reviewed this".

A name of one word is replaced only in fields, never in texts, because it could be an ordinary word.

**What the list holds.** The user id, account, email and name are kept as they are, because a later sync can recognise the person only by them. After an erasure, this list is the only place where they stay. No route and no CLI command returns it, and it is not written to logs.

**The list stays when data is deleted.** `DELETE /data` and the deletion of a project or a connection do not touch `gitlab_mirror__erased_people`. Otherwise the next sync would read the person's comments again and store the name. A connection that is added later finds the list too, because the rows name the server and not the connection.

**When the tenant itself is removed, its rows in `gitlab_mirror__erased_people` are deleted.** No sync runs for that tenant any more, so nothing needs these rows. Account Management then calls the gear's `TenantLifecycleHookV1`:

- `cleanup_tenant` does the same as `DELETE /data` and also deletes the tenant's rows in `gitlab_mirror__erased_people`. Rows of other tenants stay, also when they name the same person. When it fails, it answers `Retryable`, and Account Management calls it again later.
- `find_blocker` answers `None`: mirrored data never stops a tenant from being removed.

**Backups contain the list.** The gear cannot delete anything from a backup of the database. A person's entry stays there until the operator's retention period for backups ends, also after the tenant is removed.

**Limit**: a server that is reached under two host names counts as two servers. The person has to be erased once through a connection to each name, also when the connection to the second name is added later. Without that, their account and user id are stored again through the second name; the email and the full name are recognised on every server.

#### 3.8.8 Scheduling, Deadline and Liveness

As in GitHub Mirror: one task queue per run, priorities, three lanes, one running sync per project across all processes (`gitlab_mirror__active_syncs`), a heartbeat every 2 seconds, and a session without a heartbeat for 5 minutes set to `interrupted`.

`gitlab_mirror__active_syncs` also protects deletions. Deleting a project takes the project's row in this table itself: it answers `409` when a sync holds it, and no sync can start until the deletion is done. Deleting a connection sets its `state` to `deleting` and does the same for each of its projects.

#### 3.8.9 Verification

After the details, the counts that GitLab states are compared with the stored rows:

| Check | When it does not match |
|---|---|
| Commits of a merge request against `commitCount` | read again, at most 3 times |
| Changed files against `fileCount` | read again, at most 3 times; when GitLab itself stops at its diff limit, not again |
| Every list was read to "no next page" | the list is read again in the next sync |
| Comments against `userNotesCount` | never read again; a higher count is written down, because the token may not see all comments |

What still differs is stored as `gaps` in the session's summary: the item, the kind, GitLab's count, the stored count and the reason. The session ends as `complete`.

## 4. Additional context

### Sync Phases

| Phase | Tasks | Share of progress |
|---|---|---|
| 1. Check and Discovery | token scopes, server version, project and its groups | 2% |
| 2. Listing | changed items, or the full listing when it is due | 13% |
| 3. Details | batches, diffs, commits, jobs | 80% |
| 4. Verification | counts, repairs, contributors | 5% |

### Priority Tiers

| Tasks | Priority |
|---|---|
| Merge request list; details of `opened` and `locked` merge requests | 600 |
| Issue list; details of `opened` issues | 500 |
| Releases, branches, milestones, labels, tags, commits, pipelines | 400 |
| Details of `merged` and `closed` merge requests | 300 |
| Details of `closed` issues | 200 |
| Repairs | 100 |

### Request Budget

Estimated requests for a project with 10,000 issues (1,500 open), 5,000 merge requests (300 open) and at most 1,000 pipelines, with the default settings but without commits and jobs:

| | First sync | Repeat sync, nothing changed | Daily sync with full listing and refresh |
|---|---|---|---|
| Token, version, project, its groups | 4 | 4 | 4 |
| Issue and merge request lists | 150 | 2 | 102 |
| Details in batches | 700 | 0 | about 80 |
| Diffs of merge requests | 5,000 | 0 | 0 |
| Reactions, for open items that have any | about 250 | 0 | 0 |
| Other lists, default branch, comment events | about 35 | 9 | about 35 |
| **Total** | **about 6,100** | **about 15** | **about 220** |

- The repeat sync meets the 90% of `cpt-cf-gitlab-mirror-fr-cost-efficiency` by far, also at 1,000 merge requests: 15 requests against more than 1,000.
- The daily sync needs about 4% here. It is not part of that promise, because in a project with few merge requests and very many issues it can reach a third of the first sync.
- With REST only, the first sync would need about 35,000 requests: one per issue for its comments, and five per merge request.

### Security

- `allowed_servers` holds host names with an optional port, for example `gitlab.example.com:8443`; the default is `gitlab.com` only. Without a port, 443 is meant. A connection to another host or port is refused. Internal addresses are allowed when the administrator lists them, because many self-hosted servers have one. The host is checked again before each sync, so removing it from the list stops its syncs.
- The token is sent only to the connection's host and port and only over HTTPS, or to a loopback address. A redirect to another scheme, host or port is not followed.
- A read the caller is not allowed to make answers `404`, so it does not reveal that a project exists.
- Error texts from GitLab pass the redaction function before they are stored in a session.

### Deletion, Retention and Audit

- **Deletion**: a project or a connection as in [3.8.8](#388-scheduling-deadline-and-liveness). `DELETE /data` removes the data of a whole tenant: it raises the version of all its connections, which waits for running writes and stops running syncs as in [3.8.6](#386-writes-during-a-deletion), then deletes all rows and files of the tenant except `gitlab_mirror__erased_people`. Only the removal of the tenant itself deletes that list too, see [3.8.7](#387-erasing-a-person).
- **Retention**: as in GitHub Mirror, at the start of each sync the gear deletes the tenant's raw responses whose `fetched_at` is older than `response_max_age_days`, in the database and in files. A `304` does not rewrite a stored response, so `fetched_at` is the time of the last `200`. A delete that fails is logged and the sync goes on.
- **Audit**: every sync, read, deletion, erasure and change of a connection writes one log event with the target `gitlab_mirror::audit`: caller, tenant, connection, project, action and result, without content. A sync is also traceable through its session, which holds the caller. The log pipeline of the deployment keeps these events.

### CLI

The CLI starts the gear in its own process and calls the same `Service` as the REST API.

- **Which server**: `--server-url` applies to every command. The CLI creates one connection per server, named after its host and port, so `query issues group/project` reads gitlab.com, and with `--server-url https://gitlab.example.com` it reads the other project with the same path.
- **Settings**: an option wins over an environment variable, which wins over the TOML file, which wins over the built-in template.
- **Token**: `--token-file` wins over `GITLAB_TOKEN`. The token goes into an in-memory credential store and is never written. Only `sync`, `resume` and `check-rate-limit` need it, because only they send requests to GitLab. `query`, `status`, `clear-cache` and `--print-config` work without it.
- **Tables**: `sync` and `status` print four tables: project and last run, items per kind, requests used, storage.
- **Resume**: `resume` starts the sync with the settings that the stopped one had.

### Configuration

| Setting | Default |
|---|---|
| `allowed_servers` | `["gitlab.com"]` |
| `rest.enabled` | `true` |
| `scope` | all kinds; `jobs` and `reactions` `open`, `activity` `none` |
| `max_concurrent_syncs`, `max_concurrent_tasks`, `max_concurrent_requests` | 4, 4, 8 |
| `max_concurrent_syncs_per_server`, `max_concurrent_requests_per_server` | 3, 6 |
| `issue_batch_size`, `merge_request_batch_size` | 50, 20 |
| `full_listing_hours` | 24 |
| `full_listing_hours_by_kind` | none; for example `{ releases = 12, labels = 168 }` |
| `gone_project_hours` | 24 |
| `refresh_open_hours`, `refresh_finished_days` | 24, 30 |
| `sync_deadline_minutes` | 360 |
| `response_compression` | `gzip` |
| `response_dir`, `response_max_age_days`, `telemetry_dir` | none |

### Points to Check During Implementation

- Batch time with a token, and on a self-hosted server
- The batches on a CE server; the fields were checked in GitLab's source, not on a running server
- That deleting a comment and adding a reaction leave `updated_at` unchanged; both are read from GitLab's source, not measured
- The first version in which GitLab's REST list of branches can be sorted by date; 18.4 sorts by name only

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
- **Reference gear**: [GitHub Mirror DESIGN](../../github-mirror/docs/DESIGN.md)
- **Epic**: [gears-rust#6755](https://github.com/constructorfabric/gears-rust/issues/6755)
