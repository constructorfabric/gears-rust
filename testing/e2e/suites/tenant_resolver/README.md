# Tenant resolver e2e suite

The end-to-end check of the tenant resolver out of process (the gear's [DESIGN
§3.8](../../../../gears/system/tenant-resolver/docs/DESIGN.md#38-deployment-topology)): the dedicated resolver's REST
role on the platform plane, a consumer without a resolver that reaches it through the directory, a second resolver whose
REST role is off and so is never listed, and the resolver hosted beside Account Management with AM's resolver plugin as
its backend. Self-managed (`launcher: pytest`): `conftest.py` builds and boots the processes below on loopback and tears
them down after the session.

| Process | Binary (package, features) | Config | Port |
|---|---|---|---|
| flight-control (edge + DirectoryService + types registry; no resolver linked) | `flight-control` (`cf-gears-flight-control`) | `config/oop-flight-control.yaml` | 8087, 50051 |
| dedicated resolver (`rest.enabled: true`, static plugin with the e2e tree) | `tenant-resolver-oop` (`cf-gears-tenant-resolver`, `oop_module`) | `config/oop-tenant-resolver.yaml` | 9096 |
| consumer without a resolver (authz-resolver + tr-authz-plugin) | `tr-authz-worker` (`cf-gears-tr-authz-plugin`, `e2e_worker`) | `config/oop-tr-authz-worker.yaml` | 9097 |
| second resolver, REST role off (TR-MIX-001 only) | `tenant-resolver-oop` | `config/oop-tenant-resolver-embedded.yaml` | 9098 |
| hosted resolver beside Account Management, no directory (TR-AM-* only) | `cf-gears-example-server` (`account-management,static-idp,static-authn,static-authz`, no default features, as `run_e2e.py` builds it) | `config/e2e-tenant-resolver-am.yaml` | 8089 |

Every process shares `oop_http.internal_auth`, and flight-control's api-gateway accepts it too: the resolver
publishes its plugin to flight-control's types registry with it, the worker presents it to the resolver, and the
tests present it as a platform caller.

## Scenario index

`Scenario ID range` reserves IDs for the section, including unused numbers.

| # | Scenario Group | Scenario ID range | Test file | Comment |
|---|---|---|---|---|
| 1 | [Dedicated resolver](scenarios/remote.md#dedicated-resolver) | `TR-DED-001`–`TR-DED-099` | [test_dedicated.py](test_dedicated.py) | Implemented (001–011) |
| 2 | [Consumer without a resolver](scenarios/remote.md#consumer-without-a-resolver) | `TR-CON-001`–`TR-CON-099` | [test_consumer.py](test_consumer.py) | Implemented (001–002); 002 is also the dedicated topology's unavailable resolver |
| 3 | [Mixed](scenarios/remote.md#mixed) | `TR-MIX-001`–`TR-MIX-099` | [test_mixed.py](test_mixed.py) | Implemented (001) |
| 4 | [Account Management backend](scenarios/hosted.md#account-management-backend) | `TR-AM-001`–`TR-AM-099` | [test_hosted_am.py](test_hosted_am.py) | Implemented (001–005) |

## Test scope

E2E scenarios show what only running processes can: the six operations over the wire against a real plugin, the
platform-plane middleware in front of them, the directory leading a consumer to the dedicated resolver and never to
one whose REST role is off, the consumer's answer while that resolver is gone, and AM's plugin over real storage
(status changes, a conversion to self-managed, soft delete, paging).

Everything else stays in Rust: the sanitized client's `normalize` for every category, peer text kept out of results
and logs, local-versus-REST equivalence, body limits and media types, OpenAPI coverage
(`tenant-resolver/tests/*.rs`, `tenant-resolver-sdk` tests).

## Execution rules

- Each scenario is bound to exactly one collected test function (`@pytest.mark.scenario`; parametrized cases count
  once). An unknown or doubled ID fails collection; so does an unbound one, unless tests were selected by node ID.
  The terminal summary lists each scenario's outcome.
- Expected answers are built from the tree in `helpers.py` and the tenant-resolver DESIGN, never from a server's answer.
  Responses are compared whole: `{status, content_type, cache_control, body}`. Only the lookup's order (not part of its
  contract) and the 503 text of authz-resolver (not this gear's) are left out.
- A mismatch reports the check and the numeric statuses, never a header, key or body value; a process failure names
  its log file and never quotes it.
- TR-CON-002 stops and restarts the resolver; TR-MIX-001 starts and stops the second resolver; the TR-AM module
  starts the hosted server and stops it after its last test. Tests run in file order and leave the topology up.
- TR-AM scenarios each create their own parent tenant through AM, so they do not see each other's tenants.
- Ports are fixed by the configs. A port in use fails the run.

## Run

```sh
make e2e-local SUITE=tenant-resolver

# Collection only; verifies scenario bindings.
.venv/bin/python -m pytest testing/e2e/suites/tenant_resolver --collect-only
```

The suite runs only with `TR_E2E=1`, which the make target sets through `e2e.yaml`. Process logs go to
`testing/e2e/logs/tr-e2e-*.log`.
