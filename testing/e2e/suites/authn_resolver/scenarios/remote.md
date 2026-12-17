# Remote AuthN topology scenarios

End-to-end scenarios for a worker without a local AuthN resolver ([AuthN Resolver DESIGN §3.8](../../../../../gears/system/authn-resolver/docs/DESIGN.md#38-deployment-topology)). The
worker's `authn-bridge` gear consumes `AuthNResolverApi` from `authn-resolver`, which
the directory resolves to the dedicated resolver process (`rest.enabled: true`), and
publishes the worker's tenant bearer authenticator over it. flight-control's embedded
resolver keeps `rest.enabled: false`: it is not advertised, so the worker never reaches
it. The edge accepts any bearer (static `accept_all`) and forwards it; the decision
under test is the worker's.

[Worker tests](../test_remote_authentication.py) cover 001–005. The [gateway test](../test_remote_gateway.py)
covers 006 with a separate Flight Control build that uses the dedicated resolver directly.

## Contents

- [Remote authentication](#remote-authentication)
  - [AUTHN-REM-001 — A known bearer reaches the worker as the subject the resolver mapped](#authn-rem-001--a-known-bearer-reaches-the-worker-as-the-subject-the-resolver-mapped)
  - [AUTHN-REM-002 — An unknown bearer is refused by the worker](#authn-rem-002--an-unknown-bearer-is-refused-by-the-worker)
  - [AUTHN-REM-003 — The resolver's routes are not served at the edge](#authn-rem-003--the-resolvers-routes-are-not-served-at-the-edge)
  - [AUTHN-REM-004 — A worker started before the resolver becomes ready when it registers](#authn-rem-004--a-worker-started-before-the-resolver-becomes-ready-when-it-registers)
  - [AUTHN-REM-005 — A stopped resolver makes requests unavailable, not unauthenticated](#authn-rem-005--a-stopped-resolver-makes-requests-unavailable-not-unauthenticated)
  - [AUTHN-REM-006 — Flight Control authenticates its own routes through the dedicated resolver](#authn-rem-006--flight-control-authenticates-its-own-routes-through-the-dedicated-resolver)

## Remote authentication

### AUTHN-REM-001 — A known bearer reaches the worker as the subject the resolver mapped

**Given:** the topology is up and the dedicated resolver's static plugin maps
`authn-e2e-user-token` to a fixed subject and tenant.

**When:** `GET /api-contracts-consumer/v1/whoami` through the edge with that bearer.

**Then:** `200` with exactly that subject and tenant: the worker's security context came
from the remote resolver.

### AUTHN-REM-002 — An unknown bearer is refused by the worker

**Given:** the topology is up.

**When:** `GET /api-contracts-consumer/v1/whoami` through the edge with a bearer the
resolver does not know (the edge accepts any bearer).

**Then:** a `401` Problem from the worker: a rejection is an authentication failure, not
`503` or `500`.

### AUTHN-REM-003 — The resolver's routes are not served at the edge

**Given:** the dedicated resolver is registered in the directory with its internal
routes.

**When:** `POST /authn-resolver/v1/authenticate` and
`POST /authn-resolver/v1/exchange-client-credentials` through the edge, each with a
valid tenant bearer (without one, the edge answers `401` for any unknown path).

**Then:** a `404` Problem naming the path, for each: internal routes are not published
at the edge.

### AUTHN-REM-004 — A worker started before the resolver becomes ready when it registers

**Given:** the resolver and the worker are stopped.

**When:** the worker starts alone, then the resolver starts.

**Then:** the worker's `/readyz` is `503` naming `authn-resolver` as unresolved until the
resolver registers, then `200`; the known bearer then reaches the worker route.

### AUTHN-REM-005 — A stopped resolver makes requests unavailable, not unauthenticated

**Given:** the topology is up and the known bearer reaches the worker route.

**When:** the resolver stops; then it starts again.

**Then:** while it is down the worker route answers a `503` Problem, not `401` (the
worker's readiness, once resolved, is not re-probed); after the restart the same bearer
succeeds again.

### AUTHN-REM-006 — Flight Control authenticates its own routes through the dedicated resolver

**Given** Flight Control runs without a resolver or plugin. Its directory and types registry
are available while the gateway reports `503` on `/readyz`.

**When** the dedicated resolver registers, readiness turns `200`. A known bearer can list
`/service-discovery/v1/gears`, a protected route on the gateway's own process.

**Then** the directory lists the gateway as compiled in and the resolver as out of process.
An unknown bearer gets `401`. The known bearer gets `503` during the outage and `200` after restart.
