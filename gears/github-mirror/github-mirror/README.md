# GitHub Mirror

The `github-mirror` gear keeps a synchronized local replica of GitHub repository metadata
and serves it back through a GitHub-compatible REST API plus a small native API, so
platform services can read issues, pull requests, commits and CI results without spending
GitHub rate limit on every call.

This is the first increment of the product described in [docs/PRD.md](../docs/PRD.md):
on-demand synchronization into tenant-scoped storage and a read-only serving surface.
Background scheduling, sync sessions, write-back and per-tenant token pools are tracked as
follow-up work — see the PRD's "Increment scope" section.

**What's implemented:**

- Sync engine: `POST .../sync` fetches a repository and 25 related entity families
  (issues, pulls, commits, comments, reviews, labels, milestones, releases, branches,
  tags, contributors, workflow runs/jobs, deployments, check runs, statuses, timelines, …)
  from the GitHub REST + GraphQL APIs in one transaction, with rate-limit retry/backoff
  and completeness-gated deletion reconciliation for rows removed upstream
- Tenant-scoped storage behind SecureORM: 26 tables, 31 migrations, every row stamped
  with `extracted_at`; two tenants can mirror the same repository without collision
- GitHub-compatible surface: 29 read endpoints under `/repos/{owner}/{name}/…` that
  answer in GitHub's JSON shape with GitHub-style `page`/`per_page` + `Link` pagination,
  entirely from the local store
- Native surface under `/github-mirror/v1/…`: health, mirrored-repository listing
  (keyset cursor), sync trigger, and analytics reads that GitHub's own API doesn't offer
  (commit files, review threads)
- `github-mirror-sdk` crate: typed client + models for other gears, exercised by
  integration tests over the full HTTP stack

## Quickstart

Run the example server with the gear's dev config:

```bash
cargo run --bin cf-gears-example-server --features github-mirror,static-tenants,static-authz,static-credstore -- --config config/github-mirror-dev.yaml run
```

That config sets no gateway `prefix_path`, so routes are served at the root
(`config/quickstart.yaml` is the one that adds a `/cf` prefix). Interactive API docs:
<http://127.0.0.1:8087/docs>

### Health

```bash
curl -s http://127.0.0.1:8087/github-mirror/v1/health
```

```json
{
  "gear": "github-mirror",
  "version": "0.1.0",
  "api_base_url": "https://api.github.com"
}
```

### Store a GitHub token

To sync private repositories or to get authenticated rate limits, save a token in the
credential store as the secret `github-token`:

```bash
curl -s -i -X POST http://127.0.0.1:8087/credstore/v1/secrets -H "Content-Type: application/json" -d '{"reference":"github-token","value":"<token>"}'
```

The dev server's credential store keeps secret values in memory, so write the token again
after every restart. When the `POST` answers `409` (the record is left from an earlier
run), replace the value instead:

```bash
curl -s -i -X PUT http://127.0.0.1:8087/credstore/v1/secrets/github-token -H "If-Match: *" -H "Content-Type: application/json" -d '{"value":"<token>"}'
```

### Mirror a repository, then read it back

```bash
curl -s -X POST "http://127.0.0.1:8087/github-mirror/v1/repos/octocat/hello-world/sync?credential_key=github-token"
```

`credential_key` names the secret saved above. The repository keeps that name, so later
syncs of it may leave `credential_key` out. A repository that was never synced with a
secret syncs with no token when `credential_key` is left out:

```bash
curl -s -X POST http://127.0.0.1:8087/github-mirror/v1/repos/octocat/test-repo1/sync
```

```bash
curl -s http://127.0.0.1:8087/repos/octocat/hello-world/issues?state=open&per_page=10
```

## Configuration

```yaml
gears:
  github-mirror:
    config:
      api_base_url: https://api.github.com
```

All keys are optional — `api_base_url` falls back to the public GitHub API.

The gear has no GitHub token of its own. A sync names the token's secret in the
credential store (`credstore` gear): `credential_key` (and optionally
`credential_tenant_id`, which must be the caller's tenant) on
`POST /github-mirror/v1/repos/{owner}/{name}/sync`, or
`GithubMirrorClientV1::sync_repository_with(ctx, owner, name, SyncOptions { credential })`
in process. The secret is read from the credential store as the caller each time a sync
is requested, the sync never falls back to another token, and a repository the
credential read stays bound to it: later syncs and resumes that name no credential keep
using it. A sync that names no credential, of a repository bound to none, calls GitHub
with no token (public repositories only, at GitHub's anonymous rate limit). A config
that still has `github_token_secret` is refused at start-up.

The secret must be shared with the tenant: one with `Private` sharing is refused with
`400`, because the mirrored data is visible to the whole tenant and another user may
resume the sync.

```yaml
      # GitHub clients kept for named credentials, one per token (default 64).
      max_credential_clients: 64
      # Leave out every REST route (`/github-mirror/v1/*` and the GitHub-compatible
      # `/repos/*`, `/user*`); the gear is then reached only through the SDK.
      rest:
        enabled: false
```

The credential store takes values only through its API, never from configuration.
The `github-mirror` CLI writes the token itself. A server started from
`config/github-mirror-dev.yaml` needs it written once per start, because the static
backend plugin keeps values in memory:

```bash
curl -s -X PUT "http://127.0.0.1:8087/cf/credstore/v1/credentials/github-token" \
  -H "Content-Type: application/json" \
  -H 'If-None-Match: *' \
  -d "{\"type\": \"gts.cf.core.credstore.credential.v1~cf.core.credstore.generic.v1~\", \"sharing\": \"tenant\", \"secret\": \"$GITHUB_TOKEN\"}"
```

## Documentation

- [PRD](../docs/PRD.md) — product requirements, including the current increment's scope
