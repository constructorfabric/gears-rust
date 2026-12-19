# The expense-reports example: an out-of-process event broker deployment

One example that shows the event-broker patterns end to end: a reports service
(a page, a REST api and two workers), the event broker it works through, and
the platform processes both need, every gear in its own process.

## What this example shows

| Pattern | Where |
|---|---|
| Tenant-wide events: `ReportCompleted` has no owner, so every user of the tenant reads it. To adapt: replace the event's GTS id and its schema document (`reports/reports-sdk/src/contract.rs`). | `reports/reports-sdk/src/contract.rs` (`ReportCompletedV1`) |
| User-private events: `ReportReady` names its owner and only that user reads it. To adapt: replace the owner pointer the results carry (`reports/reports/src/worker/handler.rs`). | `reports/reports/src/worker/handler.rs` (`.subject_owner(owner)`) |
| A worker acting over one tenant: it signs in with that tenant's client credentials and reads every user's events. To adapt: replace the realm and the tenant's clients (`deploy/compose/keycloak/realm.json`). | `reports/reports/src/worker/identity.rs` |
| Tenant isolation: a user of tenant B can neither publish into nor read tenant A. To adapt: replace the policy's rules (`platform/expense-pdp/src/policy.rs`). | `platform/expense-pdp/src/policy.rs` |
| Definitions: the topic and the three event types declared once, published to the types registry, read by the broker from there. To adapt: replace the topic and event type declarations and their schema documents (`reports/reports-sdk/src/contract.rs`). | `reports/reports-sdk/src/contract.rs` (`gts_instance!`, `#[gts_type_schema]`) |
| A consumer group per tenant identity, shared by the two worker pods, partitioned by the event's `/id`. To adapt: replace the group setup (`reports/reports/src/worker/group.rs`). | `reports/reports/src/worker/group.rs` |
| Resume: a worker pod restarts and reads its stored offsets. To adapt: replace the offset store (`reports/reports/src/worker/start.rs`). | `reports/reports/src/worker/start.rs` (`LocalDbOffsetManager`) |
| Transactional outbox: the report row, the offset and both result events commit in one transaction. To adapt: replace the transaction's rows and events (`reports/reports/src/worker/handler.rs`). | `reports/reports/src/worker/handler.rs` (one `transaction`, `enqueue`, `commit_offset_in_tx`) |
| Out of process: every gear registers in the Directory, serves probes and authenticates platform calls with the internal credential. To adapt: replace the compose services (`deploy/compose/compose.yaml`). | `reports/reports/src/main.rs`, `platform/expense-pdp/src/main.rs` (`run_oop_with_options`) |

The partition keys are what make the demo run the way it does. Alice's
request is keyed by the request event's own id (`reports/reports-sdk/src/contract.rs`,
`.with_partition_key("/id")`), so her requests spread across the topic's
partitions and the two workers - one consumer group, its consumers
partitioned by `/id` (`reports/reports/src/worker/group.rs`) - process different
reports in parallel. Her results carry no key of their own, so they fall
to the type's default, the event's tenant
(`gears/system/event-broker/event-broker-sdk/src/gts.rs`,
`SUBJECT_TENANT_POINTER`): everything of her tenant lands on the tenant's
one partition, in order, which is exactly what her feed reads out.

### The demo, step by step

| Step | What the demo does | Pattern row it exercises |
|---|---|---|
| start: every service up, both workers joined their groups | starts the compose project and waits for both workers' `worker ready` lines | infrastructure: the run's plumbing |
| definitions: the contract is published and the worker prepares its event types | waits for the contract publication and the worker's `event types prepared` lines for both tenants | Definitions |
| request: the user publishes the request and the tenant's worker reads it | submits alice's report and waits for the publish and the worker's receive | A worker acting over one tenant |
| commit: the report row, the offset and both events committed together | waits for the worker's `report ready committed` line | Transactional outbox |
| private: only the owner's feed gets the report, and she reads it | alice reads her report and her feed delivers it | User-private events |
| tenant-wide: the tenant's other user sees the completion count grow | bob reads the tenant's activity count and his feed delivers the completion | Tenant-wide events |
| isolation: a user of another tenant can neither publish into tenant A nor read its report | cara's publish into tenant A is refused and her read of the report finds nothing | Tenant isolation |
| shared load: both workers of the tenant's group commit reports, each report once | submits 20 reports as alice and bob; each commits once across both workers | A consumer group per tenant identity |
| stop: one worker stops and the other takes over its partitions | stops `reports-worker-2` and submits 5 reports; the other worker takes the partitions over | A consumer group per tenant identity |
| resume: the worker comes back from its stored offsets; every report committed once and delivered | restarts `reports-worker-2`, submits 5 more reports, and every report is delivered once | Resume |
| start (attached): every service ready, one worker restarted | the attached-mode variant of the start step: restarts `reports-worker-1` | infrastructure: the run's plumbing |
| definitions (attached): the restarted worker prepares its event types | the attached-mode variant of the definitions step: waits for the restarted worker's `event types prepared` lines | Definitions |
| consumers open: alice and bob read their snapshot and open the feed | opens alice's and bob's feeds and reads bob's activity count | Tenant-wide events; User-private events |

