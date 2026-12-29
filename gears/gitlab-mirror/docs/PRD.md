---
description: "Product requirements for the gitlab-mirror gear: sync GitLab projects into a local, tenant-scoped store and serve them through a GitLab-shaped REST API, an SDK and a CLI."
---

# PRD — GitLab Mirror

<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Glossary](#14-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
  - [3.1 Gear-Specific Environment Constraints](#31-gear-specific-environment-constraints)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
  - [4.3 Deferred to a Later Version](#43-deferred-to-a-later-version)
- [5. Functional Requirements](#5-functional-requirements)
  - [5.1 Connections](#51-connections)
  - [5.2 Synchronization Engine](#52-synchronization-engine)
  - [5.3 Entity Coverage](#53-entity-coverage)
  - [5.4 Synchronization Quality Attributes](#54-synchronization-quality-attributes)
  - [5.5 Completeness](#55-completeness)
  - [5.6 Storage and Persistence](#56-storage-and-persistence)
  - [5.7 REST API](#57-rest-api)
  - [5.8 Multi-Tenancy and Access Control](#58-multi-tenancy-and-access-control)
  - [5.9 Public Library API](#59-public-library-api)
  - [5.10 Logging, Summary and Telemetry](#510-logging-summary-and-telemetry)
  - [5.11 CLI Tool](#511-cli-tool)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [First Sync of a Project](#first-sync-of-a-project)
  - [Repeat Sync](#repeat-sync)
  - [Dashboard Reads from the Mirror](#dashboard-reads-from-the-mirror)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

**GitLab Mirror** is a CF/Gears gear that keeps a local copy of GitLab project data (issues, merge requests, discussions, commits, pipelines) and serves that copy. Clients read from the mirror instead of GitLab, so their reads never spend GitLab's rate limits and keep working when GitLab is down.

It does for GitLab what the [GitHub Mirror](../../github-mirror/docs/PRD.md) gear does for GitHub. It works with gitlab.com and with self-hosted GitLab servers, and it runs in two modes: as a gear inside the CF/Gears runtime with a REST API, and as a standalone CLI tool.

### 1.2 Background / Problem Statement

Tools that read a lot of GitLab data meet four problems:

1. **Rate limits.** GitLab.com limits requests per user, and the limit depends on the plan (5,000 an hour on Free). A self-hosted server sets its own limits. Dashboards and analytics use them up quickly.
2. **Dependency on GitLab being up.** When the GitLab server is down or slow, every tool that reads from it stops.
3. **Reading comments is expensive.** GitLab has no project-wide list of comments. Over REST, a client has to ask for the comments of each issue and each merge request separately.
4. **Many servers.** A company often uses gitlab.com and one or more servers of its own. Each has its own address, tokens, project ids and limits, and no GitLab API answers a question across them.

A local copy that is updated in small steps and served in GitLab's own format solves the first three for every reader at once, and gives one place to read from for the fourth.

### 1.3 Goals (Business Outcomes)

- Let any number of readers use GitLab data without spending GitLab's rate limit: a read from the mirror makes zero GitLab requests
- Keep the copy cheap to maintain: a repeat sync of an unchanged project with 1,000 or more merge requests uses at least 90% fewer requests than the first sync
- Let programs written for GitLab's REST API read from the mirror by changing only the base URL and the credentials
- Support gitlab.com and self-hosted servers side by side in one tenant
- Never show one tenant's GitLab data to another tenant

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Project | A GitLab repository together with its issues, merge requests and pipelines; GitHub calls it a repository |
| Project Path | The full path of a project with all its groups, for example `group/subgroup/project`; GitLab allows up to 20 levels of groups |
| Connection | A named link from a tenant to one GitLab server: the server's base URL and the credential to read it with |
| `id` and `iid` | GitLab's two numbers for an item: `id` is unique on the whole server, `iid` is unique inside one project and is the number people see (`#42`, `!42`) |
| Merge Request | A proposed change to be merged; GitHub calls it a pull request |
| Note | One comment in GitLab |
| Discussion | A comment together with its replies, as GitLab groups them |
| System Note | A note that GitLab writes by itself, for example "changed the milestone" |
| Activity Events | System notes plus GitLab's state, label and milestone events; together they replace GitHub's timeline |
| Synchronization Session | One run of the sync for one project, with its settings, progress and result |
| Conditional Request | A request that sends back a stored `ETag`; GitLab answers `304` when nothing changed |
| Full Listing | Reading a list from the first to the last page, instead of only the items changed since the last sync |

## 2. Actors

### 2.1 Human Actors

#### API Consumer

**ID**: `cpt-cf-gitlab-mirror-actor-api-consumer`

- **Role**: A developer or tool owner who reads project data from the mirror's REST API instead of GitLab.
- **Needs**: Fast reads that spend no GitLab quota, in GitLab's own format.

#### Library Consumer

**ID**: `cpt-cf-gitlab-mirror-actor-lib-consumer`

- **Role**: A Rust developer who starts syncs and reads mirrored data from another gear or program.
- **Needs**: A stable, typed, async API that takes all its settings from the caller.

#### CLI Operator

**ID**: `cpt-cf-gitlab-mirror-actor-cli-operator`

- **Role**: A person who runs the CLI to sync projects, look at local data and check the state of a sync.
- **Needs**: Commands that accept a project path and a server URL, with output for people and for programs.

#### Platform Administrator

**ID**: `cpt-cf-gitlab-mirror-actor-platform-admin`

- **Role**: A person who runs the gear for several tenants: allows GitLab servers, manages connections and access, and watches the health of syncs.
- **Needs**: Control over which servers the gear is allowed to call, and clear reasons when a sync fails.

### 2.2 System Actors

#### GitLab REST API

**ID**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`

- **Role**: The REST API (`/api/v4`) of a GitLab server. Main source of lists and item details.

#### GitLab GraphQL API

**ID**: `cpt-cf-gitlab-mirror-actor-gitlab-graphql`

- **Role**: The GraphQL API (`/api/graphql`) of the same server. Source of data that REST returns only one item at a time, above all comments.

#### Storage Backend

**ID**: `cpt-cf-gitlab-mirror-actor-storage-backend`

- **Role**: The database (PostgreSQL, MariaDB or SQLite) that holds mirrored items, sessions and connections.

#### Filesystem Cache

**ID**: `cpt-cf-gitlab-mirror-actor-filesystem-cache`

- **Role**: A local folder that holds raw GitLab responses when the deployment chooses files over the database.

#### Downstream API Client

**ID**: `cpt-cf-gitlab-mirror-actor-downstream-client`

- **Role**: A program (dashboard, analytics tool, Studio) that reads from the mirror's REST API.

## 3. Operational Concept & Environment

> **Note**: Runtime, OS, architecture, lifecycle policy and gear integration patterns are defined in this repository's foundational documents: the [architecture manifest](../../../docs/ARCHITECTURE_MANIFEST.md) and [guidelines/](../../../guidelines/). This section lists only this gear's own constraints.

### 3.1 Gear-Specific Environment Constraints

- Needs network access to every GitLab server that a connection names
- Needs a GitLab access token with the `read_api` scope for every connection; personal, project and group access tokens are accepted
- Supports GitLab 18.4 and newer, the first version whose GraphQL API lists a project's commits
- Runs in two modes: as a gear inside the CF/Gears runtime, and as a standalone CLI tool from its own crate
- Needs write access to the cache folder only when the filesystem cache is chosen

## 4. Scope

### 4.1 In Scope

- Named connections to gitlab.com and to self-hosted GitLab servers, several per tenant
- Sync of projects at any group depth: project metadata, issues, merge requests, discussions and notes, approvals, activity events, emoji reactions, commits with changed files, comments and statuses, branches, tags, releases, milestones, labels, pipelines, jobs and deployments
- A list of contributors built from data already read
- Repeat syncs that read only what changed, and removal of items that no longer exist in GitLab
- A REST API with GitLab's own addresses, fields and ids
- A small REST API of the gear's own for connections, syncs, sync status, sessions and telemetry
- An SDK for other gears, a Rust library and a CLI
- Tenant isolation and access control
- Raw response storage in the database or in files

### 4.2 Out of Scope

- **Security alerts**: vulnerabilities, dependency and code-scanning findings are not mirrored; GitLab offers them only on the Ultimate plan
- Repository content: cloning, source files and code analysis
- Epics, iterations and other group-level planning items
- User profiles and group membership
- GitLab sign-in through OAuth, and CI job tokens
- Syncing without a token
- Receiving GitLab webhooks
- A GraphQL API for the mirror's own clients
- A web interface
- Spreading one project's sync over several nodes

### 4.3 Deferred to a Later Version

These are useful but not part of the first version. None of them is built in GitHub Mirror either.

| Capability | Why it waits | What it will need |
|---|---|---|
| Write-back: merge a merge request, comment, set reviewers and labels, open or close issues | The first version only reads | A token with the `api` scope, which can change and merge things in customers' projects, and a durable queue |
| Token pool: spread requests over several tokens | GitLab.com's limits are per user, so more tokens of one user add nothing. Different users see different data, so the copy would depend on which token was used. GitLab.com also plans a limit per top-level group that more users would not get around | A check of GitLab's terms, the owners' consent, and one tenant per pool |
| State change events | No consumer yet | The `event-broker` gear |
| Python bindings | No consumer yet | The 90% combined coverage target in `cpt-cf-gitlab-mirror-nfr-code-coverage` |
| Extra reads: contributor activity across projects, changes since a given extraction time over REST | GitLab's own cross-project lists cover the main need | Demand from a consumer |

## 5. Functional Requirements

> **Testing strategy**: All requirements are verified by automated tests (unit, integration, end-to-end) unless stated otherwise.

### 5.1 Connections

#### Named Connections

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-connection`

A tenant **MUST** be able to have several connections, each with a name, the base URL of one GitLab server, and a reference to a credential in the credential store. Connections **MUST** be created, listed, changed and deleted through the gear's REST API and the library.

- The name **MUST** be unique inside the tenant and safe to use in a URL. The name `v1` **MUST** be refused, because the gear's own API uses it.
- Every mirrored item **MUST** belong to exactly one connection, because GitLab ids are unique only inside one server: gitlab.com and a company's own server can both have a project 5.
- The server of a connection **MUST NOT** change once data was synced through it. Another server is another connection.
- Deleting a connection **MUST** delete everything that was mirrored through it.
- Deleting a connection or a project **MUST** be refused as a conflict while a sync of it is queued or running, because that sync would write the data back.

- **Rationale**: Companies use gitlab.com and their own servers side by side. Without the server in an item's identity, two projects with the same id would overwrite each other.
- **Actors**: `cpt-cf-gitlab-mirror-actor-platform-admin`, `cpt-cf-gitlab-mirror-actor-api-consumer`

#### Allowed Servers

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-allowed-servers`

The system **MUST** call only GitLab servers that the deployment's configuration allows, by host name and port, and **MUST** refuse a connection to any other address. An allowed server may be on an internal network, as many self-hosted servers are. The token of a connection **MUST** be sent only to that connection's server and only over HTTPS; plain HTTP is accepted for a loopback address only. A redirect to another host or port, or from HTTPS to HTTP, **MUST NOT** be followed.

- **Rationale**: A base URL chosen by a tenant would otherwise let that tenant make the gear call internal addresses, or send a token to a server that collects tokens.
- **Actors**: `cpt-cf-gitlab-mirror-actor-platform-admin`

### 5.2 Synchronization Engine

#### Session Initialization

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-session-init`

A caller **MUST** be able to start a sync of one project by naming a connection and a project, through the REST API, the library or the CLI. Before it reads any project data, the system **MUST** check that the token works and has the `read_api` scope, and that the server runs a supported GitLab version. A failed check **MUST** end the session with a reason that names what is wrong: token refused, scope missing, or version not supported.

A sync always covers one project. Several syncs **MUST** be able to run at the same time, and syncs that use tokens of the same GitLab user **MUST** share that user's rate limit.

A request for a project that already has a sync queued or running **MUST** join that sync when it asks for the same settings, and **MUST** be refused as a conflict when it asks for other ones. The caller needs the right to sync the project in both cases.

When GitLab refuses the token in the middle of a sync, the sync **MUST** stop with that reason and keep what it stored. The next sync continues with the token that is in the credential store then.

- **Rationale**: A wrong token or an old server has to be found before any work is done, and the person who has to fix it needs to know which of the two it is.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`, `cpt-cf-gitlab-mirror-actor-api-consumer`

#### Session Resumability

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-session-resume`

A sync that stopped early **MUST** be able to run again and continue without reading unchanged data again. The system **MUST** record for each project whether its last run is `in_progress` or `complete`, and **MUST** offer a resume operation that runs every project still `in_progress` again. A force mode **MUST** ignore everything stored from earlier runs and read the project from the start.

Session statuses (`queued`, `in_progress`, `complete`, `failed`, `interrupted`) and project run statuses are published names: they **MUST NOT** be renamed or given another meaning, and new ones are only added.

- **Rationale**: The first sync of a large project can take hours, and starting over after each stop would never finish.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Synchronization Deadline

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-sync-deadline`

One project's sync **MUST** stop when it passes a deadline set in the configuration. Stopping **MUST** be orderly: writes in progress finish, other projects go on, the session records that the deadline was the reason, and the next run continues from there.

- **Rationale**: Without a limit for the whole run, a sync that makes no progress blocks its project and its worker for as long as the process lives.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Idempotent Operations

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-idempotent`

Running the same sync twice **MUST** give the same stored data, with no duplicates and no damage.

- **Rationale**: Resume, retry and syncs that run at the same time are safe only if repeating work changes nothing.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

### 5.3 Entity Coverage

#### Configurable Entity Scope

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-sync-scope`

A caller **MUST** be able to turn each of these on or off for a sync: `issues`, `merge_requests`, `commits`, `releases`, `branches`, `labels`, `milestones`, `pipelines`, `contributors`. All of them are on by default.

For three costly parts, jobs of pipelines, emoji reactions and activity events, a caller **MUST** be able to choose `all`, `open` (only for open issues and merge requests) or `none`. By default jobs and reactions are read for open items, and activity events are not read.

- **Rationale**: Different users need different data, and reading what nobody needs wastes requests.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Project Discovery

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-project-discovery`

The system **MUST** accept a project by its full path at any depth GitLab allows (`group/project`, `group/subgroup/project`, up to 20 levels of groups) or by its numeric id. It **MUST** read the project first and keep the numeric id as the project's identity. When a project is renamed or moved to another group, the next sync **MUST** update the stored path and keep all mirrored data. When another project has taken a path that the mirror knows, the path **MUST** lead to the project that has it in GitLab now, and the data of the two projects **MUST** stay apart.

- **Rationale**: GitHub's `owner/name` has two parts; a GitLab path can have many, and it can change while the id stays the same.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`

#### Issue Refinement

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-issue-refinement`

For each issue in scope the system **MUST** store its details, labels, milestone, assignees and discussions with all notes, and, when the scope asks for them, emoji reactions and activity events. System notes **MUST** be marked as such, so a reader can tell them from people's comments.

- **Rationale**: An issue without its discussion is not useful for analysis, and GitLab mixes its own notes with people's comments.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`, `cpt-cf-gitlab-mirror-actor-gitlab-graphql`

#### Merge Request Refinement

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-mr-refinement`

For each merge request in scope the system **MUST** store its details, state, reviewers, approvals, discussions with their position in the code, commits, changed files, pipelines and merge status, and, when the scope asks for them, emoji reactions and activity events. Each commit of a merge request **MUST** have its message, author, committer and dates, also when it is not on the default branch. When GitLab has not finished computing the merge status, the system **MUST** ask again later instead of storing a wrong value.

Data that the server's plan or edition does not offer **MUST** be skipped and recorded in the session, and **MUST NOT** fail the sync.

- **Rationale**: Review and CI analysis need all of these together. Some approval data exists only on paid plans, and the Community Edition (CE) does not know how many approvals are required or left.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`, `cpt-cf-gitlab-mirror-actor-gitlab-graphql`

#### Commit and CI Refinement

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-commit-ci-refinement`

For each commit in scope the system **MUST** store its author, committer, message, parents, changed files and comments. For each pipeline it **MUST** store the status, source, branch or tag and commit. Jobs of pipelines and statuses of commits **MUST** be stored when the `jobs` scope asks for them.

- **Rationale**: Commits and pipelines show what changed and whether it worked. GitLab has no check runs or check suites; pipelines and jobs take their place.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`, `cpt-cf-gitlab-mirror-actor-gitlab-graphql`

#### Contributor Derivation

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-contributor-derivation`

The system **MUST** build a list of the people of each project from the data it already read, with no extra requests: authors, assignees, reviewers, people who approved, commenters and commit authors. Each person **MUST** appear once, with their roles and the first and last time they were seen.

A commit author **MUST** be stored under their GitLab account when GitLab names one, and under the commit's name and email when it does not. The system **MUST NOT** read user profiles or group membership.

- **Rationale**: Analysis needs people as items of their own. GitLab's REST API gives only a name and email for a commit author, so the account has to come from GraphQL.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Synchronization Order and Date Window

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-sync-order`

The system **MUST** work in this order: open merge requests, open issues, project-wide lists (releases, branches, milestones, labels, tags), finished merge requests, closed issues; the most recently changed first.

- **Open** means the states `opened` and `locked`. **Finished** means `merged` and `closed`, because GitLab keeps `merged` as a state of its own.
- A date limit (`since`) **MUST** apply only to finished merge requests and closed issues. Open items are always read in full.
- A sync with a date limit, or with fewer kinds of data, **MUST NOT** make a later sync without these limits skip anything.

- **Rationale**: People need current work first. A rule that looks only for `closed` would miss every merged merge request.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

### 5.4 Synchronization Quality Attributes

#### Cost-Efficient Synchronization

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cost-efficiency`

For a project with 1,000 or more merge requests and the default settings, a repeat sync without changes **MUST** use at least 90% fewer GitLab requests than the first sync. Smaller projects need only a few requests either way. A sync that also does the full listing (`cpt-cf-gitlab-mirror-fr-removed-items`) is not part of this promise, because it reads the number of every item. The system **MUST** ask GitLab only for items changed since the last sync wherever GitLab allows it, and **MUST** read comments for many items per request instead of one request per item. A `304` answer **MUST** be counted as a spent request, because GitLab counts it.

- **Rationale**: In GitHub an unchanged page is free; in GitLab it is not, so saving requests has to come from asking for less.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Change Detection

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-change-detection`

A person's comment **MUST** be in the mirror after the first sync that starts at least one minute after the comment was written, also when GitLab did not change the item's `updated_at` for it. A deleted comment **MUST** be gone from the mirror after the next full listing.

Some things are exceptions, because GitLab gives no sign of them:

- System notes that leave `updated_at` as it was (for example "mentioned in merge request !42") and emoji reactions reach the mirror with the item's next change or its next refresh (`cpt-cf-gitlab-mirror-fr-stale-refresh`).
- A comment that was edited or deleted on a commit is updated only by a forced sync.

- **Rationale**: GitLab does not update `updated_at` again within one minute of the previous change, so a sync that trusts it alone would lose comments without any error.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`, `cpt-cf-gitlab-mirror-actor-gitlab-graphql`

#### Rate-Limit Compliance

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-rate-limit`

The system **MUST** take each server's limits from that server's own answers and **MUST NOT** assume fixed numbers. It **MUST** handle limits per minute and per hour, slow down before a limit is used up, wait as long as `Retry-After` says after a `429`, and continue by itself.

A server that reports no limit **MUST** also work. That does not mean unlimited requests: a configured cap on requests in flight **MUST** apply to every server at all times.

- **Rationale**: Limits differ between gitlab.com plans and self-hosted servers, and are off by default on self-hosted ones. A server without limits can still be overloaded.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`, `cpt-cf-gitlab-mirror-actor-gitlab-graphql`

#### Memory-Efficient Processing

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-memory-efficiency`

The system **MUST** store data page by page and **MUST NOT** keep a whole list in memory. A project with more than 100,000 issues and merge requests **MUST** sync without memory growing with the size of the project.

- **Rationale**: Large projects do not fit in memory.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`

#### Parallel Synchronization

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-parallel-fetch`

The system **MUST** read independent data of one project at the same time, and sync several projects at the same time, inside the limits of `cpt-cf-gitlab-mirror-fr-rate-limit`.

- **Rationale**: One request after another is too slow for large projects.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Stale-Aware Refresh

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-stale-refresh`

An operator **MUST** be able to set how often each kind of data is checked again. Open items and running pipelines **MUST** be checked more often than finished ones.

- **Rationale**: One rule for everything either wastes requests on old data or misses changes in active data.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

### 5.5 Completeness

#### Post-Synchronization Verification

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-completeness-check`

After a sync the system **MUST** check that nothing is missing, read missing parts again up to a fixed number of times, and store a final report with every gap that is left.

- The commits and changed files of a merge request **MUST** be compared with the counts GitLab states for it.
- A list **MUST** count as complete only when GitLab says there is no next page, because GitLab gives no total for pipelines or for lists above 10,000 items.
- A stated comment count that is higher than the comments the token can read **MUST** be recorded and **MUST NOT** cause more retries, because GitLab also counts comments that the token is not allowed to see.

- **Rationale**: Without a check, lost data is noticed only when somebody relies on it.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Removed Items

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-removed-items`

An item that GitLab no longer returns **MUST** be removed from the mirror no later than the next full listing, whatever the reason. The time between two full listings of a project **MUST** be configurable, with a default of 24 hours. A list that was not read to its end **MUST NOT** remove anything. An item that still exists in GitLab **MUST NOT** be removed because the list changed while it was read. Everything that belongs to a removed item, such as its comments, **MUST** go with it.

The same holds for a whole project. When a sync finds that GitLab no longer shows a mirrored project, whatever the reason, the system **MUST**:

- make sure that the project did not only move, and that the answer is not a passing error
- stop returning the project and its data through any interface, in the same sync
- delete the project's data after a configurable time, with a default of 24 hours, in the next sync of any project of the same connection; without a sync the hidden data stays until it is deleted by hand
- ask GitLab for the project once more right before the deletion, and delete nothing unless GitLab still does not show it
- show the project again at its next sync, without a new first sync, when GitLab shows it again before its data is deleted; until that sync it stays hidden

A refused token or a server that does not answer **MUST NOT** hide or delete a project.

Two kinds of data are kept longer:

- **Pipelines**: the full listing covers the newest 1,000 of a project. An older pipeline stays until the project is deleted from the mirror.
- **Commits**: a commit that a force push took out of the branch stays, because merge requests and comments still refer to it.

- **Rationale**: A list of changed items never shows what is gone. Without a regular full listing, an issue that GitLab no longer returns would stay readable in the mirror forever. The same is true for a deleted project.
- **Actors**: `cpt-cf-gitlab-mirror-actor-gitlab-rest`

### 5.6 Storage and Persistence

#### Raw Response Preservation

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-raw-storage`

The system **MUST** keep raw GitLab responses with their URL, status, time, validators and content hash, so data can be rebuilt and checked without reading GitLab again. Compression **MUST** be selectable (`none`, `gzip`, `zstd`), and the hash **MUST** be computed over the uncompressed body.

Raw responses **MUST** be stored per tenant and connection and **MUST NOT** be shared between tenants, also for public projects. They **MUST NOT** be readable through any API.

- **Rationale**: GitHub Mirror shares responses of public repositories between tenants. In GitLab two tokens can get different answers for the same public project, so a shared response could show a tenant what its own token does not get.
- **Actors**: `cpt-cf-gitlab-mirror-actor-storage-backend`, `cpt-cf-gitlab-mirror-actor-filesystem-cache`

#### Normalized Entity Storage

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-normalized-storage`

The system **MUST** store every kind of data as typed records, each with GitLab's own ids and an `extracted_at` time that says when it was read. An issue and a merge request with the same number **MUST** be two separate items, and every comment, reaction and event **MUST** say which of the two it belongs to.

- **Rationale**: In GitHub, issues and pull requests share one series of numbers. In GitLab they do not: issue 1330 and merge request 1330 of one project are different things.
- **Actors**: `cpt-cf-gitlab-mirror-actor-storage-backend`

#### Multi-Engine Database Support

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-multi-db`

The system **MUST** work with PostgreSQL, MariaDB and SQLite and behave the same on each.

- **Rationale**: SQLite suits the CLI; the other two suit servers with many tenants.
- **Actors**: `cpt-cf-gitlab-mirror-actor-storage-backend`

#### Pluggable Persistence Layer

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-persistence-plugins`

Raw responses **MUST** be storable either in the database or in files, chosen in the configuration. With the database chosen, the gear **MUST** work without any access to the filesystem.

- **Rationale**: Files are easy to look at for a CLI user; a server in a container has no lasting disk.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-platform-admin`

### 5.7 REST API

#### GitLab-Shaped Read API

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-gitlab-api`

The gear **MUST** serve mirrored data through GitLab's own REST API v4: the same paths, field names, ids, states, page parameters, page headers and, for errors of the gear itself, error bodies. Errors that the platform's API gateway gives before a request reaches the gear, such as a missing login, keep the platform's format. The base URL **MUST** name the connection:

| | URL |
|---|---|
| GitLab | `https://gitlab.com/api/v4/projects/group%2Fproject/merge_requests/42` |
| Mirror | `https://<host>/gitlab-mirror/<connection>/api/v4/projects/group%2Fproject/merge_requests/42` |

A program written for GitLab's REST API **MUST** be able to read these from the mirror by changing only its base URL and its credentials. Every answer **MUST** come from the local store, with no request to GitLab. A project **MUST** be addressable by numeric id and by URL-encoded path.

The credentials are a platform token, and it **MUST** come in the `Authorization: Bearer` header. A token in `PRIVATE-TOKEN` is not accepted, so a program that can send only that header does not work with the mirror. Many programs can send both. **Example:** in python-gitlab the token is given as `oauth_token` instead of `private_token`.

These endpoint families **MUST** be served:

- `/projects/:id`
- `/projects/:id/issues` and `/projects/:id/issues/:iid`, with `/notes`, `/discussions`, `/award_emoji`, `/resource_state_events`, `/resource_label_events` and `/resource_milestone_events`
- `/projects/:id/merge_requests` and `/projects/:id/merge_requests/:iid`, with the same six and `/approvals`, `/commits`, `/diffs` and `/pipelines`
- `/projects/:id/repository/commits` and `/projects/:id/repository/commits/:sha`, with `/diff`, `/comments` and `/statuses`
- `/projects/:id/repository/branches` and `/projects/:id/repository/tags`
- `/projects/:id/releases`, `/projects/:id/milestones` and `/projects/:id/labels`
- `/projects/:id/pipelines` and `/projects/:id/pipelines/:pipeline_id`, with `/jobs`
- `/projects/:id/deployments`
- Across the mirrored projects of the connection: `/issues`, `/merge_requests`, `/groups/:id/issues` and `/groups/:id/merge_requests`

A list of a group **MUST** cover the mirrored projects of that group and of all groups inside it. It **MUST** give the same result for the id and for the path of the group.

Where the mirror cannot answer as GitLab does, it **MUST** say so instead of giving a wrong answer:

- A filter that GitLab offers and the mirror does not support **MUST** be refused with `400` and the name of the filter. Ignoring it would return more items than the caller asked for.
- The caller has no GitLab account in the mirror. Values such as `scope=created_by_me` **MUST** be refused with `400`, and a cross-project list without `scope` **MUST** return all items the caller is allowed to read.
- A field that the mirror cannot fill **MUST** be left out, never filled with a guess, and **MUST** be named in the API documentation. Six cases are known today: `position.line_range`, the first and last line of a comment on several lines; the parents and trailers of a merge request's commit that is not on the default branch; `tag`, `detailed_status` and `archived` of a merge request's `head_pipeline`; `locked` of a person; `_links` of an issue, because they lead to GitLab and not to the mirror; and the fields of a project that are not stored (`cpt-cf-gitlab-mirror-nfr-security`).

- **Rationale**: Existing GitLab tools can use the mirror without new code, and nobody has to learn another API.
- **Actors**: `cpt-cf-gitlab-mirror-actor-downstream-client`, `cpt-cf-gitlab-mirror-actor-api-consumer`

#### Gear API

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-extended-api`

Under `/gitlab-mirror/v1/` the gear **MUST** serve what GitLab has no endpoint for:

- the sync status of each mirrored project: last run, result and time
- the list of sessions, and one session with its progress, summary and telemetry

Replies **MUST** be grouped as GitLab groups them, in discussions; the gear does not derive its own grouping.

- **Rationale**: Operators and dashboards need to know how fresh the data is and why a sync failed.
- **Actors**: `cpt-cf-gitlab-mirror-actor-api-consumer`, `cpt-cf-gitlab-mirror-actor-platform-admin`

### 5.8 Multi-Tenancy and Access Control

#### Multi-Tenant Isolation

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-multi-tenancy`

Connections, mirrored items, raw responses, sessions and settings **MUST** belong to one tenant, and a tenant **MUST** reach only its own. This holds for every project visibility: `public` and `internal` projects are kept as strictly apart as `private` ones.

- **Rationale**: One server serves several organizations. `internal` means "every signed-in user of that GitLab server", which says nothing about the mirror's tenants.
- **Actors**: `cpt-cf-gitlab-mirror-actor-platform-admin`, `cpt-cf-gitlab-mirror-actor-api-consumer`

#### Access Control

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-access-control`

Every REST, SDK and CLI operation **MUST** be authenticated and authorized by the platform. Inside a tenant, everyone who is allowed to read a project **MUST** see the same mirrored data; the mirror does not rebuild GitLab's own roles. A GitLab token sent to the mirror's API **MUST NOT** be accepted as a login, forwarded or logged.

The system **MUST** treat every item that GitLab returns for the token of a connection in the same way, whoever can read it in GitLab, and **MUST NOT** depend on the reason why GitLab does not return an item.

- **Rationale**: The platform decides who may read, and GitLab decides what the token gets. Clients written for GitLab may send a GitLab token by mistake.
- **Actors**: `cpt-cf-gitlab-mirror-actor-platform-admin`, `cpt-cf-gitlab-mirror-actor-api-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

### 5.9 Public Library API

#### Library API Requirements

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-public-api`

The gear **MUST** offer an async Rust API for connections, syncs, reading every kind of mirrored data, sessions, telemetry and cache control. Reads **MUST NOT** call GitLab, and **MUST** support a filter for items extracted after a given time.

- **Rationale**: The REST API and the CLI are built on the same core, and other gears can use it directly.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`

#### Library Environment Independence

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-env-independence`

The library **MUST NOT** read environment variables or configuration files, write to stdout or stderr, or choose paths or credentials by itself. The caller provides everything. Only the CLI reads the user's environment.

- **Rationale**: A library that reads its environment is hard to embed and to test.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

### 5.10 Logging, Summary and Telemetry

#### Structured Logging

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-logging`

The system **MUST** write structured logs with separate levels: `info` for the main steps, totals and rate-limit pauses, `debug` for each GitLab request and database operation, `trace` for full request detail. Every line **MUST** name the session it belongs to.

- **Rationale**: Operators need little detail in normal use and a lot when they look for a fault.
- **Actors**: `cpt-cf-gitlab-mirror-actor-platform-admin`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Log Redaction

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-log-redaction`

- Tokens **MUST NOT** appear in any log. This covers the `Authorization`, `PRIVATE-TOKEN`, `JOB-TOKEN`, `Cookie` and `Set-Cookie` headers, the `private_token` URL parameter, and any text that starts with a GitLab token prefix such as `glpat-`.
- Request and response bodies and database values **MUST NOT** be logged unless a separate setting turns that on; no log level turns it on by itself.
- The default level in production **MUST** be `info`.

- **Rationale**: Logs are collected and kept by other systems, and mirrored text can be private.
- **Actors**: `cpt-cf-gitlab-mirror-actor-platform-admin`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Synchronization Summary

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-sync-summary`

A finished sync **MUST** return one summary: session, project, result, duration, items stored and changed per kind, REST and GraphQL requests, errors, remaining limit when the server reports one, gaps that are left, and storage size.

- **Rationale**: One look shows what a sync did and what it cost.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Progress

- [ ] `p2` - **ID**: `cpt-cf-gitlab-mirror-fr-progress`

Each run **MUST** report its progress from 0 to 100% and its duration. Progress **MUST NOT** go down, and a stopped run **MUST** keep the value it reached.

- **Rationale**: Long syncs need a sign that they are moving.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`

#### Session Telemetry

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-telemetry`

- **Totals**: for each session the system **MUST** record the number of REST and GraphQL requests, `304` answers (counted as spent requests), errors, waits for a rate limit and bytes, and how many tasks are waiting, done and failed. The totals **MUST** be readable through the API, also while the sync runs.
- **Single requests**: when the operator names a file, the system **MUST** write one JSON line to it for each GitLab request: method, URL without its query, API, status, duration, size, remaining limit, waiting tasks and whether the stored copy was used. Single requests are not available through the API.
- Telemetry **MUST NOT** contain bodies or headers.

- **Rationale**: Without it nobody can tell why a sync is slow or uses many requests.
- **Actors**: `cpt-cf-gitlab-mirror-actor-lib-consumer`, `cpt-cf-gitlab-mirror-actor-cli-operator`, `cpt-cf-gitlab-mirror-actor-api-consumer`

### 5.11 CLI Tool

> The REST API is the gear's main interface. The CLI offers the same syncs and reads on the command line, built on the same library.

#### CLI Binary Crate

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-crate`

The CLI **MUST** be a separate program that uses the library. Only the CLI reads environment variables, configuration files and token files, and prints to the screen.

- **Rationale**: This keeps the library free of its environment.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI Synchronization Commands

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-sync`

- `sync <PROJECT_PATH>` **MUST** sync one project and accept a path of any depth, for example `sync group/subgroup/project`.
- `resume <PROJECT_PATH>` **MUST** continue a stopped sync.
- Options **MUST** exist for: a full re-read (`--force-full`), ignoring stored responses (`--force`), a date limit (`--since`), the kinds of data (`--include`, `--exclude`), the scopes of `cpt-cf-gitlab-mirror-fr-sync-scope` (`--jobs-scope`, `--reactions-scope`, `--activity-scope`), parallel tasks (`--max-concurrent`) and the storage location (`--storage-dir`, `--database-url`).

- **Rationale**: Operators get the same control on the command line as library callers.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI Query Commands

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-query`

`query <ENTITY> <PROJECT_PATH>` **MUST** print mirrored data without any network request. Entities: `projects`, `issues`, `mrs`, `discussions`, `notes`, `approvals`, `reactions`, `activity`, `commits`, `contributors`, `branches`, `tags`, `labels`, `milestones`, `releases`, `pipelines`, `jobs`, `deployments`. Results **MUST** be limitable by item number, item type (issue or merge request), date, extraction time and count.

- **Rationale**: Local data can be explored without touching GitLab. The item type is needed because an issue and a merge request can have the same number.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI Management Commands

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-management`

- `status <PROJECT_PATH>` **MUST** show the state, progress, item counts, storage size and duration of the last run.
- `check-rate-limit` **MUST** show the limit and what is left of it, and **MUST** print "no limit reported" when the server states none.
- `clear-cache <PROJECT_PATH>` **MUST** delete everything stored for a project.

- **Rationale**: Operators need these to run and repair a mirror.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI TOML Configuration

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-config`

The CLI **MUST** read its settings from a TOML file given with `--config` (default `./gitlab-mirror.toml`) and **MUST** print a template with `--print-config`. A file that contains a token **MUST** be refused.

- **Rationale**: Repeated runs need the same settings, and configuration files are often committed.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI Token and Global Options

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-global-opts`

- The GitLab token **MUST** come from the `GITLAB_TOKEN` environment variable or from a file named with `--token-file <PATH>`; the file wins when both are given.
- The CLI **MUST NOT** have an option that takes a token as its value.
- `sync`, `resume` and `check-rate-limit` send requests to GitLab. Without a token they **MUST** stop before any request and print: "No GitLab token found. Set `GITLAB_TOKEN` or use `--token-file`."
- `query`, `status`, `clear-cache` and `--print-config` send no request to GitLab and **MUST** work without a GitLab token.
- `--server-url <URL>` **MUST** choose the GitLab server for every command that names a project and for `check-rate-limit`; the default is `https://gitlab.com`. The same project path on two servers means two different projects.
- Options **MUST** exist for more log output (`-v`, `-vv`, `-vvv`), a log filter (`--log-level`) and less output (`--quiet`).

- **Rationale**: A token typed in a command stays in the shell history and shows up in the process list and in CI logs.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI Output Formats

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-output`

The CLI **MUST** print `table` or `json`, chosen with `--output-format`. The default is `table` for `sync` and `status`, and `json` for `query`. The summary of `sync` and `status` **MUST** have four tables: the project and its last run, items per kind, requests used, and storage.

- **Rationale**: Tables are for people, JSON is for programs.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`

#### CLI Access Control

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-fr-cli-access-control`

The CLI **MUST** follow the same tenant and permission rules as the server. The platform login token follows the same rule as the GitLab token: an environment variable or a file, never an option value.

- **Rationale**: The CLI must not be a way around the server's access rules.
- **Actors**: `cpt-cf-gitlab-mirror-actor-cli-operator`, `cpt-cf-gitlab-mirror-actor-platform-admin`

## 6. Non-Functional Requirements

> **Global baselines**: Project-wide NFRs are defined in the [architecture manifest](../../../docs/ARCHITECTURE_MANIFEST.md) and [guidelines/](../../../guidelines/). This section lists only what is specific to this gear.

### 6.1 Gear-Specific NFRs

#### Reliability and Idempotency

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-reliability`

Every step of a sync **MUST** be repeatable without damaging stored data, and every failed request **MUST** be recorded and tried again in a later run.

- **Threshold**: No damaged, duplicated or lost items after any mix of stops and restarts during the sync of a project with 100,000 or more items
- **Rationale**: Long syncs will be interrupted.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Rate-Limit Compliance

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-rate-compliance`

The gear **MUST** stay under the limits a server reports.

- **Threshold**: Zero `429` answers caused by a limit that the server states in its answers, during a sync with up to 8 requests in flight and when no other program uses the same GitLab user. GitLab does not state all of its limits; a `429` from one of those **MUST** only delay the sync
- **Rationale**: A `429` stops the sync and also every other program that uses the same GitLab user.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Memory Efficiency

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-memory-efficiency`

Memory use **MUST** stay bounded whatever the size of the project.

- **Threshold**: At most 500 MB of resident memory for a project with 100,000 issues and 50,000 merge requests, with the default settings
- **Rationale**: Several syncs share one process.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Code Coverage

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-code-coverage`

Automated tests **MUST** cover the library, and a CI job **MUST** fail when coverage drops below the threshold, as the job "github-mirror (coverage floor)" does for GitHub Mirror.

- **Threshold**: At least 85% of the Rust library's lines. Once the Python bindings exist, also at least 90% for Rust and Python together
- **Rationale**: The limit is easy to keep from the first line of code and hard to reach later.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Security

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-security`

GitLab tokens **MUST** be kept in the platform's credential store. The gear **MUST NOT** write a token to logs, files, database records, telemetry, API answers or error messages, and **MUST NOT** have a credential storage of its own. The file that a CLI user names with `--token-file` is only read.

A secret that GitLab itself puts in an answer **MUST NOT** be stored or returned, raw responses included. With a maintainer's token, for example, a project comes with `runners_token`, which registers CI runners. Of a project, the gear **MUST** store only the fields on a fixed list.

Mirrored items and raw responses **MUST NOT** cross tenant borders.

- **Threshold**: Zero tokens in any output, and zero items of another tenant in any answer, in the automated security tests
- **Rationale**: One leaked token opens every project its owner can read.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Parallel Synchronization Efficiency

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-parallel-sync`

Projects that sync at the same time **MUST** each get a fair share, so that a large one does not block small ones.

- **Threshold**: 10 projects in parallel take at most 1.5 times as long as the largest one alone, measured with 10 syncs allowed at the same time and a server whose rate limit is not the bottleneck
- **Rationale**: One tenant's large project must not hold up the others.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Data Governance

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-nfr-data-governance`

The mirror holds personal data: names, accounts and the email addresses in commits.

- **Deletion**: mirrored data **MUST** be deletable per project, per connection and per tenant, raw responses included. When the tenant itself is removed from the platform, everything the gear holds for it **MUST** be deleted, the list of erased people included. Backups of the database contain that list too, and how long they are kept is up to the operator.
- **Erasure of a person**: it **MUST** be possible to remove one person's account, name and email from all stored data, commits and raw responses included, without deleting the items themselves. The erasure **MUST** cover every connection of the tenant to the same GitLab server. A later sync **MUST NOT** bring the person back, also through a new connection or after the tenant's mirrored data was deleted. For this the gear **MUST** keep a list of erased people with their GitLab user id, account, email and name. The list is the only place where these stay. It **MUST** be used only to recognise the person in a sync, and **MUST NOT** be readable through any API or written to logs. Inside texts this covers the account written as `@account` or as a profile link, the email address, and the full name when it has two or more words. Other spellings and nicknames in texts are not covered. A server that is reached under two host names counts as two servers: the person has to be erased once through a connection to each name, also when the connection to the second name is added later.
- **Retention**: raw responses **MUST** have a configurable maximum age, independent of the mirrored items. Older ones **MUST** be deleted at the start of each sync of the tenant; without a sync they stay until the tenant's data is deleted.
- **Audit**: syncs, reads, deletions and erasures **MUST** be traceable to a caller.
- **No sharing**: the gear **MUST NOT** send mirrored content to third parties.

- **Threshold**: After an erasure and one more sync through each of two connections to the same server, no search of the database, except the list of erased people, or of the raw responses finds the person's GitLab id, email or full name, or `@account` and profile links in texts
- **Rationale**: Deployments have legal duties for this data and need the means to meet them.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

### 6.2 NFR Exclusions

- **Accessibility** (UX-PRD-002): Not applicable, because the gear has no graphical interface
- **Internationalization** (UX-PRD-003): Not applicable, because the output is English-only developer tooling
- **Safety** (SAFE-PRD-001/002): Not applicable, because the gear is an information system with no effect on people or equipment

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### GitLab-Shaped REST API

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-interface-gitlab-rest`

- **Type**: REST API under `/gitlab-mirror/<connection>/api/v4/`
- **Stability**: stable
- **Description**: Read-only copy of GitLab's REST API v4 for the mirrored data.
- **Breaking Change Policy**: Follows GitLab's API v4. A breaking change needs a new major version.

#### Gear REST API

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-interface-extended-rest`

- **Type**: REST API under `/gitlab-mirror/v1/`
- **Stability**: unstable (before 1.0)
- **Description**: Connections, starting and resuming syncs, sync status, sessions and telemetry.
- **Breaking Change Policy**: Semver; a breaking change needs a new minor version before 1.0 and a new major version after it.

#### Rust Library API

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-interface-rust-lib`

- **Type**: Rust async functions
- **Stability**: unstable (before 1.0)
- **Description**: Connections, syncs, reads and sessions for programs that embed the library.
- **Breaking Change Policy**: Semver.

#### Rust SDK Client

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-interface-sdk`

- **Type**: Rust trait resolved from `ClientHub`
- **Stability**: unstable (before 1.0)
- **Description**: The client that other gears use to start syncs and read data in the same process.
- **Breaking Change Policy**: Removing or changing a method needs a new major version.

#### Raw Response Store

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-interface-cache-store`

- **Type**: Rust trait
- **Stability**: unstable (before 1.0)
- **Description**: Stores and finds raw responses for one tenant and connection, in the database or in files.
- **Breaking Change Policy**: Semver.

#### Item Store

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-interface-metadata-store`

- **Type**: Rust trait
- **Stability**: unstable (before 1.0)
- **Description**: Stores and reads the typed records of mirrored items on every supported database.
- **Breaking Change Policy**: Semver.

### 7.2 External Integration Contracts

#### GitLab REST API Contract

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-contract-gitlab-rest`

- **Direction**: required from GitLab
- **Protocol/Format**: HTTPS, JSON, `/api/v4`; token in the `PRIVATE-TOKEN` header; page numbers and, where GitLab offers it, keyset paging; `ETag`; `RateLimit-*` and `Retry-After` headers
- **Compatibility**: GitLab 18.4 and newer, Community Edition (CE) and Enterprise Edition (EE). New fields in answers are ignored

#### GitLab GraphQL API Contract

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-contract-gitlab-graphql`

- **Direction**: required from GitLab
- **Protocol/Format**: HTTPS, JSON, `/api/graphql`; cursor paging; a limit on the complexity of each query (250 by default for a signed-in user)
- **Compatibility**: GitLab 18.4 and newer, CE and EE. A field that exists only in EE **MUST NOT** be asked for on CE, because GitLab refuses the whole query then. GitLab marks two lists as experimental: a project's commits and its work items (used for reactions on issues). The gear **MUST** keep working through REST when one is missing or changed. Commit authors then have a name and email only, and reactions cost one request per issue

#### Mirror API Contract

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-contract-mirror-api`

- **Direction**: provided by the gear
- **Protocol/Format**: HTTPS, JSON; the GitLab-shaped API and the gear's own API
- **Compatibility**: Within one major version fields and endpoints are only added, never removed, renamed or given another meaning

## 8. Use Cases

### First Sync of a Project

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-usecase-full-sync`

**Actor**: `cpt-cf-gitlab-mirror-actor-cli-operator`

**Preconditions**:
- A GitLab token with the `read_api` scope is in `GITLAB_TOKEN` or in a file
- The GitLab server is allowed by the configuration

**Main Flow**:
1. The operator runs `sync group/subgroup/project --server-url https://gitlab.example.com`
2. The system checks the token, its scope and the server's version
3. The system reads the project and then its lists, open items first
4. The system reads the details of each item: discussions, approvals, commits, changed files, pipelines
5. The system checks that nothing is missing and reads gaps again
6. The system prints the summary

**Postconditions**:
- The project is in the mirror and the session is `complete`

**Alternative Flows**:
- **No token**: the CLI prints how to provide one and makes no request
- **Token refused, scope missing or version too old**: the session ends as `failed` and names which of the three it is
- **Rate limit nearly used up**: the system waits and continues by itself
- **Project gone**: the session ends as `failed` with that reason, and the project can no longer be read (`cpt-cf-gitlab-mirror-fr-removed-items`)
- **Stopped**: the next `sync` or `resume` continues

### Repeat Sync

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-usecase-incremental-refresh`

**Actor**: `cpt-cf-gitlab-mirror-actor-lib-consumer`

**Preconditions**:
- The project was synced before

**Main Flow**:
1. The consumer starts the same sync again
2. The system asks GitLab only for items changed since the last sync, going back far enough to catch comments that did not change `updated_at`
3. The system reads the details of the changed items only
4. When the last full listing is older than the configured time, the system reads the lists in full and removes items that are gone
5. The system returns the summary

**Postconditions**:
- The mirror matches GitLab, at the cost stated in `cpt-cf-gitlab-mirror-fr-cost-efficiency`

### Dashboard Reads from the Mirror

- [ ] `p1` - **ID**: `cpt-cf-gitlab-mirror-usecase-dashboard`

**Actor**: `cpt-cf-gitlab-mirror-actor-downstream-client`

**Preconditions**:
- At least one project was synced
- The dashboard's base URL points to the mirror, and it signs in with a platform token

**Main Flow**:
1. The dashboard asks for the open merge requests of a group, as it would ask GitLab
2. The system answers from the local store in GitLab's format
3. The dashboard shows them

**Postconditions**:
- GitLab received no request

**Alternative Flows**:
- **Unsupported filter**: the system answers `400` and names the filter
- **GitLab is down**: the answer is the same, from the last sync

## 9. Acceptance Criteria

- [ ] A project with 10,000 issues and 5,000 merge requests syncs completely, with no gap in the final report other than comments the token cannot read
- [ ] A repeat sync of an unchanged project with 1,000 or more merge requests uses at least 90% fewer requests and, outside a full listing, reads only the first page of each list
- [ ] A comment written within one minute of another change to the same item is in the mirror after the next sync
- [ ] An issue and a merge request with the same number are stored and served as two items, each with its own comments
- [ ] Two connections to different servers with the same project id keep their data apart
- [ ] A project five groups deep syncs by its path, and keeps its data after it is moved to another group
- [ ] An issue that GitLab no longer returns is gone from the mirror after the next full listing, raw responses included
- [ ] The same GitLab client program reads a merge request from GitLab and from the mirror with only the base URL and the credentials changed, and gets the same `id`, `iid` and fields
- [ ] A sync works against a server that reports no rate limit, and the cap on requests in flight still holds
- [ ] A connection to a server that is not allowed is refused, and a token never reaches another host
- [ ] After a mirrored project is deleted in GitLab, the next sync makes it unreadable in the mirror, and after the configured time the next sync of the same connection removes its data from the database and the raw responses
- [ ] A project that takes the old path of a moved project does not mix with it
- [ ] A sync with a date limit followed by a full one leaves the same data as a full one alone
- [ ] The gear writes no token to any log, file, database record, telemetry or error message
- [ ] After a sync with a maintainer's token, the project's `runners_token` is in no table, raw response or API answer
- [ ] A sync works against GitLab CE and against GitLab EE, and on CE only the numbers of required and remaining approvals are missing from a merge request
- [ ] The library has at least 85% line coverage, enforced in CI

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| GitLab REST API v4 | Source of lists and item details | p1 |
| GitLab GraphQL API | Source of comments in bulk and of commit authors' accounts | p1 |
| Credential Store gear | Holds the GitLab tokens | p1 |
| AuthN Resolver gear | Checks the caller's platform token | p1 |
| AuthZ Resolver gear | Decides what the caller is allowed to do | p1 |
| Tenant Resolver gear | Tenant hierarchy for access decisions | p1 |
| Account Management gear | Tells the gear that a tenant is removed | p1 |
| Event Broker gear | Carries state change events once they are built | p3 |

## 11. Assumptions

- The owner of each token agrees to its use for the mirror
- One token sees everything a tenant wants mirrored through its connection
- GitLab keeps the fields and endpoints of REST API v4 that the mirror reads
- GitLab counts `304` answers against its rate limits, and a comment within one minute of the last change leaves `updated_at` as it was; both were observed on gitlab.com in December 2026
- The database is available and writable during a sync

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| GitLab changes or removes one of the two experimental GraphQL lists | Commit authors lose their accounts, or reactions cost more requests | REST as a second way to read both (`cpt-cf-gitlab-mirror-contract-gitlab-graphql`) |
| A comment is missed because `updated_at` did not change | The mirror is wrong without any error | `cpt-cf-gitlab-mirror-fr-change-detection` and regular full listings |
| The token of a connection can read more in GitLab than some people of the tenant can | They read it in the mirror | The tenant chooses the token; nothing is shared between tenants |
| A tenant points a connection at an internal or hostile address | Internal services are reached, or a token is stolen | `cpt-cf-gitlab-mirror-fr-allowed-servers` |
| GitLab.com turns on its planned limit per top-level group | Syncs of large groups become slower | Limits are read from the server's answers; repeat syncs are cheap |
| Self-hosted servers run old or unusual versions | A sync fails halfway | Version check before any work |
| A token expires; GitLab gives access tokens an end date | Syncs stop and data gets old | The session names the reason; sync status shows the age of the data |

## 13. Open Questions

- Do GitLab.com's terms allow several users' tokens to be used together? Needed only for the token pool in [4.3](#43-deferred-to-a-later-version).
- How many projects does one tenant need to mirror? This decides the default for projects synced at the same time.

## 14. Traceability

- **Epic**: [gears-rust#6755](https://github.com/constructorfabric/gears-rust/issues/6755)
- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
- **Reference gear**: [GitHub Mirror PRD](../../github-mirror/docs/PRD.md)
