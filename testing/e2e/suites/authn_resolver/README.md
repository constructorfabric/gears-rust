# AuthN resolver e2e suite

The committed end-to-end check of the remote AuthN topology ([AuthN Resolver DESIGN §3.8](../../../../gears/system/authn-resolver/docs/DESIGN.md#38-deployment-topology)): a worker
without a local resolver authenticates every bearer through the dedicated resolver
process, found in the directory. Self-managed (`launcher: pytest`): `conftest.py` builds
and boots the processes below on loopback and tears them down after the session.

| Process | Binary (package, features) | Config | Port |
|---|---|---|---|
| flight-control (edge + DirectoryService; embedded resolver, `accept_all`, not advertised) | `flight-control` (`cf-gears-flight-control`) | `config/oop-flight-control.yaml` | 8087, 50051 |
| PaymentApi provider (a readiness dependency of the worker) | `api-contracts-oop` (`cf-api-contracts`, `oop_module,grpc-server`) | `config/oop-api-contracts.yaml` | 9092, 9192 |
| dedicated resolver (`rest.enabled: true`, static tokens) | `authn-resolver-oop` (`cf-gears-authn-resolver`, `oop_module`) | `config/oop-authn-resolver.yaml` | 9095 |
| worker without a local resolver (consumer + `authn-bridge` gears) | `api-contracts-consumer-remote-authn-oop` (`cf-api-contracts-consumer`, `oop_remote_authn`) | `config/oop-api-contracts-consumer-remote-authn.yaml` | 9096 |

The worker and the resolver share `oop_http.internal_auth`: the worker presents it as
its workload credential, the resolver's internal routes require it.

## Scenario index

`Scenario ID range` reserves IDs for the section, including unused numbers.

| # | Scenario Group | Scenario ID range | Test file | Comment |
|---|---|---|---|---|
| 1 | [Remote authentication](scenarios/remote.md#remote-authentication) | `AUTHN-REM-001`–`AUTHN-REM-099` | [test_remote_authentication.py](test_remote_authentication.py) | Implemented (001–005; 003 covers both internal operations) |

## Test scope

E2E scenarios show what only the running processes can: the directory choosing the
dedicated resolver over the embedded one, the edge forwarding a bearer the worker then
decides on, readiness following the resolver's registration, and the worker's answer
when the resolver is gone.

Everything else stays in Rust: workload credential refusal on the resolver's routes,
the full DESIGN §3.3 status and Problem matrix, a slow resolver and
`DeadlineExceeded`, the SDK cache, conditional S2S exchange with
`replace_if_token_sha256`, wire goldens and local-versus-REST equivalence
(`authn-resolver/tests/remote_*.rs`, `authn-resolver-sdk/tests/`).

## Execution rules

- Each scenario is bound to exactly one collected test function
  (`@pytest.mark.scenario`; parametrized cases count once). An unknown or doubled ID
  fails collection; so does an unbound one, unless tests were selected by node ID. The
  terminal summary lists each scenario's outcome.
- Responses are compared whole: `{status, content_type, body}` as one value, Problems
  and readiness included. Nothing is masked; every body here is deterministic.
- A mismatch reports the check and the numeric statuses, never a header, key or body
  value; a process failure names its log file and never quotes it.
- AUTHN-REM-004 and AUTHN-REM-005 stop and start the resolver and the worker; tests run
  in file order and leave the topology up.
- Ports are fixed by the configs. A port in use fails the run.

## Run

```sh
make e2e-local SUITE=authn-resolver

# Collection only; verifies scenario bindings.
.venv/bin/python -m pytest testing/e2e/suites/authn_resolver --collect-only
```

The suite runs only with `AUTHN_E2E=1`, which the make target sets through `e2e.yaml`.
Process logs go to `testing/e2e/logs/authn-e2e-*.log`.
