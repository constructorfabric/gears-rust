# oop-harness

Shared multi-process test harness for out-of-process (OoP) gears (epic #6226, issue #6291).
A Rust library, used as a `dev-dependency`; `publish = false`.

It owns what is the same for every gear: choosing the executables under test, allocating
loopback addresses, spawning and supervising child processes, capturing their logs, polling
readiness with a bounded deadline, declaring a topology of two or more executables, and the
scenario matrix every out-of-process unit runs. A gear keeps its own config, fixtures and
assertions in a thin layer on top.

The helpers never wait for a fixed time: they poll with a deadline. A readiness probe
(`NodeSpec::ready`) has to check the process itself (`Process::require_live`), so that a child that
exited fails the start with its captured log.

Conventions the crate does not check: processes listen on loopback only, and their addresses
come from `ports`. A gear's config builder is responsible for both. Only `Process::bound_http`
rejects an address other than `127.0.0.1`.

## Modules

| Module | Use |
|---|---|
| `binary` | `validated_env_path(var)` (absolute, existing, executable), `env_path(var, purpose)` (set only) |
| `ports` | `ephemeral()` (`127.0.0.1:0`, the child reports its bound address), `free_loopback_addr()` |
| `home` | `Home` (temp dir with one sub-directory per process) |
| `process` | `Process::spawn(cmd, log_dir, name, ProcessOptions)`, `clean_command(bin)`; `stop`, `terminate`, `finish`, `exited`, `try_exit`, `require_live`, `require_owned`, `verify_identity`, `safe_log`, `bound_http`. Secrets (`Topology::secrets`, or `ProcessOptions::secrets` for a process spawned directly) make `safe_log`, and the accessors built on it, fail when one reaches a log |
| `poll` | The shared bounds: `STARTUP` (deadline for a process to become ready), `CALL` (one HTTP or gRPC call), `RECHECK` (interval between two probes) |
| `readiness` | `http_client()`, `flight_control_admitted(core, client, token, &AdmissionChecks)` |
| `directory` | `resolve_rest`, `resolve_grpc` (return what the directory answered, `None` for `NOT_FOUND`), `instances`; all with the platform token |
| `flight_control` | The `test-flight-control --features event-broker` host: `config`, `node` (pinned listeners, admission readiness, publishes `grpc` and `gateway`), `platform_auth`, `ADMISSION`, the tenant fixture identity |
| `matrix` | The per-gear scenario matrix: `GearUnit`, `Entry`, `Scenario`, `Credential`, `Outcome`, `run`, and the `oop_matrix!` macro |
| `topology` | `Topology`, `NodeSpec`, `Running`: N processes started in declaration order, config built from the endpoints earlier nodes published (example: the doctest in `src/topology.rs`), `restart` (endpoints must be unchanged; the replaced process's log is kept), `stop`, `logs` (replaced processes included), `screen_logs`, `shutdown` |
| `failure` | `catch_panics`, `render_logs`, `print_report`: print every process log when a scenario fails or panics |

## Scenario matrix

Every 1.0 gear's out-of-process unit runs the same six scenarios against a Flight Control host
(`matrix::Scenario`, one test each):

| Scenario | Asserts |
|---|---|
| `ready_and_resolvable` | `/readyz` answers ready for `READY_CACHE` (2.5 s) without an unready answer in between, so the last answer cannot be a report cached before the gear registered its health checks; the directory resolves every entry of the unit to its advertised endpoint and lists an instance of each gear |
| `consumer_call` | the test process, as a consumer in another process, builds the gear's own client on the directory-resolved endpoints and completes a contract round trip whose answer it checks (`GearUnit::round_trip`) |
| `refuses_bad_credentials` | one fixed probe request (`GearUnit::probe`, same route or RPC and connection for every credential) is refused (`401` / `UNAUTHENTICATED`) with no credential, with only the other plane's valid credential, with a well-formed bearer the `AuthN` plugin does not know (`WrongBearer`; skipped only for a unit with no tenant plane, `has_tenant_plane`, cluster) and with a platform token nobody accepts (waivable with `probes_wrong_platform` for a tenant-only listener, Event Broker); the same request with the valid credential is served |
| `recovers_from_gear_restart` | SIGKILL, then restart on the same address: a serving instance with an instance id not listed before the kill registers (the killed record outlives its process until its lease expires), and the consumer's existing client completes a round trip within `RECOVERY` |
| `graceful_shutdown` | SIGTERM: clean exit within `SHUTDOWN` (gears set `oop_http.drain_timeout_secs: DRAIN_TIMEOUT_SECS`), then within `DEREGISTER` (3 s, under the 6 s `LEASE_TTL`, so lease expiry cannot pass it) no entry resolves and no instance is listed |
| `survives_flight_control_restart` | Flight Control is killed and restarted on its pinned addresses; the directory comes back empty, the same gear process registers again (logs `REREGISTERED`, absent before the restart) and its consumer's round trip succeeds |

The topology is the `test-flight-control` executable built with its `event-broker` profile
(`E2E_FLIGHT_CONTROL_BINARY`; directory lease shortened to `LEASE_TTL`) and the gear. Credentials are per run; every log, including the logs of processes a
restart replaced, is screened for them on success and on failure (a leak is reported with the
original error), and on failure every log is printed. A start that fails
because a pinned port was taken meanwhile is retried once with fresh ports. Instances live in
`testing/e2e/oop-matrix/tests/`, one file per unit, behind that crate's `process-tests`
feature; `make test-oop-matrix` runs this crate's unit tests, builds the executables and runs
the instances one scenario at a time (CI:
the `e2e-event-broker-process` job in `.github/workflows/e2e.yml`).

| Unit | File | Executable | Round trip | Probe |
|---|---|---|---|---|
| Event Broker | `tests/event_broker.rs` | `cf-gears-event-broker-server --e2e-flight-control` (`E2E_EVENT_BROKER_BINARY`) | tenant plane: `RestBroker` creates a consumer group and reads it back | `GET /event-broker/v1/consumer-groups` |
| Cluster | `tests/cluster.rs` | `cluster-oop` (`E2E_CLUSTER_BINARY`) | platform plane: `RemoteClusterClient` cache put, then get and compare | `ClusterProfileApi/DescribeProfiles` |

### Adding a gear to the matrix

1. Add `testing/e2e/oop-matrix/tests/<gear>.rs` and a `[[test]]` entry with
   `required-features = ["process-tests"]` in that crate's `Cargo.toml` (plus the gear's SDK as a
   dev-dependency).
2. Implement `matrix::GearUnit` for a struct that pins its listeners in its constructor
   (`ports::free_loopback_addr`):
   - `node`: the gear process with its config (`oop_http.listen_addr`,
     `allow_loopback_advertise`, `internal_auth: fixture.platform_auth()`,
     `drain_timeout_secs: DRAIN_TIMEOUT_SECS`, clients pointed at
     `ctx.endpoint(flight_control::NODE, "gateway")`). The matrix names it `matrix::GEAR`, starts it
     after Flight Control and adds `TOOLKIT_DIRECTORY_ENDPOINT` and the `/readyz` readiness.
   - `readyz_base` and `entries`: one `Entry { gear_name, locator, advertised }` per gear the
     process registers (`Locator::Rest { gear }` or `Locator::Grpc { service }`).
   - `consumer` (the gear's client on the resolved endpoints, built once and reused across
     restarts), `round_trip` (a contract call that writes or reads state and checks the answer)
     and `probe` (one fixed request carrying exactly the given `Credential`, classified with
     `Outcome::from_http` or `Outcome::from_grpc`).
   - Optional hooks: `probes_wrong_platform` (return `false` only for a tenant-only listener, and
     say why), `has_tenant_plane` (return `false` only for a platform-only unit).
3. End the file with `oop_harness::oop_matrix!(MyGear::new()?);`.
4. Build the executable in `test-oop-matrix` (`gears-rust.mk`), pass its path in a
   `E2E_<GEAR>_BINARY` variable and add `--test <gear>`.

The matrix supervises one gear process. A process that registers several gears (the AuthZ plane)
lists one `Entry` per gear.

## Gear-specific process tests

Scenarios beyond the matrix (a gear's own wiring, refusal paths, role splits) stay in the
gear's test tree:

1. Add `oop-harness = { workspace = true }` to the gear's `[dev-dependencies]`.
2. Select binaries with `binary::validated_env_path` (Make sets the variables; see
   `test-event-broker-cutover*` in `gears-rust.mk`).
3. Write the gear's config builders and fixtures in the gear's test tree.
4. Build a `Topology` per scenario, or start each process with `Process::spawn`; assert; on failure
   print every log.
5. Wire a Make target and the `e2e.yml` job like the Event Broker ones.

The Event Broker suite (`gears/system/event-broker/event-broker-server/tests/common/cutover.rs`)
is the first user: it keeps the broker config, the owner and unknown bearer fixtures,
registry documents and EB assertions, and uses this crate for everything else, including
the Core config (`flight_control::config`). It drives the
lower-level `Process` API because its tests start, stop and re-start the broker with differing
arguments inside one test.

## Tests

`cargo nextest run -p oop-harness` runs unit tests with `/bin/sh` standing in for executables
(unix only).