## The processes

| Compose service | Binary | What it does | Host port |
|---|---|---|---|
| `keycloak` | Keycloak image | Identity provider, realm `expense-reports` (and realm `foreign` for refusal cases) | 127.0.0.1:8443 (https) |
| `postgres` | Postgres image | Databases: `reports`, `types_registry`, `event_broker`, `event_broker_log`, `cluster`, `keycloak` | - |
| `flight-control` | `flight-control` | The control plane: the Directory and the types registry | 127.0.0.1:8087 |
| `cluster` | `cluster-oop` | The cluster the broker coordinates through | - |
| `policy` | `expense-pdp` | The authorization resolver and the example's PDP | - |
| `event-broker-publish-gts` | `cf-gears-event-broker-server publish-gts` | One-shot: publishes the event broker's base type documents | - |
| `reports-publish-gts` | `reports publish-gts` | One-shot: publishes the example's contract documents | - |
| `event-broker` | `cf-gears-event-broker-server` | The event broker, standalone role, remote cluster, remote registry and PDP | 127.0.0.1:8081 |
| `reports-migrate` | `reports migrate` | One-shot: applies the reports migrations | - |
| `reports-api` | `reports run` | The page, `/reports/v1` and the browser feed | - |
| `reports-worker-1`, `-2` | the same, role `worker` | Consume per tenant identity, process requests | - |
| `haproxy` | HAProxy image | The demo edge: one origin for the page, the api and the broker's SSE | 127.0.0.1:8080 |

```text
browser --sign-in (code + PKCE)--> keycloak :8443
browser --Bearer <user JWT>--> haproxy :8080 --/--> reports-api --same Bearer--> event-broker :8081
browser --Bearer <user JWT>--> haproxy :8080 --/event-broker/--> event-broker :8081
reports-worker-* --client credentials--> keycloak; --Bearer <tenant service JWT>--> event-broker
event-broker, reports-*, flight-control --discovery, JWKS (TLS)--> keycloak
event-broker, reports-* --X-ToolKit-Internal-Token--> policy :8082 (/authz-resolver/v1/evaluate)
event-broker, policy, reports-*, reports-publish-gts --X-ToolKit-Internal-Token--> flight-control :8087 (types-registry)
cluster, policy, event-broker, reports-* --register, heartbeat--> flight-control :50051 (Directory)
event-broker --gRPC, X-ToolKit-Internal-Token--> cluster :9090 (cache, lock, leader, profile)
reports-api, reports-worker-*, reports-migrate --DSN--> postgres (database reports)
flight-control --DSN--> postgres (database types_registry)
event-broker --DSN--> postgres (databases event_broker, event_broker_log)
cluster --DSN--> postgres (database cluster)
keycloak --JDBC store--> postgres (database keycloak)
```

### AuthN for the reports service

The Compose image and process tests build `reports-oop` with `oidc-authn`, the default
feature. This links the resolver and OIDC plugin into the binary. The reports gear
consumes `AuthNResolverApi` in both roles. After client wiring, the API installs the
listener's bearer authenticator if one is missing. The worker uses the client to
validate each tenant's first token. It still obtains and refreshes tokens directly
at the configured issuer.

To use a remote resolver, build from the workspace root with
`cargo build -p reports --bin reports-oop --no-default-features`. In both service
configurations, remove the local `gears.authn-resolver` and `gears.oidc-authn-plugin`
blocks. Configure the remote resolver to serve its internal REST API and trust
the same issuer, audience and claim mappings. Keep the worker's issuer and CA
settings. The reports process presents its `oop_http.internal_auth` credential
to the resolver, and the SDK requires HTTPS by default.

