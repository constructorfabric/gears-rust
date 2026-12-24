---
status: accepted
date: 2026-12-14
---

# Client-Side Circuit Breaker in Generated Contract Clients

> **Implementation:** `libs/toolkit-contract/src/runtime/breaker.rs`, `grpc/mod.rs` (`GrpcEndpointFailure`) and the `circuit_breaker` client setting in `wiring.rs`, on top of `libs/toolkit-resilience`.

**ID**: `cpt-cf-binding-adr-client-circuit-breaker`

## Table of Contents

1. [Context and Problem Statement](#context-and-problem-statement)
2. [Decision Drivers](#decision-drivers)
3. [Considered Options](#considered-options)
4. [Decision Outcome](#decision-outcome)
5. [Pros and Cons of the Options](#pros-and-cons-of-the-options)
6. [More Information](#more-information)

## Context and Problem Statement

DESIGN §1.3 marks circuit breaking as "Recommended" for remote-capable contracts (Api / Backend), and
DESIGN §7 *Remote Backend Unavailability* deferred the mechanism to a separate ADR.

Before this change a generated client had a per-call timeout, `#[retryable]` retry with backoff, and a
concurrency limit (`max_concurrent_requests`), but nothing that remembered failures across calls.
A provider that is down for minutes still cost every call its full timeout, often several times
over.

The breaker itself, its crate, state machine, tower layer, config and defaults, is a toolkit
decision: [toolkit ADR-0005](../../../adrs/toolkit/0005-toolkit-client-circuit-breaker.md)
(`cpt-toolkit-adr-client-circuit-breaker`). This ADR records how the generated contract clients use
it: where the contract declares anything, what counts as a failure for a contract call, how state is
kept per endpoint, and how it is configured per dependency.

Scope. Issue #5561 asked for three mechanisms: a circuit breaker, a retry budget, and deadline
propagation. This ADR decides the circuit breaker and records the per-attempt deadline that bounds
remote calls for Platform 1.0 ([Deadlines](#deadlines)). The retry budget (retries as a share of
traffic across call layers) is deferred to gears-platform-next, as #5561 records. Deadline
propagation (passing the caller's remaining time downstream) is outside this ADR: it changes what
travels between gears and what a server does with it, not how a client counts failures, so it
needs its own decision. Without it every hop is still bounded by its own deadline; a nested call
is only not shortened by the time its caller has left.

Note on numbering: `docs/arch/toolkit-oop/ADR/` also has an ADR-0009
(`cpt-cf-adr-instance-addressable-discovery`). Cross references to either use the `cpt-` id.

## Decision Drivers

* **Thresholds are deployment config, not contract.** The contract author knows which methods must
  never be counted (long polls); the operator knows the traffic and the provider's recovery time.
* **Classify by transport outcome, not by domain error.** A business error or a canonical Problem
  means the provider answered. Counting those would open breakers all the way up the call chain when
  one dependency deep down is out.
* **State per endpoint.** One bad instance among several must not cut off the healthy ones, and the
  directory's round-robin must not reset the state.
* **Same behaviour for REST and gRPC** projections of a contract.
* **Fail fast with a canonical error** that tells the caller when to try again.
* **No code in the consumer.** A gear that consumes a contract gets the breaker without writing
  anything.

## Considered Options

* **Option A**: Thresholds on the contract: `#[circuit_breaker(failure_ratio = …, open_for = …)]` on
  the trait or method, config may override (MicroProfile Fault Tolerance style).
* **Option B**: The contract only marks methods to skip, `#[circuit_breaker(skip)]`; every number is
  in config per dependency, in `clients.consumes` / `clients.provides` (Resilience4j style).
* **Option C**: No breaker in generated clients; a gear that wants one wraps its client by hand.

## Decision Outcome

Chosen option: **Option B — `skip` in the contract, numbers in config, on by default.**

The contract author cannot know the traffic, the number of provider instances or the provider's
recovery time of each deployment; the same contract is consumed by gears with very different load.
What the author does know is which methods are expected to time out. Option C leaves every consumer
without protection until someone notices a cascade.

### Where the breaker sits in generated clients

Per attempt, inside the retry loop, so every attempt of a `#[retryable]` call is checked and counted
(toolkit ADR-0005, *Placement*):

* **REST**: `HttpClientBuilder::with_attempt_layer`. Generated clients switch the `toolkit-http`
  retry off and retry in the contract runtime, so the slot sees one attempt at a time.
* **gRPC**: the tonic channel is wrapped (`toolkit_contract::grpc::GrpcChannel`, built by
  `guard_channel`), for `new`, `connect` and `connect_lazy` alike.

The REST unary path had a race: the SDK's own per-attempt timer always fired before the transport
timeout, so a timed-out attempt reached the breaker as a dropped call and counted for nothing.
`send_unary` now lets the transport timeout end the header phase; the outer timer keeps a 50 ms
grace and still bounds the whole attempt, body included.

A fixed grace was not enough. Auth, the buffer and the concurrency limiter run before the
transport timer starts; when they took more than 50 ms (a token fetch, a loaded CI runner) the
outer timer still fired first. The outer timer of `send_unary` and of a stream open now runs from
the moment the attempt reaches the attempt layer, marked there (`AttemptStart`), and falls back to
the call start only while the attempt has not arrived. Time spent before the transport is no
longer taken from the backend's budget, and an attempt that never arrives is still bounded.

### Classification (`toolkit_contract::runtime::breaker`, `grpc::GrpcEndpointFailure`)

| Outcome | REST | gRPC |
|---------|------|------|
| **Failure** | connect, TLS and transport errors; transport timeout (`HttpError::Timeout`); proxy refused the `CONNECT` tunnel; 502/503/504 without `application/problem+json` | any channel error (connect, reset, attempt deadline before the response headers); trailers-only `UNAVAILABLE` or `DEADLINE_EXCEEDED` without `x-toolkit-problem-bin` |
| **Success** (the provider answered) | every other response, including a canonical Problem with status 503, 429 and 500 | every other response, including a canonical Problem and `RESOURCE_EXHAUSTED` |
| **Not seen or not counted** | `Overloaded` (shed by the client's own limiter before the attempt), credential errors, a misconfigured proxy or its `407`, `Unresolved` (no endpoint, or a failed or stalled directory lookup: no client yet), cancelled calls | `Unresolved`, credential errors (metadata is attached before the channel), an attempt whose deadline passed while it waited for channel readiness, cancelled calls |

A request marked `#[circuit_breaker(skip)]` bypasses the breaker on both transports.

### Rejection

An open breaker fails the attempt with `TransportError::CircuitOpen { retry_after }` without touching
the network. It is **not transient**: an in-call retry loop or a stream reconnect stops at once
instead of being refused again. It maps to canonical `ServiceUnavailable` with `retry_after` (whole
seconds, rounded down, at least 1), which the REST server renders as a 503 Problem with
`Retry-After`. A caller one hop further up sees a Problem and counts it as an answer, so the
breakers do not cascade.

### Deadlines

Every generated client has a per-attempt deadline, `ClientConfig::timeout`: 30 s by default
(`ClientConfig::new`), set per client with the `timeout` tuning key. It does not bound the logical
call: there is no whole-call budget across the attempts and backoff delays of a `#[retryable]`
call. The deadline is not sent to the server, neither as a REST header nor as gRPC `grpc-timeout`.

`#[circuit_breaker(skip)]` does not lift the deadline. It only takes the call out of the breaker: a
marked unary call (a long poll, for example) or stream open is still cut off at `timeout`, on REST
and gRPC. A client whose long polls take longer needs a larger `timeout`.

* **REST**: the `toolkit-http` timeout layer, set to `timeout`, bounds the connect and the wait
  for the response headers, so a timed-out attempt reaches the breaker as a timeout. The outer
  timer of `send_unary` (`timeout` plus the 50 ms grace above) also bounds the body. Both start
  in the attempt layer, so auth and the client's queue do not count; an attempt that has not
  reached the attempt layer is cut off after the same time, counted from the start of the attempt.
  The wait for the headers of a stream open is bounded the same way. If they carry an error status,
  reading the error body gets a fresh `timeout`, so a failed open attempt can take about twice
  `timeout`. An open stream is bounded by `stream_idle_timeout` (60 s by default), which limits the
  silence on the wire, not the wait for an item: any received bytes, an SSE keepalive comment
  included, restart it. A server that sends only keepalives can hold a consumer without an item
  for as long as it likes, by design: the stream is quiet but alive.
* **gRPC**: the generated client's channel (`GrpcChannel`, built by `guard_channel` for `new`,
  `connect` and `connect_lazy` alike) has a deadline layer, `DeadlineChannel`, under the breaker.
  Each attempt has one deadline (`BoundedCall`), `timeout` after the request is built and its
  credentials are attached, so the wait for channel readiness, the channel's queue and a connect
  count against it. The connect itself is limited to 10 s only on a channel built by `connect` or
  `connect_lazy`; a channel passed to `new` keeps whatever connect timeout its builder set.

  `DeadlineChannel` ends the wait for the response headers: a header stall fails the attempt with
  an error the breaker counts, and `map_call_status` maps it to `TransportError::Timeout`.
  `BoundedCall` runs the whole call to the same deadline plus a 50 ms grace, for what the channel
  does not see, and also fails with `TransportError::Timeout`:
  * before the request enters the channel, the wait for readiness behind a full queue. The breaker
    does not count it; the requests that fill the queue are counted. A channel that becomes ready
    after the deadline, within the grace, does not send the request, and that is not counted
    either;
  * after the headers of a unary call, the message and the trailers. The breaker classified the
    attempt at the headers and does not count the stall, as on REST.

  A stream open is over at the response headers, so its items are never bounded by `timeout`.
  tonic's own `Endpoint::timeout`, set by `configured_endpoint`, starts later and is only a
  backstop.
* **Directory lookup**, REST and gRPC: a `DirectoryResolvingClient` looks its endpoint up once per
  logical call or stream open, before the first attempt and outside the retry loop.
  `resolve_within` bounds the whole lookup by the client's `timeout`, so a directory that sends
  its response headers and then stalls cannot hold the call. The caller gets
  `TransportError::Unresolved` (canonical `ServiceUnavailable`, transient), as for any failed
  lookup, and no breaker counts it: the provider was not called. A memoized or static answer
  starts no timer. A resolved call therefore takes at most one `timeout` more than its attempts
  and their backoff.

**The one exception: an open gRPC server stream.** A stream lives as long as its consumer reads it,
so a total deadline would cut healthy streams; the open is bounded as above, but the generated gRPC
client has no idle deadline yet (`stream_idle_timeout` is REST-only). HTTP/2 keepalive (30 s
interval, 10 s timeout) detects only a dead peer, not a live server that stops sending. On REST such
a server is cut off after `stream_idle_timeout` of silence. This is the one gap in the generated
clients against a bounded deadline on every remote call; no transport bounds the wait for a single
item of a live stream. Hand-written clients are outside this ADR and set their own deadlines.
cluster-sdk's client sets none per RPC on purpose (a lock waits on the server, a watch is
long-lived); it bounds the connect and, through `resolve_within`, the directory lookup, each by 5 s.

Not decided here: a whole-call budget and deadline propagation (see the scope note in the
Context).

### State per endpoint

* A `DirectoryResolvingClient` (`<Contract>RestResolvingClient`, `<Contract>GrpcResolvingClient`)
  keeps one client per endpoint URI, up to 16, each with its own breaker named `<gear>@<uri>`,
  where `<gear>` is the providing gear (`ResolveTarget::gear`). The directory's round-robin reuses
  them instead of rebuilding clients and resetting breakers. A static `endpoint` override in
  `clients.consumes` (ADR-0004), `endpoint` or, for gRPC, `grpc_endpoint`, is still a resolving
  client, with a fixed resolver, so it gets a breaker named `<gear>@<endpoint>` too.
* An attempt classified as a failure calls `EndpointResolver::invalidate(target)`, at most once per
  second per endpoint, so the next call asks the directory again instead of waiting out the
  resolver's cache TTL (1.5 s). When the directory has no live endpoint, or the lookup
  fails or times out, all cached clients and their breakers are dropped.
* A client wired by `#[toolkit::provides]` (`clients.provides`, one static endpoint) has one breaker,
  named `<gear>:<Contract>`, where `<gear>` is the gear whose config wires the client.

### Contract surface: `#[circuit_breaker(skip)]`

The only breaker attribute on a contract. It goes on a REST or gRPC projection method whose
failures say nothing about the provider, such as a long poll that is expected to time out. The
generated client marks the request (`SkipCircuitBreaker` in the request extensions) and the layer
lets it through uncounted. Any other argument is a compile error that points to the config key.

### Configuration

`circuit_breaker` is a `ClientTuning` field, so it exists wherever tuning does. Its keys and
defaults are those of `CircuitBreakerConfig` (toolkit ADR-0005, *Configuration and Defaults*):

```yaml
gears:
  orders:
    clients:
      defaults:
        circuit_breaker: { open_for: "30s" }   # every client of this gear
      consumes:
        billing:
          timeout: "5s"
          circuit_breaker:
            consecutive_failures: 5   # trip on k failures in a row; open_for still 30s
      provides:
        payment_api:
          transport: rest
          endpoint: "http://payments:8080"
          circuit_breaker: { enabled: false }
```

`clients.defaults` is merged under each entry key by key (ADR-0004). A missing key keeps the
defaults; `{ enabled: false }` turns the breaker off for that client. An
invalid value fails config parsing, which is a boot error.

**Turning it off under a service mesh.** Where the mesh already ejects failing endpoints (Envoy or
Istio outlier detection), set `circuit_breaker: { enabled: false }` in `clients.defaults` for every
client of a gear, or per entry. There is no process-wide switch; each gear's `clients` section is
set. With `enabled: false` the REST client gets no breaker in its attempt slot, and the gRPC
channel gets a pass-through breaker that neither counts nor rejects. The endpoint-failure hook
differs: on REST it goes with the breaker, so a failing endpoint is looked up again only after
the resolver's cache TTL; the gRPC pass-through layer still classifies attempts and runs the hook.

**On by default.** Every client built through wiring gets a breaker: `#[toolkit::consumes]` and
`#[toolkit::provides]`, REST and gRPC, and any `<Contract>…ResolvingClient` built by hand.
`ClientConfig::new()` has none; `ClientConfig::with_circuit_breaker` adds one.

The split between contract and config follows Resilience4j; per-endpoint state follows Envoy
outlier detection. The comparison with other libraries is in toolkit ADR-0005.

### Observability

Generated clients attach no `CircuitBreakerObserver`, so they export no
`resilience.circuit_breaker.*` metrics (toolkit ADR-0005, *Observability*). State changes are
logged by `toolkit-resilience` through `tracing`, with the breaker name in the `breaker` field:
`warn` "circuit breaker opened" (with `open_for`), `debug` "circuit breaker half-open", `info`
"circuit breaker closed". A refused call surfaces as `ServiceUnavailable` with the detail "circuit
breaker open: recent calls to the provider failed".

The per-endpoint names (`<gear>@<uri>`) suit logs and rejections. As a metric attribute a name
that carries a resolved address grows with every redeploy (toolkit ADR-0005, *Consequences*), so
exporting breaker metrics from generated clients needs a bounded name first. That is a follow-up.

### Consequences

* **Behaviour change for existing REST consumers and providers.** Every client built through
  `#[toolkit::consumes]` or `#[toolkit::provides]` now has a breaker with no config change. During a
  mass provider failure, calls fail fast with `ServiceUnavailable` (503 with `Retry-After` when
  propagated) instead of waiting out their timeouts and retries, and a caller that matched on a
  timeout sees `ServiceUnavailable` while the breaker is open. `{ enabled: false }` restores the old
  behaviour per dependency.
* Long polls and other calls that are expected to time out must be marked `#[circuit_breaker(skip)]`;
  otherwise their timeouts open the breaker.
* Counting is per attempt: a `#[retryable]` call that makes three attempts against a dead endpoint
  records three failures.
* A failed directory lookup drops the cached clients, so their breakers start closed again on
  the next resolved call.
* Hand-written clients do not get a breaker. cluster-sdk's gRPC client (one channel for four
  services) can add `CircuitBreakerLayer` to its channel later.
* A gRPC status sent in trailers after the response headers (a server-streaming error, or a server
  that sends headers first) is not classified. tonic servers send unary errors trailers-only, which
  the classifier sees. Likewise a REST or gRPC stream that fails after its response head is not
  counted.

### Confirmation

* REST classification and placement: unit tests in `libs/toolkit-contract/src/runtime/breaker.rs`
  and `libs/toolkit-contract/tests/circuit_breaker_rest.rs` (gateway errors open the breaker and it
  then refuses without sending; a Problem 503 is not counted; a refused connection counts and runs
  the failure hook; a timed-out attempt reaches the breaker; a marked request bypasses it).
* gRPC classification: unit tests in `libs/toolkit-contract/src/grpc/mod.rs`, and
  `examples/toolkit/api-contracts/api-contracts/tests/grpc_breaker.rs` (a bare `UNAVAILABLE` opens
  the breaker, one carrying a Problem does not, a `skip` method is neither counted nor refused).
* gRPC recovery: `a_dead_provider_opens_the_breaker_and_it_closes_after_recovery` in
  `examples/toolkit/api-contracts/api-contracts/tests/grpc_resolving.rs`.
* gRPC deadline: `examples/toolkit/api-contracts/api-contracts/tests/grpc_deadline.rs` (a server
  that withholds the response headers is cut off at the deadline, the breaker counts the failure,
  and the caller sees `TransportError::Timeout`; a server that sends the headers and then stalls
  the message is cut off at the deadline too; a stream open that waits for channel readiness or
  for the headers is cut off, in both open shapes, and an item that comes later than `timeout`
  still arrives). The generated calls are checked in the `grpc_contract.rs` unit tests.
* Lookup deadline: `a_stalled_lookup_ends_after_the_client_timeout` (REST and gRPC targets) and
  `an_answer_ready_at_once_starts_no_timer` in `resolving.rs`,
  `a_stalled_directory_lookup_ends_unary_calls_and_stream_opens` in `grpc_deadline.rs`.
* Macro: `#[circuit_breaker(skip)]` marks only the annotated method, and any other argument is
  rejected (`grpc_contract.rs` unit tests; REST shares `support::parse_circuit_breaker_skip`).

## Pros and Cons of the Options

### Option A: Thresholds on the contract

* Good, because the protection is visible in the contract source.
* Bad, because the author picks numbers for traffic and recovery times they do not see; each
  deployment would override them anyway.
* Bad, because a threshold change becomes an SDK release.

### Option B: `skip` in the contract, numbers in config (chosen)

* Good, because the contract carries only what its author knows, and the operator tunes the rest
  per dependency without a rebuild.
* Good, because every wired client is protected with no code and no config.
* Bad, because the default is a behaviour change for existing consumers (see Consequences).

### Option C: No breaker in generated clients

* Good, because nothing changes for existing consumers.
* Bad, because each gear has to wire the layer itself, and most will not until after an incident.
* Bad, because a hand-written wrapper cannot see attempts inside the generated retry loop.

## More Information

* Breaker mechanism: [toolkit ADR-0005](../../../adrs/toolkit/0005-toolkit-client-circuit-breaker.md)
  (`cpt-toolkit-adr-client-circuit-breaker`).
* DESIGN §1.3 *Operational Semantics* and §7 *Remote Backend Unavailability*:
  [`../DESIGN.md`](../DESIGN.md).
* `cpt-cf-binding-adr-consumer-wiring` —
  [`0004-cpt-cf-binding-adr-consumer-wiring.md`](./0004-cpt-cf-binding-adr-consumer-wiring.md):
  the directory-resolving clients and the `clients` config section.
* `cpt-cf-binding-adr-grpc-projection` —
  [`0008-cpt-cf-binding-adr-grpc-projection.md`](./0008-cpt-cf-binding-adr-grpc-projection.md):
  the generated gRPC client and its channel.
* Integration: `libs/toolkit-contract/src/runtime/breaker.rs`, `src/grpc/mod.rs`
  (`GrpcChannel`, `guard_channel`, `GrpcEndpointFailure`, `DeadlineChannel`, `BoundedCall`,
  `configured_endpoint`, `map_call_status`), `src/runtime/client.rs` (`send_unary`,
  `map_send_error`), `src/runtime/config.rs` (`ClientConfig::timeout`),
  `src/runtime/resolving.rs` (`resolve_within`), `src/wiring.rs` (`ClientTuning::circuit_breaker`,
  `ClientTuning::circuit_breaker_for`);
  `libs/toolkit/src/clients_config.rs` (the `clients` section and the `defaults` merge).
* Follow-ups, not part of this decision:
  * retry budget, deferred to gears-platform-next (#5561);
  * deadline propagation and a whole-call budget, which need their own decision;
  * breaker metrics for generated clients, under a bounded name;
  * an idle deadline for gRPC server-stream items;
  * counting a stall after the response headers: the breaker classifies at the headers, so the
    permit would have to follow the body (also needed for statuses sent in trailers after the
    headers);
  * a failed directory lookup drops every cached client and so resets their breakers
    (`DirectoryResolvingClient::resolved` calls `clear()` on a lookup error, not only when no
    endpoint is live);
  * the same endpoint-failure hook on REST and gRPC when the breaker is off.
