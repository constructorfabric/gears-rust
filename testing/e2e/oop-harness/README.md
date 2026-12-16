# oop-harness

Shared multi-process test harness for out-of-process (OoP) gears (epic #6226, issue #6291).
A Rust library, used as a `dev-dependency`; `publish = false`.

It owns what is the same for every gear: choosing the executables under test, allocating
loopback addresses, spawning and supervising child processes, capturing their logs, polling
readiness with a bounded deadline, and declaring a topology of two or more executables. A gear
keeps its own config, fixtures and assertions in a thin layer on top.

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
| `topology` | `Topology`, `NodeSpec`, `Running`: N processes started in declaration order, config built from the endpoints earlier nodes published (example: the doctest in `src/topology.rs`), `restart` (endpoints must be unchanged; the replaced process's log is kept), `stop`, `logs` (replaced processes included), `screen_logs`, `shutdown` |
| `failure` | `catch_panics`, `render_logs`, `print_report`: print every process log when a scenario fails or panics |

## Adding a gear (AuthZ plane, account-management, CredStore, OAGW)

1. Add `oop-harness = { workspace = true }` to the gear's `[dev-dependencies]`.
2. Select binaries with `binary::validated_env_path` (Make sets the variables; see
   `test-event-broker-cutover*` in `gears-rust.mk`).
3. Write the gear's config builders and fixtures in the gear's test tree.
4. Build a `Topology` per scenario, or start each process with `Process::spawn`; assert; on failure
   print every log (`Running::logs`, `failure::catch_panics`, `failure::print_report`).
5. Wire a Make target and the `e2e.yml` job like the Event Broker ones.

The Event Broker suite (`gears/system/event-broker/event-broker-server/tests/common/cutover.rs`)
is the first user: it keeps the Core and broker config, the owner and unknown bearer fixtures,
registry documents and EB assertions, and uses this crate for everything else.

## Tests

`cargo nextest run -p oop-harness` runs unit tests with `/bin/sh` standing in for executables
(unix only).