For the demo's shared-secret environment, set
`gears.reports.clients.consumes.authn-resolver.endpoint` to a trusted HTTPS URL
alongside the existing registry and PDP endpoints. In deployments with trusted
Directory registration, omit the override to discover `authn-resolver` and gate
readiness on its registration.

## Run it

The stack lives in `deploy/compose/`; run its commands from there.

```sh
cd deploy/compose
./run.sh
```

`deploy/compose/run.sh` makes the local TLS certificate (`deploy/compose/certs.sh`, once), writes
`deploy/compose/.env`
with fresh secrets on the first run (an existing `deploy/compose/.env` is kept, so the users'
passwords and the database roles made from it stay valid), builds the one
image and starts every service. Arguments go to `docker compose up`, so
`deploy/compose/run.sh -d` detaches.

The page is `http://127.0.0.1:8080/`. The users are `alice` and `bob` in
tenant A and `cara` in tenant B; their passwords are in `deploy/compose/.env` under
`ALICE_PASSWORD`, `BOB_PASSWORD` and `CARA_PASSWORD`. Sign-in runs on
`https://localhost:8443` with a certificate from a local CA: import
`deploy/compose/.certs/ca.pem` into the browser, or accept the browser's warning once.

Keycloak runs in development mode (`start-dev`), which keeps plain HTTP
on 8080 inside the Compose network (not published); published is TLS 8443
only, and the management port 9000 (not published) speaks plain HTTP.
The server image is Keycloak 26.8.2 and the
page's `keycloak-js` is 26.2.5.

The realms are imported when the Keycloak store is first created: an edit
to `deploy/compose/keycloak/*.json` takes effect only after `docker compose down -v`
(which also resets the other components' databases); a running realm
changes through the admin console or the admin API.

To stop and also drop the data volumes:

```sh
cd deploy/compose
docker compose down -v
```

## The two demos

```sh
deploy/compose/demo/auto.sh                       # starts the example and proves every step by a log line
deploy/compose/demo/auto.sh --attached <project>  # the same steps against a running compose project
deploy/compose/demo/manual.sh                     # starts the example and prints a click-through guide
deploy/compose/demo/manual.sh --print-only        # prints the guide only, starts nothing
```

The auto demo drives the page's flows with a token per step (the demo-only
`reports-cli` client, password grant) and exits 1 at the first step that is
not proved; its steps and sample output are in `deploy/compose/demo/steps.json` and
`deploy/compose/demo/manual.expected.txt`. The manual demo prints what to click as alice,
bob and cara, each in its own private window, because one browser profile
holds one Keycloak session.

The page's "Demo walkthrough" route (`#/demo`) runs the same Compose stack as
three interactive scenarios: one report seen from three perspectives, event
delivery while the reports api is down, and disconnect and resume.

## Layout

```text
examples/event-broker-expense-reports/
  README.md                  # what the example shows, the copy map, how to run, this layout
  reports/                   # the application gear `reports`: what a reader copies
    reports/                 # was service/: the gear (api and worker roles, migrations) and its OOP binary
    reports-sdk/             # was events/: the gear's public contract, the topic and three event types, with schemas/
  platform/                  # what the example plugs into the platform; not application code
    expense-pdp/             # was policy/: the PDP, an authz-resolver plugin, and the binary that hosts it
  ui/                        # the React page (source and tests under ui/src/, the stylesheet inline in ui/index.html), built by vite to app.js and index.html and served by the reports api
  deploy/
    compose/                 # the Docker Compose stack: compose.yaml run.sh certs.sh .gitignore
      config/                # one gear configuration per process, with Compose host names
      keycloak/              # the realm files Keycloak imports
      postgres/              # init.sh: databases and roles
      haproxy/               # the demo edge
      demo/                  # the auto and manual demos that drive this stack
    docker/                  # event-broker-expense-reports.Dockerfile and event-broker-expense-reports.Dockerfile.dockerignore (the one image)
  testing/
    process-tests/           # the example's processes together on loopback, no Docker
    test-idp/                # HTTPS OIDC provider double for those tests and the worker sign-in tests
```

`reports/reports-sdk` holds only the events other gears consume. A full gear SDK also carries what other gears call, an API trait for the reports service and its REST client; the example leaves them out to keep the reading short.

