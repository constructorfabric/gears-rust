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
  - [Configuration](#configuration)
  - [Points to Check During Implementation](#points-to-check-during-implementation)
- [5. Traceability](#5-traceability)

<!-- /toc -->

## 1. Architecture Overview

### 1.1 Architectural Vision

GitLab Mirror keeps a copy of GitLab projects for each tenant and serves it. A tenant names a connection and a project; the gear queues a sync, reads the project's lists, reads the details of what changed, and writes everything to its own `glm_` tables. Reads never call GitLab.

The gear has the same structure as [GitHub Mirror](../../github-mirror/docs/DESIGN.md): a ToolKit gear in the DDD-light layout, a sync made of small tasks, a queue in memory, and state in the database that lets a stopped sync continue. This document describes in full only what differs. Where it says "as in GitHub Mirror", that design applies with GitLab's names.

Three facts about GitLab shape the design:

| GitLab fact | Consequence | Section |
|---|---|---|
| Comments can be listed only per item | Comments are read through GraphQL, many items per request | [3.8.1](#381-reading-comments-in-batches) |
| An unchanged page (`304`) still costs a request, and `updated_at` misses some changes | The gear asks only for changed items, and reads recently changed items once more | [3.8.2](#382-change-detection) |
| Issues and merge requests are numbered separately | Every key and every reference to an item holds its type | [3.8.3](#383-item-identity) |

The numbers in this document were measured without a token on the public project `gitlab-org/cli` on gitlab.com in December 2026.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|---|---|
| `cpt-cf-gitlab-mirror-fr-connection` | `glm_connections`; every table has `connection_id` in its key |
| `cpt-cf-gitlab-mirror-fr-allowed-servers` | `allowed_servers` in the configuration, checked when a connection is saved and again before each sync; see [Security](#security) |
| `cpt-cf-gitlab-mirror-fr-session-init` | A check before Discovery reads the token's scopes and the server's version |
| `cpt-cf-gitlab-mirror-fr-session-resume` | `glm_project_sync_status` stays `in_progress` until a run completes; resume queues those projects again |
| `cpt-cf-gitlab-mirror-fr-sync-deadline` | `sync_deadline_minutes` cancels the run in order |
| `cpt-cf-gitlab-mirror-fr-idempotent` | Every write is an upsert on tenant, connection and GitLab id |
| `cpt-cf-gitlab-mirror-fr-sync-scope` | `ScopeConfig`: object kinds, plus `jobs`, `reactions` and `activity` as `all`, `open` or `none` |
| `cpt-cf-gitlab-mirror-fr-project-discovery` | Discovery reads `/projects/:id` by path and stores the numeric id; later syncs use the id |
| `cpt-cf-gitlab-mirror-fr-issue-refinement` | Issue batches of 50 through GraphQL; see [3.8.1](#381-reading-comments-in-batches) |
| `cpt-cf-gitlab-mirror-fr-mr-refinement` | Merge request batches of 20 through GraphQL, and one REST call per merge request for its diffs |
| `cpt-cf-gitlab-mirror-fr-commit-ci-refinement` | Commits through GraphQL, diffs and statuses through REST; pipelines and jobs through REST |
| `cpt-cf-gitlab-mirror-fr-contributor-derivation` | Built from stored rows at the end of a run |
| `cpt-cf-gitlab-mirror-fr-sync-order` | Task priorities; `opened` and `locked` count as open, `merged` and `closed` as finished |
| `cpt-cf-gitlab-mirror-fr-cost-efficiency` | Lists filtered by `updated_after`, batches, stored validators; see [Request Budget](#request-budget) |
| `cpt-cf-gitlab-mirror-fr-change-detection` | The settle rule of [3.8.2](#382-change-detection) |
| `cpt-cf-gitlab-mirror-fr-rate-limit` | One controller per server and token; see [3.8.5](#385-rate-limits) |
| `cpt-cf-gitlab-mirror-fr-memory-efficiency` | Page-by-page writes; the queue stops taking list pages at 10,000 waiting tasks |
| `cpt-cf-gitlab-mirror-fr-parallel-fetch` | `max_concurrent_syncs`, `max_concurrent_tasks`, `max_concurrent_requests` |
| `cpt-cf-gitlab-mirror-fr-stale-refresh` | A refresh interval per kind and state; see [3.8.2](#382-change-detection) |
| `cpt-cf-gitlab-mirror-fr-completeness-check` | `commitCount` and `fileCount` against stored rows; lists end at "no next page"; at most 3 repairs |
| `cpt-cf-gitlab-mirror-fr-removed-items` | The full listing of [3.8.4](#384-full-listing-and-removed-items) |
| `cpt-cf-gitlab-mirror-fr-raw-storage` | `ResponseStore`, always per tenant and connection |
| `cpt-cf-gitlab-mirror-fr-normalized-storage` | One table per kind; see [3.8.3](#383-item-identity) |
| `cpt-cf-gitlab-mirror-fr-multi-db` | SeaORM with migrations for PostgreSQL, MariaDB and SQLite |
| `cpt-cf-gitlab-mirror-fr-persistence-plugins` | `ResponseStore` has a database and a file implementation |
| `cpt-cf-gitlab-mirror-fr-gitlab-api` | Routes under `/gitlab-mirror/{connection}/api/v4` |
| `cpt-cf-gitlab-mirror-fr-extended-api` | Routes under `/gitlab-mirror/v1` |
| `cpt-cf-gitlab-mirror-fr-multi-tenancy` | `tenant_id` in every table, added to every query by the secure ORM |
| `cpt-cf-gitlab-mirror-fr-access-control` | Policy check per operation; `PRIVATE-TOKEN` from callers is dropped unread |
| `cpt-cf-gitlab-mirror-fr-confidential-data` | Server-side filter plus `ContentFilter`; see [3.8.6](#386-confidential-data) |
| `cpt-cf-gitlab-mirror-fr-public-api` | `Service` in Rust, and `GitlabMirrorClientV1` in the SDK |
| `cpt-cf-gitlab-mirror-fr-env-independence` | Settings come only from the gear's config; only the CLI crate reads the environment |
| `cpt-cf-gitlab-mirror-fr-logging` | `tracing` spans that carry the session id |
| `cpt-cf-gitlab-mirror-fr-log-redaction` | One redaction function that every logged URL, header and error passes through |
| `cpt-cf-gitlab-mirror-fr-sync-summary` | `SyncSummary`, stored as the session's `summary_json` |
| `cpt-cf-gitlab-mirror-fr-progress` | Weighted phases, written with the heartbeat |
| `cpt-cf-gitlab-mirror-fr-telemetry` | Totals per session, and one JSON line per request when a file is configured |
| `cpt-cf-gitlab-mirror-fr-cli-crate` | `gitlab-mirror-cli` starts the gear in its own process |
| `cpt-cf-gitlab-mirror-fr-cli-sync` | Maps to the same `Service` call as the REST route |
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
| `cpt-cf-gitlab-mirror-nfr-memory-efficiency` | `GitlabClient`, queue | Page-by-page writes; 64 MiB cap per response; bounded queue | Memory measured on a generated project of 150,000 items |
| `cpt-cf-gitlab-mirror-nfr-code-coverage` | CI | A coverage job with `--fail-under-lines 85`, copied from GitHub Mirror | The CI job itself |
| `cpt-cf-gitlab-mirror-nfr-security` | Connections, `ContentFilter`, storage | Tokens only in the credential store; nothing shared between tenants | Tests that search all output for a known token, and tests with two tenants |
| `cpt-cf-gitlab-mirror-nfr-parallel-sync` | `SyncPoolRunner` | One queue per tenant, served in turn | Timed run of 10 projects against a fake server |
| `cpt-cf-gitlab-mirror-nfr-data-governance` | `ContentFilter`, `Service` | Deletion per project, connection and tenant; erasure of a person; maximum age of raw responses | Test that searches the database and raw responses after an erasure |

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

Data that must not be kept is removed before the first write, raw responses included. Nothing relies on a filter at read time.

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

#### Tenant Isolation in Storage

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-tenant-isolation`

Every table has `tenant_id`, and every query goes through the secure ORM with the caller's `AccessScope`. There is no shared part for public projects, unlike in GitHub Mirror.

#### Limits of GitLab's GraphQL API

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-graphql-limits`

A query may have a complexity of at most 250 with a token (200 without), may run for at most 30 seconds, may be at most 10,000 characters long, and returns at most 100 items per list. Self-hosted servers can set other values.

#### Limits of GitLab's REST Paging

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-rest-paging`

Page numbers work only up to 50,000 rows on gitlab.com, and merge requests and pipelines have no other REST paging. A longer list is read in parts: when a walk reaches row 40,000, it starts again at page 1 with `updated_before` set to the oldest `updated_at` seen.

#### Storage Engines

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-constraint-storage-engines`

SeaORM through toolkit-db, with migrations for SQLite, PostgreSQL and MariaDB. Tables start with `glm_`, because GitHub Mirror uses `gm_` and both gears may share a database.

## 3. Technical Architecture

### 3.1 Domain Model

| Type | What it is |
|---|---|
| `Connection` | Name, server URL, secret name, `include_confidential` |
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

Takes queued syncs, keeps one queue per tenant, serves tenants in turn and runs up to `max_concurrent_syncs` at once.

#### ProjectPhaseRunner

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-project-phase-runner`

Takes one project through the phases. Hands out tasks by priority, in turn from three lanes: merge requests, issues, everything else.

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

REST and GraphQL calls to one server with one token: paging, retries, validators and the response size cap. Follows links and redirects only on the connection's own host.

#### RateController

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-rate-controller`

Decides when a request may start. One controller exists for each pair of server and token, so two connections with the same token share it.

#### ContentFilter

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-content-filter`

Every GitLab answer passes through it before anything is stored. It removes confidential issues and internal notes when the connection does not include them, and removes erased people. It has no access to the database other than the list of erased people.

#### ResponseStore

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-component-response-store`

Keeps raw responses, compressed, in `glm_responses` or in files, always under one tenant and one connection. It stores what `ContentFilter` let through, and the hash is computed over that.

### 3.3 API Contracts

#### GitLab-Shaped API

- **Interface**: `cpt-cf-gitlab-mirror-interface-gitlab-rest`
- **Contracts**: `cpt-cf-gitlab-mirror-contract-mirror-api`
- **Technology**: REST, `/gitlab-mirror/{connection}/api/v4/...`

The endpoint families are listed in `cpt-cf-gitlab-mirror-fr-gitlab-api`. Rules for all of them:

- `{id}` accepts `278964` and `group%2Fsubgroup%2Fproject`. The route matches the encoded path as one segment, so a proxy in front of the gear must not decode `%2F`.
- Paging takes `page` and `per_page` (at most 100) and answers with `Link`, `x-page`, `x-per-page`, `x-next-page`, `x-prev-page`, `x-total` and `x-total-pages`.
- Errors have GitLab's body, for example `{"message":"404 Project Not Found"}`.
- An unknown or unsupported query parameter answers `400` with its name.

Fields that GraphQL does not return are rebuilt from what it does return:

| REST field of a comment | Where it comes from |
|---|---|
| `id` = `4558400597` | The number at the end of `gid://gitlab/Note/4558400597` |
| `type` = `DiscussionNote`, `DiffNote` or `null` | The type name inside the same id: `gid://gitlab/DiscussionNote/...`; `Note` becomes `null` |
| discussion `id` | The end of `gid://gitlab/Discussion/0de0701d...` |
| `individual_note` | `true` when the discussion's `replyId` contains `IndividualNoteDiscussion` |
| `noteable_type`, `noteable_id`, `noteable_iid` | The item the batch was read for |

**Known gap**: GraphQL does not return `position.line_range`, the start and end of a comment on several lines. The mirror leaves this field out; `new_line` and `old_line` are present.

#### Gear API

- **Interface**: `cpt-cf-gitlab-mirror-interface-extended-rest`
- **Contracts**: `cpt-cf-gitlab-mirror-contract-mirror-api`
- **Technology**: REST, `/gitlab-mirror/v1/...`, with the platform's error body

| Method and path | What it does |
|---|---|
| `GET /connections`, `POST /connections` | List and create connections |
| `GET`, `PATCH`, `DELETE /connections/{connection}` | Read, change or delete one, with all its data |
| `POST /connections/{connection}/projects/{id}/sync` | Queue a sync; `202` with the session id. The same request again joins the running sync; one with other settings gets `409` |
| `DELETE /connections/{connection}/projects/{id}` | Delete everything stored for a project |
| `POST /sync/resume` | Queue every project that is still `in_progress` |
| `GET /sync-status` | Per project: last run, result, time |
| `GET /sessions`, `GET /sessions/{id}` | Sessions with progress, summary and telemetry |
| `POST /people/erase` | Erase one person by GitLab account or email |

#### SDK

- **Interface**: `cpt-cf-gitlab-mirror-interface-sdk`
- **Technology**: Rust trait `GitlabMirrorClientV1`, resolved from `ClientHub`

First version: `list_connections`, `list_projects`, `sync_project`, `sync_status`, and reads of issues, merge requests, discussions and pipelines. A read of one item takes an `ItemRef`.

### 3.4 Internal Dependencies

| Dependency | Interface Used | Purpose |
|---|---|---|
| credstore | `credstore-sdk` | Reads the token of a connection as the caller |
| authn-resolver, authz-resolver, tenant-resolver | SDK clients | Who calls, what they may do, which tenants they see |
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
    loop every 100 merge requests, then every 100 issues
        W->>G: GET /projects/278964/merge_requests?page=n
        W->>W: store rows, queue batches
    end
    loop every 20 merge requests or 50 issues
        W->>G: GraphQL: discussions, approvals, commits, pipelines
        W->>W: filter, store
    end
    W->>G: GET diffs, one call per merge request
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

#### Table: glm_connections

**ID**: `cpt-cf-gitlab-mirror-dbtable-connections`

| Column | Description |
|---|---|
| `tenant_id`, `id` | Primary key |
| `name` | Unique inside the tenant; part of the URL |
| `server_url` | Base URL; cannot change once a project was synced |
| `credential_key` | Name of the secret in the credential store |
| `include_confidential` | `false` by default |

#### Table: glm_projects

**ID**: `cpt-cf-gitlab-mirror-dbtable-projects`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id` | Primary key |
| `path_with_namespace` | Current full path; updated when the project moves |
| `namespace_id`, `namespace_path` | For lists by group |
| `visibility`, `default_branch`, `data_json` | From GitLab; `data_json` holds the REST object |
| `last_full_listing_at` | When the last full listing completed |

#### Table: glm_issues and glm_merge_requests

**ID**: `cpt-cf-gitlab-mirror-dbtable-items`

Two tables with the same base columns; merge requests also have branches, approval and merge status columns.

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `iid` | Primary key |
| `id` | GitLab's id, unique on the server; unique index with tenant and connection |
| `state`, `created_at`, `updated_at`, `closed_at` | For filters and order |
| `confidential` | Issues only |
| `data_json` | The REST object, served as it is |
| `extracted_at` | When the row was read |

#### Table: glm_notes

**ID**: `cpt-cf-gitlab-mirror-dbtable-notes`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `id` | Primary key; a note id is unique on the server |
| `project_id`, `item_type`, `item_iid` | The item it belongs to; `item_type` is `issue`, `merge_request` or `commit`; for a commit, `item_sha` is set instead of `item_iid` |
| `discussion_id`, `note_type`, `system`, `internal` | GitLab's grouping and marks |
| `body`, `author_id`, `created_at`, `updated_at`, `position_json`, `resolved` | Content |

**Example**: the comments of issue 1330 and of merge request 1330 differ only in `item_type`:

| project_id | item_type | item_iid | id |
|---|---|---|---|
| 34675721 | `issue` | 1330 | 901 |
| 34675721 | `merge_request` | 1330 | 902 |

#### Table: glm_item_marks

**ID**: `cpt-cf-gitlab-mirror-dbtable-item-marks`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `item_type`, `iid` | Primary key |
| `updated_at` | The item's `updated_at` when it was last read |
| `stated_notes_count` | `user_notes_count` at that time |
| `read_at` | When its details were read, by GitLab's clock |
| `status` | `pending` until all details are stored, then `complete` |

#### Table: glm_sync_marks

**ID**: `cpt-cf-gitlab-mirror-dbtable-sync-marks`

| Column | Description |
|---|---|
| `tenant_id`, `connection_id`, `project_id`, `family` | Primary key |
| `newest_updated_at` | Newest `updated_at` of the last complete walk |
| `page1_etag`, `last_head_sha` | For lists without a date filter, and for commits |

#### Sync State Tables

`glm_sync_sessions`, `glm_project_sync_status` and `glm_active_syncs` have the columns of GitHub Mirror's `gm_sync_sessions`, `gm_repo_sync_status` and `gm_active_syncs`, with `connection_id` and `project_id` in place of the repository name.

#### Raw Responses

`glm_responses` has the columns of GitHub Mirror's `gm_http_cache`, with `connection_id` in the key. The key is computed from method, URL and, for GraphQL, the query and its variables.

#### Table: glm_erased_people

**ID**: `cpt-cf-gitlab-mirror-dbtable-erased-people`

| Column | Description |
|---|---|
| `tenant_id`, `person_hash` | Primary key; a keyed hash of the GitLab user id, account name or email |
| `erased_at` | When |

#### Other Mirrored Tables

`glm_discussions`, `glm_approvals`, `glm_merge_request_commits`, `glm_merge_request_files`, `glm_reactions`, `glm_activity_events`, `glm_commits`, `glm_commit_files`, `glm_commit_statuses`, `glm_branches`, `glm_tags`, `glm_releases`, `glm_labels`, `glm_milestones`, `glm_pipelines`, `glm_jobs`, `glm_deployments`, `glm_contributors`. Each has `tenant_id`, `connection_id` and `project_id` in its key and an `extracted_at` time. Tables of things that hang on an issue or a merge request have `item_type` and `item_iid`.

#### Migrations

The first migration creates all tables. Later migrations only add to tables that hold rows, and each has a `down()`.

### 3.8 Core Algorithms

#### 3.8.1 Reading Comments in Batches

GitLab has no list of all comments of a project: `/projects/:id/notes` answers `404`. Over REST, 5,000 merge requests need 5,000 requests for their comments alone. Through GraphQL one request reads the comments of many items.

A batch names its items by number and asks for everything that hangs on them:

```graphql
query($path: ID!, $iids: [String!]) {
  queryComplexity { score limit }
  project(fullPath: $path) {
    mergeRequests(iids: $iids, first: 20) {
      nodes {
        id iid
        discussions(first: 100) {
          pageInfo { hasNextPage endCursor }
          nodes {
            id replyId
            notes(first: 100) {
              pageInfo { hasNextPage endCursor }
              nodes { id body system internal createdAt updatedAt author { id username name } }
            }
          }
        }
        approvedBy(first: 100) { nodes { id username } }
        commits(first: 100) { pageInfo { hasNextPage endCursor } nodes { sha authorName authorEmail author { id username } } }
        pipelines(first: 20) { nodes { id iid status ref sha } }
        commitCount
        diffHeadSha
        diffStatsSummary { fileCount }
      }
    }
  }
}
```

Measured, unauthenticated:

| Batch | Complexity (limit 200, or 250 with a token) | Time |
|---|---|---|
| 100 issues with 1,467 comments | 98 | not measured |
| 20 merge requests with discussions only | 61 | 10 s |
| 50 merge requests with discussions only | 76 | 20 s |
| 20 merge requests with discussions, approvals, commits and pipelines | 113 | 9 s |

Rules:

1. **Batch size**: 50 issues or 20 merge requests. Time sets this size, not complexity: GitLab stops a query after 30 seconds.
2. **Too slow or too complex**: a batch that times out or is refused for its complexity is cut in half and sent again, down to one item. The smaller size stays for the rest of the run.
3. **Longer lists**: when an inner list has `hasNextPage`, a query for that one item continues from `endCursor`. In the measured data 1 of 100 issues and 2 of 20 merge requests needed it.
4. **Fallback**: when one item alone still fails, its comments are read through REST, `/merge_requests/:iid/discussions`.
5. **Completeness**: an item is `complete` only when every inner list was read to its end.
6. **Diffs**: the changed files of a merge request are read through REST, one call each, and only when `diffHeadSha` differs from the stored one.

Emoji reactions are read through REST for the items their scope covers, because GraphQL does not return a reaction's `id`. State, label and milestone events are also read through REST, only when the `activity` scope asks for them.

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

**The listing.** A sync asks for items with `updated_after` set to the newest `updated_at` of the last complete walk minus 5 minutes, newest first. The mark moves only when the walk and all its details are finished.

**The gate.** A listed item has its details read when one of these is true:

1. it is new, or its `updated_at` differs from the stored one
2. **it is not settled**: it was last read less than 90 seconds after its `updated_at`. After 60 seconds every new comment moves `updated_at` again; 30 seconds more cover delays
3. its last read did not complete
4. its stated comment count differs from the one stored at the last read
5. the run is forced

Times are compared by GitLab's clock, taken from the `Date` header of its answers, so a wrong clock on the mirror's host does no harm.

In the example, the issue was read 21 seconds after its `updated_at`, so it is not settled and the next sync reads it again.

**Refresh.** Some changes leave no sign in any list. So each sync also reads the details of stored items whose last read is older than the refresh interval, found in `glm_item_marks` without a request:

| Kind | Open or running | Finished |
|---|---|---|
| Issue, merge request | 24 hours | 30 days, spread by number so that about 1/30 is due each day |
| Pipeline | every sync | never |

The intervals are configurable. Reactions of an item are read whenever its details are.

**Pipelines of a merge request.** A pipeline that finishes changes the merge status of its merge request but not its `updated_at`. When a listed pipeline has the ref `refs/merge-requests/42/head` or `refs/merge-requests/42/merge`, merge request 42 is read again if it is open.

**Lists without a date filter.** Labels, branches and tags have none. Their first page is read with its stored `ETag`; on `304` the rest is skipped until the next full listing. Branches and tags are asked newest first. Milestones, releases, pipelines and deployments have `updated_after` and are treated like issues.

**Commits.** The sync compares the default branch's head with the stored one. When it moved, `GET /repository/compare?from=<old>&to=<new>` gives the commits in between, whatever their dates. When the old head is gone after a force push, the whole list is read again.

#### 3.8.3 Item Identity

| Level | Identity | Why |
|---|---|---|
| Server | `connection_id` | gitlab.com and a company's server can both have project 5 |
| Project | the numeric `project_id` | The path changes when a project is renamed or moved |
| Issue, merge request | project, **type** and `iid` | Issue 1330 and merge request 1330 both exist |
| Comment, pipeline, job | GitLab's `id` | Unique on the server |
| What hangs on an item | the item's type and `iid`, next to its own id | A comment has to say which 1330 it belongs to |

GitLab's own `id` is stored as well and served unchanged. It is not the key of issues and merge requests, because clients and GraphQL batches address them by `iid`.

A caller who gives a path is answered through `glm_projects.path_with_namespace`. When a sync by path gets a project whose id is already stored under another path, the stored path is updated and the data stays.

#### 3.8.4 Full Listing and Removed Items

`updated_after` never shows what was deleted. When `last_full_listing_at` is older than `full_listing_hours` (default 24), the sync also reads the numbers of all issues and merge requests:

```graphql
issues(first: 100, sort: CREATED_ASC, after: $a) { pageInfo { hasNextPage endCursor } nodes { iid updatedAt userNotesCount } }
mergeRequests(first: 100, sort: CREATED_ASC, after: $b) { pageInfo { hasNextPage endCursor } nodes { iid updatedAt userNotesCount } }
```

Both lists fit in one request (complexity 44, 0.8 seconds), so a project with 10,000 issues and 5,000 merge requests needs 100 requests. The order is by creation date, which never changes, and paging is by cursor, so an item that changes during the walk is not skipped.

1. A listed item goes through the change gate. This finds deleted comments, whose count changed without a new `updated_at`.
2. A stored item that was not listed is asked for once more by number, in batches of 100. Only items GitLab still does not return are deleted, with everything that hangs on them.
3. A walk that did not reach the end deletes nothing, and `last_full_listing_at` stays.

The same run also reads labels, branches and tags to the end and removes what is gone. Commits that a force push removed stay stored.

#### 3.8.5 Rate Limits

`RateController` keeps one budget for each value of `RateLimit-Name`, because GitLab can apply several limits to one token, for example one per minute and one per hour. Nothing about plans or numbers is built in.

| Situation | Behaviour |
|---|---|
| Answer has `RateLimit-*` headers | The budget is updated. When less than 10% is left, new requests wait until `RateLimit-Reset` |
| Answer has no such headers | No budget; only `max_concurrent_requests` applies |
| `429` | All requests of that server and token wait for `Retry-After`, or 60 seconds when it is missing. The number of parallel requests is halved and grows back slowly |
| `5xx`, timeout, broken connection | 3 retries, starting at 2 seconds |

`max_concurrent_requests` (default 8) counts across all syncs and servers and is always on.

#### 3.8.6 Confidential Data

With `include_confidential` off:

1. REST lists of issues are asked with `confidential=false`, and GraphQL with `confidential: false`, so confidential issues do not reach the gear.
2. One extra GraphQL request per sync asks for the numbers of issues with `confidential: true` that changed since the last sync. Mirrored issues with these numbers are deleted. The answer holds only numbers and is not stored.
3. When the token cannot see the issue, step 2 does not list it. The next full listing no longer finds it and deletes it.
4. GitLab has no filter for internal notes. `ContentFilter` drops notes with `internal: true` before the raw response and the rows are written.

Turning the switch off deletes confidential issues, internal notes and the connection's raw responses at once, in the same transaction as the change.

#### 3.8.7 Erasing a Person

`POST /people/erase` replaces the person's account, name and email in all item tables with a fixed placeholder, replaces `@account`, the name and the email inside texts, and deletes the raw responses that contain them. The keyed hash in `glm_erased_people` lets `ContentFilter` do the same with later answers from GitLab, so the person does not come back. The list holds no readable name or email.

#### 3.8.8 Scheduling, Deadline and Liveness

As in GitHub Mirror: one task queue per run, priorities, three lanes, one running sync per project across all processes (`glm_active_syncs`), a heartbeat every 2 seconds, and a session without a heartbeat for 5 minutes set to `interrupted`.

## 4. Additional context

### Sync Phases

| Phase | Tasks | Share of progress |
|---|---|---|
| 1. Check and Discovery | token scopes, server version, project | 2% |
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

Estimated requests for a project with 10,000 issues (1,500 open) and 5,000 merge requests (300 open), without commits, jobs and reactions:

| | First sync | Repeat sync, nothing changed | Daily sync with full listing and refresh |
|---|---|---|---|
| Token, version, project | 3 | 3 | 3 |
| Issue and merge request lists | 150 | 3 | 103 |
| Details in batches | 450 | 0 | about 60 |
| Diffs of merge requests | 5,000 | 0 | 0 |
| Other lists | about 20 | 8 | about 20 |
| **Total** | **about 5,600** | **about 14** | **about 185** |

Both repeat columns are under the 10% that `cpt-cf-gitlab-mirror-fr-cost-efficiency` allows. With REST only, the first sync would need about 35,000 requests: one per issue for its comments, and five per merge request.

### Security

- `allowed_servers` holds host names; the default is `gitlab.com` only. A connection to another host is refused. The host is checked again before each sync, so removing it from the list stops its syncs.
- The token is sent only to the connection's host and only over HTTPS, or to a loopback address. Redirects to another host are not followed.
- A read the caller is not allowed to make answers `404`, so it does not reveal that a project exists.
- Error texts from GitLab pass the redaction function before they are stored in a session.

### Configuration

| Setting | Default |
|---|---|
| `allowed_servers` | `["gitlab.com"]` |
| `rest.enabled` | `true` |
| `scope` | all kinds; `jobs` and `reactions` `open`, `activity` `none` |
| `max_concurrent_syncs`, `max_concurrent_tasks`, `max_concurrent_requests` | 4, 4, 8 |
| `issue_batch_size`, `merge_request_batch_size` | 50, 20 |
| `full_listing_hours` | 24 |
| `refresh_open_hours`, `refresh_finished_days` | 24, 30 |
| `sync_deadline_minutes` | 360 |
| `response_compression` | `gzip` |
| `response_dir`, `response_max_age_days`, `telemetry_dir` | none |

### Points to Check During Implementation

- Batch time with a token, and on a self-hosted server
- That deleting a comment and adding a reaction leave `updated_at` unchanged; both are read from GitLab's source, not measured
- That lint DE0801, which wants the version at the start of a path, gets the same documented exception for the GitLab-shaped routes that GitHub Mirror has for its GitHub-shaped ones

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **Reference gear**: [GitHub Mirror DESIGN](../../github-mirror/docs/DESIGN.md)
- **Epic**: [gears-rust#6755](https://github.com/constructorfabric/gears-rust/issues/6755)
