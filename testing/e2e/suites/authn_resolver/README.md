# AuthN resolver e2e suite

The suite starts two [remote AuthN deployments](../../../../gears/system/authn-resolver/docs/DESIGN.md#38-deployment-topology)
on loopback, one per test module. The worker tests use all four processes below.
The gateway test runs only the dedicated resolver and Flight Control, built with
`--no-default-features` and [configured without a local resolver](../../../../config/oop-flight-control-remote-authn.yaml).
Each test module shuts down its processes before the next one starts. The remote
gateway build places its executable in `target/authn-remote-edge/debug` so the
default `target/debug/flight-control` keeps the embedded resolver.

| Process | Binary (package, features) | Config | Port |
|---|---|---|---|
| flight-control (edge + DirectoryService; embedded resolver, `accept_all`, not advertised) | `flight-control` (`cf-gears-flight-control`) | `config/oop-flight-control.yaml` | 8087, 50051 |
| PaymentApi provider (a readiness dependency of the worker) | `api-contracts-oop` (`cf-api-contracts`, `oop_module,grpc-server`) | `config/oop-api-contracts.yaml` | 9092, 9192 |
| dedicated resolver (`rest.enabled: true`, static tokens) | `authn-resolver-oop` (`cf-gears-authn-resolver`, `oop_module`) | `config/oop-authn-resolver.yaml` | 9095 |
| worker without a local resolver (consumer + `authn-bridge` gears) | `api-contracts-consumer-remote-authn-oop` (`cf-api-contracts-consumer`, `oop_remote_authn`) | `config/oop-api-contracts-consumer-remote-authn.yaml` | 9096 |

The worker and the gateway use `oop_http.internal_auth` for their outgoing
workload credentials when calling the dedicated resolver.

## Scenario index

`Scenario ID range` reserves IDs for the section, including unused numbers.

| # | Scenario Group | Scenario ID range | Test file | Comment |
|---|---|---|---|---|
| 1 | [Worker](scenarios/remote.md#remote-authentication) | `AUTHN-REM-001`–`AUTHN-REM-005` | [test_remote_authentication.py](test_remote_authentication.py) | 003 covers both internal operations |
| 2 | [Gateway](scenarios/remote.md#authn-rem-006--flight-control-authenticates-its-own-routes-through-the-dedicated-resolver) | `AUTHN-REM-006` | [test_remote_gateway.py](test_remote_gateway.py) | The gateway authenticates a directory request without a worker. |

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
- Compare deterministic responses, including Problems, as `{status, content_type, body}`.
  The live directory includes dynamic instance IDs. Check the gateway and resolver
  deployment modes in its response.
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