## Configuration and secrets

Every process loads its file with `--config`: `flight-control.yaml`
(flight-control), `cluster.yaml` (cluster), `policy.yaml` (policy),
`event-broker.yaml` (event-broker), `service.yaml` (reports-api and the two
jobs), `service-worker.yaml` (the workers). The `${VAR}` placeholders in a
file are expanded when the gear loads its configuration, from the container's
environment.

Which variables reach which process (`deploy/compose/compose.yaml` is the source):

| Process | Variables |
|---|---|
| keycloak | `KC_DB`, `KC_DB_URL`, `KC_DB_USERNAME`, `KC_DB_PASSWORD` |
| every Rust process but flight-control | `TOOLKIT_DIRECTORY_ENDPOINT`, `APP__OOP_HTTP__INTERNAL_AUTH__SECRET` (from `TOOLKIT_INTERNAL_SECRET`) |
| flight-control | `APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET`, `APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET`, `TYPES_REGISTRY_DB_PASSWORD` |
| cluster | also `APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET`, `CLUSTER_DB_PASSWORD` |
| event-broker | `EVENT_BROKER_DB_PASSWORD` |
| reports-api, reports-migrate, reports-publish-gts | `REPORTS_DATABASE_URL` |
| reports-worker-1, -2 | `REPORTS_DATABASE_URL`, `REPLICA_ID`, `APP__OOP_HTTP__ADVERTISE_URI`, `WORKER_A_CLIENT_SECRET`, `WORKER_B_CLIENT_SECRET` |

The secrets themselves are written once into `deploy/compose/.env` by `deploy/compose/run.sh`.

Where each component stores its state:

