# Tenant Resolver E2E suite

Run all three groups with `make e2e-local SUITE=tenant-resolver`. Pytest manages the processes on
loopback and stops them after the tests.

| Group | Scenarios | Tests | Coverage |
|---|---|---|---|
| [Dedicated](scenarios/remote.md#dedicated-resolver) | TR-DED-001–011 | [test_dedicated.py](test_dedicated.py) | All six REST operations, paging, validation, workload credentials and edge visibility |
| [Consumer](scenarios/remote.md#consumer-without-a-resolver) | TR-CON-001–002 | [test_consumer.py](test_consumer.py) | Directory discovery, subtree evaluation, resolver outage and recovery |
| [Account Management](scenarios/account_management.md) | TR-AM-001–005 | [test_account_management.py](test_account_management.py) | Creation, suspension, conversion to self-managed, soft deletion and paging over SQLite |

## Processes

Dedicated and Consumer share the first three processes. The Account Management group runs independently.
It writes through the Account Management API and reads through the resolver on the same server.
The AM plugin is the only tenant source in that process.

| Process | Config | Ports |
|---|---|---|
| `flight-control` (edge, directory and types registry) | [oop-flight-control.yaml](../../../../config/oop-flight-control.yaml) | 8087, 50051 |
| `tenant-resolver-oop` (static tree) | [oop-tenant-resolver.yaml](../../../../config/oop-tenant-resolver.yaml) | 9096 |
| `tr-authz-worker` (AuthZ with no local tenant resolver) | [tr-authz-worker.yaml](config/tr-authz-worker.yaml) | 9097 |
| `cf-gears-example-server` (Account Management and Tenant Resolver) | [account-management.yaml](config/account-management.yaml) | 8089 |

The [Rust integration tests](../../../../gears/system/tenant-resolver/tenant-resolver/tests/remote_role.rs)
run embedded and dedicated resolvers together and check that only the dedicated resolver appears in the directory.

## Execution rules

- Each scenario is bound to exactly one collected test function (`@pytest.mark.scenario`; parametrized cases count
  once). An unknown or doubled ID fails collection; so does an unbound one, unless tests were selected by node ID.
  The terminal summary lists each scenario's outcome.
- Expected answers are built from the tree in `helpers.py` and the tenant-resolver DESIGN, never from a server's answer.
  Responses are compared whole: `{status, content_type, cache_control, body}`. Only the lookup's order (not part of its
  contract) and the 503 text of authz-resolver (not this gear's) are left out.
- A mismatch reports the check and the numeric statuses, never a header, key or body value; a process failure names
  its log file and never quotes it.
- TR-CON-002 stops and restarts the dedicated resolver and verifies that the worker recovers.
- TR-AM scenarios each create their own parent tenant through AM, so they do not see each other's tenants.
- Ports are fixed by the configs. A port in use fails the run.

## Check scenario bindings without starting any processes

```sh
.venv/bin/python -m pytest testing/e2e/suites/tenant_resolver --collect-only
```

The suite runs only with `TR_E2E=1`, which the make target sets through `e2e.yaml`. Process logs go to
`testing/e2e/logs/tr-e2e-*.log`.