| Component | Database | Written by |
|---|---|---|
| reports service | `reports` | `reports-migrate` applies the migrations; `reports-api` and the workers write |
| types registry (flight-control) | `types_registry` | `flight-control` |
| event broker, gear state (cursors, consumer groups, producers, spec cache, ingest outbox) | `event_broker` | `cf-gears-event-broker-server` |
| event broker, event log | `event_broker_log` | the postgres-event-broker-plugin in `cf-gears-event-broker-server` |
| cluster (cache, lock, leader for the broker's profile) | `cluster` | the postgres cluster plugin in `cluster-oop` |
| Keycloak (realms, users) | `keycloak` | the Keycloak server |

`check` (the service's subcommand) validates the whole configuration file
only; refusals from a gear's own configuration surface at `run`. Like `run`,
`check` needs `APP__OOP_HTTP__INTERNAL_AUTH__SECRET` to load a file that has
an `oop_http.internal_auth` block, but it expands no `${VAR}` placeholder, so
the worker secrets do not have to be set for it. The compose `event-broker`'s
`check` validates the broker's own sections only: a `gears.oidc-authn-plugin`
section it does not read still fails the process at `run`.

The two publish jobs order the contract's arrival: `event-broker-publish-gts`
publishes the event broker's base type documents first,
`reports-publish-gts` waits for it and then publishes the example's contract
(a contract document whose parent is missing stays pending), and the
event-broker and reports services start only after `reports-publish-gts`
finished.

## Limits and troubleshooting

Feed lifetime: the api ends every browser feed `feed_max_lifetime_secs` (240
by default) after it opened, and the page then reconnects with a fresh token
and a new snapshot. The access token lives 300 s (`deploy/compose/keycloak/realm.json`,
`accessTokenLifespan`), so keep `feed_max_lifetime_secs` at least 30 s below
it: the close calls of a feed need a token that is still valid.

A browser feed is capped at 32 per api process; the 33rd open is refused with
429 and the body names the cap.

A `since` far in the past, or a cursor the broker cannot resume, makes the
broker read up to every retained event of the topic to deliver only that
user's frames; the caller is authenticated, the api caps feeds at 32 per
process, and the broker's retention (7 days by default) bounds the replay. A
deployment that cannot afford this names a resume window instead: a `since`
older than the window is answered with `cursor_reset` and the page takes a
new snapshot.

A drained message the broker refuses with 401 (a key rotated before the
broker's JWKS refresh, a clock off by more than the token's 60 s leeway, a
realm misconfiguration) is not retried: it lands in the outbox's dead
letters.

Keycloak outage: the broker and the api validate tokens against a cached
JWKS (fresh for 1 h, served up to 24 h while Keycloak is down), and the
workers hold cached tokens until their local expiry, so a short outage
degrades rather than stops the example. After that, requests wait for the
next token acquisition, and sign-in fails until Keycloak answers.

A contract published after the broker started is picked up at the broker's
next specification refresh, 60 s by default. The Compose ordering avoids the
wait at start-up.

Occasional warnings that are expected:

- A rare `Wake dropped unhandled: any committed rows wait for the cold
  reconciler` warning right after a report commit: a failed commit dropped a
  combined wake here. Harmless in this example: no row was committed and
  nothing waits.
- The submit timing `WARNING: ... p95 ... is above ... ms` line: expected on
  today's event broker until its ingest outbox pacing changes
  (constructorfabric/gears-rust#6222); the measurement lines around it appear
  in every run of the latency test.
- A failed feed open logs `feed closed; consumers stopped, groups deleted`
  without a preceding `feed opened`: the close path cleans up what the open
  had already built.

Worker notes:

- The worker readiness check assumes one consumer slot per tenant (worker
  parallelism 1); more slots would report ready after the first one joins.
- The `worker ready: every tenant consumer joined` line is logged per
  transition of a tenant's consumer, not once per pod.
- A failed consumer start retries over about 1.5 s of broker GETs before it
  surfaces as `worker consumer did not start; trying again`.

Feed frames:

- A built frame carries its position in the SSE `id` (for example
  `3.17.18`), never in `data`.
- One feed consumer that stops for good leaves half a feed with no signal:
  the other consumer keeps streaming, and the page notices only at the next
  feed open.

Every log line the reports service emits:

| Line | Meaning |
|---|---|
| `report request received` | the api accepted a submit |
| `report request published` | the request event reached the broker |
| `report request not published: the event broker cannot be reached` (warn) | the broker is unreachable; the caller gets 503 |
| `report request not published: the event broker limited the publish rate` (warn) | the broker is busy; the caller gets 503 |
| `report request not published: the event broker client failed` (error) | the broker client failed; the caller gets 500 |
| `reports listed for the page` | a page of the caller's reports was read |
| `report read` | one report was read |
| `report not found for the caller` | the id exists but another user owns it; the caller gets 404 |
| `report read failed: the reports database failed` (error) | a read failed in the database; the caller gets 500 |
| `report read failed: the authorization service did not answer` (error) | a read failed at the PDP; the caller gets 500 |
| `tenant activity read` | the tenant's report count was read |
| `feed opened` | a browser feed opened with its two consumers |
| `browser feed not opened: the api already serves 32 feeds` (warn) | the feed cap; the caller gets 429 |
| `browser feed not opened: the event broker cannot be reached` (warn) | the broker is unreachable; the caller gets 503 |
| `browser feed not opened: the event broker refused or failed it` (error) | the broker refused the open; the caller gets 500 |
| `feed cursor refused by the broker; reading from earliest` | the broker refused a resume position; the feed resets and owes the page a `cursor_reset` |
| `feed closed at its lifetime; the page reconnects with a fresh token` | the feed hit its lifetime cap |
| `feed closed; consumers stopped, groups deleted` | a feed's consumers were stopped and its groups deleted |
| `feed closed; a consumer group could not be deleted at the broker and stays without a member` (warn) | the delete failed; the group stays without a member |
| `report ready sent to the browser` | a `report_ready` frame was written |
| `tenant activity sent to the browser` | a `report_completed` frame was written |
| `page file not served: the api cannot read it` (error) | the page file could not be read; the caller gets 500 |
| `worker start failed; trying again` (warn) | a worker tenant's setup failed; it retries |
| `worker service token refused by the identity provider` (warn) | Keycloak refused a client-credentials token request |
| `worker sign-in failed` (warn) | Check `kind`. A rejected token or identity mismatch gives `not-accepted`. Pending discovery, a resolver outage or a resolver deadline gives `authn-unavailable`. Other resolver errors give `authn-failed`. An IdP transport failure or the overall sign-in timeout gives `unreachable`. An unusable IdP response or a failure to build the token provider or broker client gives `invalid-response`. |
| `worker joined its group` | a tenant's consumer joined its group |
| `worker ready: every tenant consumer joined` | the worker reports itself ready |
| `partitions reassigned` | a tenant's consumer reads a different partition set now |
| `resuming partition from the stored offset` | a partition starts from its stored offset |
| `event types prepared` | the worker's producer and consumer wiring holds the event types |
| `worker consumer did not start; trying again` (warn) | a consumer start failed; the supervisor retries |
| `worker consumer did not join its group in time; restarting it` (warn) | the join timed out; the consumer restarts |
| `worker consumer cannot re-join its group; restarting it` (warn) | a re-join failed; the consumer restarts |
| `stored consumer group is gone from the broker; creating a new one` | the broker lost the stored group; a fresh one is created |
| `report request cannot be decoded; skipped` (warn) | an undecodable event was skipped permanently |
| `report request cannot become a report; skipped` (warn) | an invalid request was skipped permanently |
| `report request was already processed; offset committed, nothing published again` | a redelivered request; the offset commits, nothing republishes |
| `report ready committed` | the report row, the offset and both events committed |
| `report transaction rolled back; the request will be delivered again` (warn) | the transaction failed; the broker redelivers the request |

## The browser reads the broker directly

The page's sections each follow one stream: "My reports" reads the api's
`/feed`, while "Tenant activity" and "Event stream" read the broker's
SSE through the edge - every browser visit is a broker consumer of its own,
beside the api's browser feed, not a second reader of it.

Each stream-fed section shows a connection indicator (`Connecting`, `Live`,
`Reconnecting`, `Unavailable`) derived from that stream's own state, never a
static status: open is `Live`, the backoff at its cap is `Unavailable`, a
stream connected once and not open is `Reconnecting`, and everything before
the first open is `Connecting`. "Tenant activity" and "Event stream" are two
views of the one browser subscription, so they show one shared indicator;
"My reports" follows the api's feed on its own. During an outage a section
keeps the data it already has under a non-Live indicator, so stale data and
actively updating data are distinguishable.

- One visit, one consumer: the page creates an anonymous consumer group at
  the broker, joins a subscription filtered to the `ReportCompleted` type,
  and deletes the group when the page unloads; a group a visit leaves
  behind ages out with retention.
- The page's Keycloak token already authenticates at the broker: the realm
  maps the `expense-reports` audience onto the `reports-web` client's
  tokens, and that is the audience the broker expects.
- The visit's checkpoint lives in the browser's `localStorage`: the last
  delivered offset per partition, tracked from the frames themselves (the
  SSE frames carry no `id`) and sent to the SEEK unchanged - `Exact` means
  "already processed", so the broker emits from the next offset. A first
  visit seeks `latest` and starts at now; the api seeds the activity count
  once, and every update after that arrives from the broker's stream - each
  delivered completion advances it, so the section keeps counting while the
  reports api is down.
- The broker refuses a position it cannot serve: the visit re-seeks that
  open once from `earliest` and refreshes the completion count once the
  replay has delivered the last stored event. The refresh reads the count
  from the api; when the api does not answer, the re-seed is skipped and the
  count keeps advancing from deliveries until a later replay.
- When the stream drops, the visit joins again and seeks its checkpoint,
  with a backoff that doubles from 1 s to at most 30 s.

The edge is one HAProxy service (`deploy/compose/haproxy/haproxy.cfg`): `/` goes to the
reports api and `/event-broker/` to the broker with the path forwarded
unchanged, so the page, the api and the broker share one origin and no CORS
is involved.

What an adopter copies from this example: an application-mediated SSE feed
with application-level authorization beside a direct broker subscription
with policy-controlled tenant-scoped delivery. A UI plugin can consume
either with the right credentials - the feed's readers pass the api's
per-user checks, the broker's readers pass the event policy.

## Production notes

- Keycloak: the example runs `start-dev` with its state on the Postgres
  database `keycloak` for the local demo. A deployment runs Keycloak in
  production mode with a certificate it does not share with the page.
- The page stores no token: `keycloak-js` keeps the login callback state
  (no token) under a `kc-callback-*` key in `localStorage` during the
  redirect, and the access token stays in memory.
- The platform credential: Compose uses the shared-secret provider, one
  `TOOLKIT_INTERNAL_SECRET` for every platform-plane call. A deployment
  switches `oop_http.internal_auth` to the `kube` provider (projected
  ServiceAccount tokens) and builds the binaries with their `k8s-auth`
  features.
- A Helm chart for deploying the example is planned; it will be filed once
  the example merges.
