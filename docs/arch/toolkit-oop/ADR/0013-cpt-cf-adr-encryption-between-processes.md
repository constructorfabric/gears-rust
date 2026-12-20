---
status: proposed
date: 2026-12-13
---

# Encryption Between Processes — Native TLS/mTLS, or a Declared Service Mesh

**ID**: `cpt-cf-adr-encryption-between-processes`

**Scope of this proposal.** The configuration and guarantees below are the target for
[#6470](https://github.com/constructorfabric/gears-rust/issues/6470). See [current behavior](#context-and-problem-statement)
for the baseline on main.

For both deployment models and examples, see [mTLS architecture for Gears processes](../../../toolkit_unified_system/17_mtls_between_processes.md).

## Decision Summary

* **Two allowed protections.** ToolKit gains native TLS/mTLS for REST and gRPC between processes, configured through
  named PEM bundles. A declared external mesh is the alternative; native TLS then stays off. Both are off by default
  (`tls.between_processes: none`).
* **Secure installation profile.** `tls.secure_profile: true` requires `native` with `client_auth: required` or a
  declared `mesh` for non-local traffic. The operator must enforce mesh policy. ToolKit cannot check the proxy path.
* **Fail closed.** Bad certificate material stops start-up; a client that requires TLS never sends credentials over
  `http`; a failed handshake never falls back to plaintext.
* **Transport only.** mTLS protects the channel and authenticates the peer to the installation CA. Both auth planes
  keep validating their own credentials; certificate-derived workload identity stays ADR-0006's SPIFFE phase.
* **Both transports.** REST stays the default for tenant calls ([ADR-0002](0002-cpt-cf-adr-rest-first-oop.md)); the
  opt-in gRPC projection gets the same bundle shape and guarantees.
* **Discovery.** Endpoints resolved through the directory are checked against the mode and profile at connect time,
  not only at start-up. Each consumer's remote client keeps its own TLS context and identity
  ([contract-binding ADR-0004](../../toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)).
* **Rotation without restart** by polling the bundle files; CA rotation uses an overlapping trust bundle.

### Configuration examples for a worker

Compare the same non-loopback REST worker in five configurations. The table uses runtime keys. `client_auth` belongs to `oop_http.tls`. The URI is the value of `oop_http.advertise_uri`.

| Example | `tls.between_processes` | `tls.secure_profile` | Worker listener | Advertised URI |
|---|---|---|---|---|
| Plaintext baseline | `none` | `false` | Omit `oop_http.tls` | `http://orders.gears.svc:8080` |
| Server TLS during rollout | `none` | `false` | `bundle: internal`, `client_auth: optional` | `https://orders.gears.svc:8080` |
| Required mTLS on this worker | `none` | `false` | `bundle: internal`, `client_auth: required` | `https://orders.gears.svc:8080` |
| Secure native profile | `native` | `true` | `bundle: internal`, `client_auth: required` | `https://orders.gears.svc:8080` |
| Strict mesh alternative | `mesh` | `true` | Omit `oop_http.tls` and set `tls.mesh: istio` | `http://orders.gears.svc:8080` |

For the HTTPS rows, use the [bundle configuration](#tls-bundles) with a certificate covering the advertised hostname, configure `tls.client.bundle: internal` and keep probes on a separate port. With `optional`, a caller may omit its certificate. The listener verifies any certificate presented. With `required`, every caller needs a trusted client certificate.

During rollout, `none` allows each listener to switch independently. Requiring mTLS on one worker leaves other hops unchanged. After all nonlocal hops use TLS, `native` with the profile off enforces encryption while allowing staged client authentication. Enable the profile across processes once every nonlocal listener requires client certificates and Flight Control's internal routes have moved off the edge. See [Rollout order](#rollout-order).

The mesh row is an alternative deployment. The HTTP URI describes the application side of the proxy. The operator must enforce mutual TLS between workloads and block direct access that bypasses the proxies. Setting `tls.mesh` alone installs no protection.

## Context and Problem Statement

In Profiles 2 and 3 every out-of-process hop carries credentials: the tenant bearer JWT on every tenant-plane call
([ADR-0008](0008-cpt-cf-adr-two-plane-auth.md)) and `X-ToolKit-Internal-Token` on every platform-plane call
([ADR-0006](0006-cpt-cf-adr-platform-plane-auth.md)). Both planes authenticate the *caller*; neither protects the
*channel*.

**Current behavior on main.** The built-in worker and grpc-hub listeners lack native TLS.
Outbound HTTP support depends on the client.

* The `oop_http` listener and its probe listener serve plain HTTP; the default advertised URI is `http://`, and the
  probe listener also serves the OpenAPI documents.
* Flight Control serves edge routes and the REST routes that workers call (types-registry, GTS publication,
  authn-resolver's remote role where hosted there) on one api-gateway listener, which has no TLS setting.
* `toolkit-http` already speaks TLS over rustls, with client identities and extra trust anchors, but the generated
  REST client’s default builder exposes only `require_tls` for transport security. A caller can supply a
  [preconfigured transport](#advertised-scheme) with its own trust and identity.
* The contract gRPC client refuses `https` endpoints rather than connect in plaintext (#4615). grpc-hub serves TCP, UDS
  and named pipes without TLS and registers `http://` endpoints, and the directory client and cluster-sdk's remote
  client have no TLS path.

ADR-0006 separates platform authentication from channel protection. The secure installation
profile (#6292) needs an explicit rule for each hop, including hops initiated by SDK clients.

### Scope

In scope: every hop between two Gears processes listed in [Hop inventory](#hop-inventory), over REST and gRPC.

Out of scope:

* Datastores (PostgreSQL, MySQL, Redis, Kafka), the IdP and other third-party upstreams. Their clients have their own
  TLS settings, and external egress goes through OAGW ([SECURITY.md §5](../../../security/SECURITY.md#5-outbound-api-gateway-oagw)).
* TLS termination for external clients at the edge, which stays as
  [ADR-0007 (Edge Architecture)](0007-cpt-cf-adr-edge-architecture.md) decides (an external gateway or ingress in
  front, or the built-in edge). api-gateway's edge listener (`bind_addr`) stays outside this ADR. Workers reach
  Flight Control on a separate internal listener that this ADR adds; see
  [Flight Control internal listener](#flight-control-internal-listener).
* Workload identity derived from the certificate (SPIFFE IDs, `PlatformIdentity::Spiffe`). That stays the next phase of
  [ADR-0006](0006-cpt-cf-adr-platform-plane-auth.md); see [Relation to the auth planes](#relation-to-the-auth-planes).

## Decision Drivers

* **Installations without Kubernetes or a mesh.** Gears is installed by third parties on VMs, bare metal and Virtuozzo
  containers, where no service mesh exists. Traffic there must still be encryptable with what ships in the binary.
* **The FIPS boundary.** In a FIPS build every TLS primitive must run in the process's rustls provider
  (`toolkit_security::tls::configured_provider()`: AWS-LC FIPS on Linux, Apple corecrypto through
  `libs/rustls-corecrypto-provider` on macOS, CNG on Windows; see [the FIPS PRD](../../../security/fips/PRD.md)). A
  sidecar's TLS stack is a build we do not control and cannot claim.
* **No double encryption.** Where a mesh already encrypts and authenticates pod-to-pod traffic, ToolKit must not add a
  second TLS layer that costs CPU and hides L7 traffic from the mesh.
* **Fail closed, never plaintext by accident.** A misconfigured certificate must stop the process, not downgrade it, and
  a client that requires TLS must never send credentials in cleartext. As with the discovery mode in
  [ADR-0010](0010-cpt-cf-adr-optional-service-discovery.md), an unset protection mode is visible, and the secure
  profile refuses it.
* **Rotation without restart.** cert-manager and on-premises PKIs renew certificates on their own schedule; a rolling
  restart for every renewal is not acceptable.
* **One configuration shape** for the REST server, the REST client, the gRPC server and the gRPC client.
* **Industry precedent.** Spring Boot (SSL bundles), Kafka, Temporal, CockroachDB, etcd, Consul and the Kubernetes
  control-plane components all ship native TLS/mTLS and also run under a mesh.

## Considered Options

* **Option A**: Mesh only — require Istio, Linkerd or another mesh for every multi-process installation; ToolKit stays
  plaintext.
* **Option B**: Native only — ToolKit always terminates TLS/mTLS itself, also under a mesh.
* **Option C**: Both — native TLS/mTLS, off by default, configured through named bundles; a declared external mesh is an
  allowed alternative; the secure installation profile requires one of the two for non-local traffic.

## Decision Outcome

**Option C supports both deployment models.** For non-local traffic the secure installation
profile (#6292) requires either native mTLS or an explicitly declared external mesh. In mesh mode,
operators must verify that the infrastructure actually protects every hop.

### Inter-process protection mode

A process-level setting declares how inter-process traffic is protected:

```yaml
tls:
  between_processes: native   # none (default) | native | mesh
  secure_profile: true        # default false
  # For mesh, replace native with mesh and set mesh: istio.
```

| Mode | Meaning | Start-up checks |
|---|---|---|
| `none` (default) | Nothing is declared. Individual listeners and clients can enable TLS. Check the [FIPS cluster upgrade](#rollout-order) before upgrading Kubernetes clients. | With the secure profile only local listeners and destinations are allowed. See [Secure installation profile](#secure-installation-profile). |
| `native` | ToolKit requires TLS on non-local inter-process hops. | Each non-local inter-process TCP listener has a `tls` block. Flight Control has a separate internal listener. Clients need a bundle for non-local destinations. Non-local advertised URIs use `https` and name a host covered by the certificate. Reject explicit `require_tls: false` on inter-process clients. See [Exemptions](#exemptions) for local addresses. |
| `mesh` | A mesh encrypts and authenticates every inter-process hop; ToolKit speaks plaintext to its local proxy. | `mesh` is non-empty; no inter-process listener has a `tls` block (no double encryption). Clients follow the endpoint scheme. The internal listener of Flight Control is optional. |

ToolKit cannot verify that a declared mesh exists or is configured strictly; `mesh` is the operator's statement, and
the operator carries the conditions in [Mesh mode](#mesh-mode).

### TLS bundles

A bundle is a named set of PEM files defined once per process and referenced by name wherever TLS is used. One bundle
usually serves a process's listeners and its clients, so a rotation is read once and applies to both.

```yaml
tls:
  between_processes: native
  bundles:
    internal:
      certificate: /etc/gears/tls/tls.crt   # PEM chain, leaf first
      private_key: /etc/gears/tls/tls.key   # PEM: PKCS#8, PKCS#1 (RSA) or SEC1 (EC)
      ca: /etc/gears/tls/ca.crt             # PEM trust bundle
      min_version: tls12                    # tls12 (default) | tls13
      reload_interval: 30s                  # default 30s; 0s turns reloading off
  client:
    bundle: internal                        # default bundle for every inter-process client
```

Use that `tls` section in each process with its own mounted identity and appropriate trust roots.
Add this listener to the orders worker.

```yaml
oop_http:
  listen_addr: "0.0.0.0:8080"
  advertise_uri: "https://orders.gears.svc.cluster.local:8080"
  probe_bind_addr: "0.0.0.0:8081"
  tls:
    bundle: internal
    client_auth: required                   # none | optional | required
```

In the separate Flight Control process, add the following listener settings alongside its `tls` section.

```yaml
gears:
  grpc-hub:
    config:
      listen_addr: "0.0.0.0:50051"
      advertise_addr: "grpc-hub.gears.svc.cluster.local:50051"
      tls:
        bundle: internal
        client_auth: required
  api-gateway:                              # Flight Control only
    config:
      bind_addr: "0.0.0.0:8080"             # edge listener: outside this ADR (ADR-0007)
      internal_bind_addr: "0.0.0.0:8443"    # internal listener for other processes
      internal_advertise_uri: "https://flight-control-internal.gears.svc.cluster.local:8443"
      internal_tls:
        bundle: internal
        client_auth: required
```

A consumer can select a different named bundle through `gears.orders.clients.consumes.billing.tls.bundle`.
Define that bundle under `tls.bundles` in the same process.

| Spring Boot | Gears |
|---|---|
| `spring.ssl.bundle.pem.<name>.keystore.*`, `.truststore.certificate`, `.reload-on-update` | `tls.bundles.<name>.certificate`, `.private_key`, `.ca`, `.reload_interval` |
| `server.ssl.bundle`, `server.ssl.client-auth: none / want / need` | `oop_http.tls.bundle`, `oop_http.tls.client_auth: none / optional / required` |

Rules:

* `certificate` and `private_key` are set together or not at all. A server use site needs both. A client use site
  presents them when the server asks for a client certificate.
* `ca` is the complete trust set for peers verified with this bundle. A client verifies servers against it, not against
  WebPKI (the `toolkit-http` default on main); a server verifies client certificates against it. A client bundle without
  `ca` falls back to the default root store, which is meant for endpoints with public certificates, not for
  inter-process hops; under `native` such a bundle is refused for an inter-process client.
* `client_auth` belongs to the server use site, not to the bundle. `optional` and `required` need a bundle with `ca`.
* Any certificate the `ca` issues is accepted as a peer, so the CA must be dedicated to the installation: never a
  corporate root that also signs unrelated hosts. A CA that also issues certificates to an external gateway should not
  be in the `ca` of Flight Control's internal listener; see [Consequences](#consequences).
* Clients verify the server name against the endpoint host. Certificates must carry SANs for every host a peer dials:
  the Service DNS names in Profile 3, the per-instance names of instance-addressable roles
  ([ADR-0009](0009-cpt-cf-adr-instance-addressable-discovery.md), for example
  `*.<headless-service>.<namespace>.svc.cluster.local`), and the host or IP in `advertise_uri` in Profile 2.
* Under `native`, a listener bound to `0.0.0.0`, `::` or a bare IP address that is not loopback needs an explicit
  advertised URI (`oop_http.advertise_uri`, `internal_advertise_uri`, grpc-hub's advertise address) whose host
  matches a SAN of its certificate; the URI derived from an unspecified bind is refused. grpc-hub's bound endpoint
  handed to Profile 2 children (`set_bound_endpoint`) uses its advertise host when one is set; when it falls back to
  the bound address, that address is loopback in the Profile 2 single-host case and therefore exempt (see
  [Exemptions](#exemptions)), and a non-loopback bind under `native` requires the explicit advertise host.
* `tls` keys are added to `ClientTuning` (and to its key allowlist), to
  `OopHttpConfig` and to grpc-hub's config; `ApiGatewayConfig` gains `internal_bind_addr`, `internal_advertise_uri`
  and `internal_tls`. `oop_http.tls`, grpc-hub's `tls` and api-gateway's `internal_tls` have the same shape. Unknown
  keys are rejected as elsewhere.
* A bundle name that is not defined is a start-up error.

### Hop inventory

Every inter-process hop and the setting that covers it. A hop without a setting would be a hole in `native` mode.

| Hop | Transport | Server side | Client side |
|---|---|---|---|
| Gear → gear contract call | REST | `oop_http.tls` | `clients.*.tls`, default `tls.client` |
| Gear → gear contract call | gRPC | `grpc-hub.config.tls` | `clients.*.tls`, default `tls.client` |
| Worker → DirectoryService (register, heartbeat, resolve) | gRPC | `grpc-hub.config.tls` in Flight Control | `tls.client` (endpoint from `TOOLKIT_DIRECTORY_ENDPOINT`) |
| Gateway proxy → DirectoryService (route synchronization) | gRPC | `grpc-hub.config.tls` on the configured Directory host | `tls.client` in Flight Control (endpoint from `gears.api-gateway.config.gateway_proxy.directory_endpoint`) |
| Edge → gear: reverse proxy and `/.well-known/openapi.json` fetch | REST | `oop_http.tls` | `tls.client` in Flight Control |
| Worker → types-registry in Flight Control, including the GTS publication job (`libs/toolkit/src/gts_publication_deployment.rs`) | REST | `api-gateway.config.internal_tls` | `clients.*.tls` or the job's client tuning, default `tls.client` |
| Worker → authn-resolver remote role, where Flight Control hosts it (optional) | REST | `api-gateway.config.internal_tls` | `clients.*.tls`, default `tls.client` |
| Worker → authz-resolver (`/evaluate`) | REST | `oop_http.tls` of the AuthZ plane process, or `api-gateway.config.internal_tls` where it is linked into Flight Control | `clients.*.tls`, default `tls.client` |
| Worker → cluster (event-broker and every other cluster-sdk consumer: `RemoteClusterClient`, `gears/system/cluster/cluster-sdk/src/client/remote.rs`) | gRPC | `grpc-hub.config.tls` in the cluster process | `gears.cluster-sdk.clients.consumes.cluster.tls`, default `tls.client`. This client builds its own channel, plaintext only on main; it needs the TLS connector and the mode checks for every address source (static, Kubernetes DNS, directory) |
| Kubelet → probe listener | HTTP | `oop_http.probe_bind_addr`, plaintext, probes only | — |
| Kubelet → Flight Control `/healthz`, `/readyz` | HTTP | edge listener, outside this ADR | — |
| External client → edge | HTTP(S) | edge listener (`bind_addr`), outside this ADR (ADR-0007) | — |
| Profile 2 host → loopback child | REST, gRPC | exempt, see [Exemptions](#exemptions) | — |

"Inter-process listener" and "inter-process client" in this ADR mean the listeners and clients in this table; the mode
checks and the secure-profile check apply to them only.

The gateway proxy checks its configured Directory endpoint at startup and before every connection attempt,
including retries. It applies the same mode, secure-profile and TLS rules as the worker's Directory client,
including the [local exemptions](#exemptions). Under `native`, it refuses a non-local HTTP endpoint before
sending the platform credential.

### Flight Control internal listener

On main, Flight Control serves edge routes and inter-process routes on one listener. mTLS with `client_auth: required`
cannot go on that listener: external clients and kubelet probes present no installation certificate. api-gateway
therefore gains an optional second listener, the internal listener (`internal_bind_addr`, `internal_advertise_uri`,
`internal_tls`):

* It serves only the routes that other processes call: the authn-resolver remote role when it is enabled there,
  authz-resolver when it is linked into Flight Control, types-registry including GTS publication, and
  other platform-plane routes. No edge route is mounted on it.
* The split is made at composition. ToolKit's REST composition marks each route as edge or internal: the REST
  projections of contracts that Flight Control provides to other processes and the platform-plane routes are
  internal. Internal routes are mounted on the internal router.
* Directory entries for those contracts advertise `internal_advertise_uri`, so workers that resolve through the
  directory move to the internal listener without configuration changes.
* It is an inter-process listener: it counts in the mode check and the secure-profile check like `oop_http` and
  grpc-hub. A non-local internal listener under strict native requires `client_auth: required`.
* Under the secure profile, internal routes are not mounted on the edge router when the internal listener is
  configured, so they are not reachable on the edge listener. Outside the secure profile they stay on the edge
  listener too, so workers with a static endpoint keep working during the rollout.
* ADR-0007 governs public edge traffic and edge TLS. The exception for public routes cannot
  exempt internal routes reachable through the same address. Kubelet probes stay on the edge.

This implements the SHOULD in [ADR-0006](0006-cpt-cf-adr-platform-plane-auth.md) to serve the platform plane on a
listener separate from business endpoints.

The probe listener stays plaintext: a kubelet `httpGet` probe cannot present a client certificate. On main it also
serves the OpenAPI documents. When `oop_http.tls` is set, the plaintext probe
router serves only `/healthz`, `/readyz` and `/health`, which carry no tenant data and no credentials;
`/.well-known/openapi.json` and `/openapi.json` are served on the TLS listener only, so the edge fetches them over TLS.
Whenever `oop_http.tls` is set, the Helm charts point the probes at `probe_bind_addr`.

### Exemptions

* **Loopback and local IPC, listener side.** A listener bound only to a loopback address, a UDS or a named pipe is
  not an inter-process network hop: the checks above skip it in every mode, including the secure profile. A loopback
  advertised URI is exempt from the `https` check. This covers the
  children that a Profile 2 host spawns when
  their `oop_http.listen_addr` is loopback (they then set `allow_loopback_advertise`), and grpc-hub over UDS or a named
  pipe. Same-host trust stays governed by ADR-0006; plaintext loopback between processes that
  share one OS user does not meet [SECURITY.md §15, requirement 7](../../../security/SECURITY.md#requirements-for-a-zta-aligned-gears-service)
  for a zero-trust deployment.
* **Loopback and local IPC, client side.** The mode and secure profile allow plaintext to loopback IP
  literals (`127.0.0.0/8`, `::1`), Unix sockets and named pipes. A hostname, including `localhost`, never qualifies.
  Check the actual destination on each connection. This exemption does not relax an independent TLS
  requirement such as explicit `require_tls: true` or the effective FIPS default. Under `native`, leave
  `require_tls` unset for the mode's local exception. An explicit `false` is invalid even for local clients.
* **The probe listener**, as above.

### Advertised scheme

The directory record carries the scheme, and clients choose TLS from it:

* With `oop_http.tls` set, the default advertised URI is `https://…`; an explicit `http://` `advertise_uri` is a
  start-up error. Under `native`, any advertised URI that is not `https` is a start-up error, except a loopback
  advertised URI (a loopback IP literal), which is exempt.
* Without `oop_http.tls`, an `https://` `advertise_uri` stays accepted as on main, for example behind an external TLS
  terminator.
* grpc-hub writes `https://` for a TCP listener with `tls` set, in both places that are fixed to `http://` on main:
  the registered directory endpoint and the bound endpoint passed to Profile 2 children as
  `TOOLKIT_DIRECTORY_ENDPOINT`.
* api-gateway's `internal_advertise_uri` follows the same rules as `oop_http.advertise_uri`; the edge listener's
  `advertise_uri` is not affected.
* On main, the generated REST client's default transport enforces `require_tls`.
  [`with_http_client`](../../../../libs/toolkit-contract-macros/src/rest_contract.rs) accepts a transport built by the caller.
  It does not apply the configuration's `require_tls` to that transport. The caller must enforce the policy
  when constructing it. Under this proposal, every ToolKit-managed client must reject a disallowed endpoint
  before sending credentials, whether the address is static or discovered.
* **Cluster SDK on Kubernetes.** The DNS source supplies a service name and port without a scheme.
  [Current wiring](../../../../gears/system/cluster/cluster-sdk/src/wiring.rs) builds an HTTP URI.
  The proposed client derives `https` under `native` or when effective `require_tls` is true, including
  during rollout in `none`. Use the same TLS connector and verify the service DNS name against the server
  certificate. Otherwise use `http` only if policy permits it. Apply the same destination checks as for
  static and Directory endpoints. A failed TLS connection never changes the scheme.
  Until a release implements DNS-based TLS, configure an explicit HTTPS `grpc_endpoint` on releases
  with gRPC TLS support. A client that cannot secure the selected address must reject it.

### Client authentication and the auth planes

`client_auth` modes:

* `none`: server TLS only. The channel is encrypted and the server authenticated; callers are anonymous at the TLS
  layer.
* `optional`: a client certificate is verified if presented; a connection without one is accepted. It exists for the
  rollout, when some callers do not yet have a certificate. The secure profile refuses it.
* `required`: a connection without a certificate that chains to the bundle's `ca` is refused during the handshake,
  before any HTTP or gRPC byte is read.

#### Relation to the auth planes

mTLS here secures the connection and authenticates the peer certificate against the installation CA. It does not
replace either auth plane:

* The tenant plane is unchanged: every hop still re-validates the bearer JWT ([ADR-0008](0008-cpt-cf-adr-two-plane-auth.md)).
* The platform plane is unchanged: platform calls still carry `X-ToolKit-Internal-Token`, validated by the shared
  secret or by TokenReview ([ADR-0006](0006-cpt-cf-adr-platform-plane-auth.md)). A verified client certificate is not a
  `PlatformIdentity`, and `PeerAuthenticated` is not set from it.
* The server keeps the verified peer certificate chain as a connection-level request extension, so ADR-0006's SPIFFE
  phase can derive `PlatformIdentity::Spiffe` from it later without changing the listener. Nothing reads it for
  authorization in this ADR.

This narrows ADR-0006 and ADR-0008: plaintext stays allowed by default, a mesh is an alternative to native mTLS, and
the per-request platform token is kept under mTLS until the SPIFFE phase.

### Rotation

Each bundle is re-read every `reload_interval` (default 30 s). The in-repo precedent is the projected SA token, re-read
every minute by `toolkit-transport-grpc`. Polling, rather than file
notifications, works the same on Linux, macOS and Windows and with the atomic symlink swap of Kubernetes Secret volumes.

* When the content of any of the three files changes, the whole bundle is parsed and validated (chain parses, private
  key matches the leaf, leaf is within its validity period, key type is accepted by the provider). On success the new
  material is swapped in atomically for the identity and the trust set together.
* New handshakes use the new material; established connections keep the material they were made with until they close
  (REST pool idle timeout 90 s by default; gRPC channels until they reconnect, see [Consequences](#consequences)).
* A failed reload keeps the previous material, logs an error naming the bundle and file (never key bytes) and counts
  the failure in a metric. It does not fail readiness: a broken renewal must not take every replica out of rotation at
  once. Files written one after the other (certificate, then key) fail validation once and succeed on the next tick.
* New material is built through the same configuration path as at start-up, including the FIPS checks below.
* Rotate the installation CA in three phases. A failed reload can leave a replica ready with the old material,
  so verify what each affected replica has loaded before advancing.

  1. Add the new CA alongside the old one in each affected ToolKit trust bundle and in the upstream trust store of
     every external gateway that connects directly to workers. Start rolling leaves only after all affected ToolKit
     and gateway replicas have loaded both CAs.
  2. Roll the leaf certificates issued by the installation CA. Keep both CAs trusted until each affected process
     replica has loaded its new leaf. Verify that each gateway replica can establish a fresh upstream TLS connection
     to workers presenting the new leaf.
  3. Remove the old installation CA from the affected ToolKit bundles and gateway upstream trust stores. Confirm that
     each replica has loaded the remaining trust set. Preserve any separate CA used for gateway client certificates.

  At startup and on each successful reload (`TLS bundle reloaded`), log the active bundle at `INFO`
  with its name, generation, leaf fingerprint if present, and sorted fingerprints of the trusted CA
  certificates. Use SHA-256 over each public certificate's DER encoding. Never log private keys or PEM data.
  Compare these identifiers with the expected leaf and trust set on **each replica** before advancing.
  Use the gateway's own reload or inspection facilities to verify its active upstream trust set against the same
  expected CA fingerprints. A generation change alone could reflect a leaf renewal while the trust set stayed unchanged.
* The remaining validity of each loaded leaf is exported as a metric, so an expiry is alerted on before peers start
  refusing handshakes.

### Failure behaviour

* **Start-up, fail closed.** When a `tls` block references a bundle, an unreadable or unparsable file, a key that does
  not match the certificate, an expired leaf, a missing `ca` for `client_auth: optional | required`, or a key type the
  provider refuses stops the process with an error naming the setting and the path. ToolKit never falls back to
  plaintext.
* **Client refuses plaintext.** Reject `http` before sending any request when the client requires TLS
  or `native` requires it for that destination. Apply the [local exemptions](#exemptions) on every
  connection, including after rediscovery.
* **Handshake failures** (no or untrusted client certificate, wrong server name, protocol mismatch) close the
  connection, are counted per listener and reason, and emit an audit event, as SECURITY.md §15 requirement 9 requires
  for TLS handshake failures. The event carries at least the listener, the peer address and the failure reason, and is
  rate-limited; its exact shape is fixed during implementation (#6470). The handshake runs with a timeout off the
  accept loop, so a slow client cannot block accepts.
* **Mode contradictions** (`tls` on a listener under `mesh`, a non-`https` advertised URI that is not loopback under
  `native`, an explicit `require_tls: false` under `native`, Flight Control without its internal listener under
  `native`) are start-up errors. A loopback advertised URI is exempt from the `https` rule.

### FIPS behaviour

* Every `rustls::ServerConfig` and `ClientConfig`, for REST and gRPC, is built with the process's installed provider
  (`toolkit::bootstrap::init_crypto_provider`, `toolkit_security::tls::configured_provider()`). Under the `fips`
  feature, building one without an installed provider fails closed, as `toolkit-http` already does for clients, and the same hardening as `apply_fips_hardening` is applied
  to server configs: `require_ems = true`, then a config that does not report `fips()` is refused
  (`cpt-toolkit-fips-fr-inbound-tls`, `cpt-toolkit-fips-fr-tls12-ems`).
* Private keys are loaded through the provider's key provider: AWS-LC FIPS on Linux, corecrypto on macOS
  ([FIPS ADR 0004](../../../security/fips/adrs/0004-macos-server-side-tls-via-corecrypto.md)), CNG on Windows
  ([FIPS ADR 0003](../../../security/fips/adrs/0003-windows-fips-via-rustls-cng-crypto.md)). A key the module rejects,
  such as RSA below 2048 bits (`cpt-toolkit-fips-fr-rsa-modulus`), stops start-up.
* tonic's own TLS features stay off. gRPC TLS uses the same rustls configs through a hyper-rustls connector (client)
  and a tokio-rustls acceptor (server), so no second TLS stack or provider enters the build
  ([FIPS ADR 0005](../../../security/fips/adrs/0005-fips-dependency-policy.md)).
* At start-up the process logs, per listener and client bundle, whether the built config reports `fips()`.
* The FIPS-build default `require_tls: true` stays for every mode except `mesh`. Under `mesh` the client talks
  plaintext to its local proxy, so declaring `mesh` is the explicit opt-in to plaintext for inter-process clients
  (other clients keep the FIPS default). ToolKit logs a warning at start-up that the inter-process channel is outside
  this binary's FIPS boundary; the FIPS claim for that channel then rests on the operator's mesh build.

### Mesh mode

`between_processes: mesh` is accepted when the operator states that the mesh meets the conditions of
[SECURITY.md §15, requirement 7](../../../security/SECURITY.md#requirements-for-a-zta-aligned-gears-service) for a
channel other than ToolKit's own mTLS:

* The mesh enforces mTLS for every workload of the installation (for example Istio `PeerAuthentication` in `STRICT`
  mode, Linkerd default mTLS with no opaque bypass).
* The application port cannot be reached around the proxy (network policy, or a localhost bind where the mesh
  supports it).
* Any identity the proxy passes to the application arrives over a trusted path and the proxy strips client-supplied
  copies. ToolKit reads none today; both auth planes keep validating their own credentials.

The Helm charts and the install guide state these conditions; ToolKit does not and cannot check them.

Neither mesh mode nor native mTLS at CA level meets requirement 7 in full. Both meet its channel conditions:
integrity, confidentiality and authentication of the peer to the installation's trust root. Neither delivers a
verified peer workload identity to the application: under a mesh ToolKit reads no proxy-supplied identity, and under
native mTLS the verified certificate is kept but not mapped to a workload. Identity delivery waits for ADR-0006's
SPIFFE phase. Until then each call is authenticated by the tenant JWT or the platform token, not by the channel.

### Secure installation profile

The transport check is enabled by `tls.secure_profile` (Helm `tls.secureProfile`, default false).
Bootstrap validates listeners and configured clients. Check each discovered endpoint again before connecting,
including after a provider restart. A consumer binding retains its own credential and TLS context. Reusing an
endpoint must never transfer a client identity between consumers. A failed handshake never enables plaintext.

| Mode | Profile off | Profile on |
|---|---|---|
| `none` | Existing behaviour, optional TLS per hop | Local channels only, including discovered endpoints |
| `native` | TLS outside local exemptions, staged client authentication | Mutual TLS outside local exemptions |
| `mesh` | Named external mesh | Operator enforces strict mutual authentication and routing policy |

Local exemptions cover loopback IP literals, Unix sockets and named pipes. They never relax a stricter client policy.
The secure profile rejects `client_auth: optional` even on loopback. A shared mesh listener needs an ingress policy
that excludes internal routes from external traffic. ToolKit cannot check that policy.

These guarantees cover clients that ToolKit configures. Audit every independently constructed SDK client before enabling the profile for a deployment. Such a client must receive the process TLS policy before it can join a protected topology. Track SDK integration and verification in [#6470](https://github.com/constructorfabric/gears-rust/issues/6470).

The transport check alone cannot certify a production installation. #6292 also requires a real IdP and platform
authentication. A trusted certificate does not confer application permissions. Workload identity derived from
SPIFFE remains a separate decision under ADR-0006.

* `between_processes: none` is refused, unless every inter-process listener of the process is loopback, UDS or a
  named pipe at start-up. In that case the profile also makes every inter-process client refuse a non-loopback
  endpoint at connect time, since directory-resolved endpoints are not known at start-up.
* `between_processes: native` additionally requires `client_auth: required` on every non-local inter-process listener
  (including Flight Control's non-local internal listener), a client bundle with `certificate`,
  `private_key` and `ca` for non-local hops, and
  `https` on every advertised and configured inter-process endpoint that is not loopback (a loopback advertised URI
  is exempt).
* `between_processes: mesh` passes the mode checks above; the install guide lists the requirement-7 conditions as
  operator obligations.

Apply the listener rules after configuration overrides. With a separate internal listener, remove internal
routes from the edge under the secure profile. Without that listener, Flight Control treats the edge as
an inter-process listener. Strict `none` requires a loopback bind. Native mode requires the separate
listener. Under the secure profile, only `mesh` permits a shared non-local listener with internal
routes, and the operator must enforce access controls. Public edge routes remain under
ADR-0007. Datastore client policy is outside this decision.

### Rollout order

**Before upgrading FIPS cluster clients on Kubernetes**, check whether they use the DNS source
(`POD_NAMESPACE` set, no static override) with `require_tls` unset. On main this path checks only
an explicit `true` and uses HTTP by default. The proposed client applies the FIPS default and selects
HTTPS even in `none`. For native rollout, stage the files first and upgrade those clients together
with the cluster listener in step 2. For an existing mesh that meets the [mesh requirements](#mesh-mode),
configure the mesh declaration for the first start of the upgraded clients instead.

To move a running installation from `none` to `native`:

1. **Prepare trust and identities.** Keep `between_processes: none` and `secure_profile: false`.
   Distribute bundles and set `tls.client`. Existing TLS requirements still apply. If an external gateway
   connects directly to workers, configure upstream trust and server name verification first. Provision
   a client certificate from a separate gateway CA and add that CA only to the worker trust sets that need it.
2. **Switch one service at a time.** Enable listener TLS with `client_auth: optional` and advertise
   `https`. Switch direct gateway upstreams to HTTPS with the listener. Update both static `endpoint`
   and `grpc_endpoint` entries for the service. A configured `grpc_endpoint` takes precedence for gRPC.
   When the cluster listener switches, set `require_tls: true` for Kubernetes DNS consumers so they derive
   HTTPS before `native` is enabled. Verify a connection using the Service DNS name.
   When Flight Control's grpc-hub switches, every worker's directory endpoint (`TOOLKIT_DIRECTORY_ENDPOINT`, static
   worker configuration) is changed to `https` in the same step; Profile 2 children get it from grpc-hub's bound
   endpoint. If the built-in gateway proxy uses this hub, also change
   `gears.api-gateway.config.gateway_proxy.directory_endpoint` to HTTPS. For the default loopback
   address, include `127.0.0.1` as an IP SAN on the hub certificate. Configure trust and a client
   identity for the proxy and verify route synchronization over a new connection. A local exemption
   cannot make a TLS listener accept HTTP.
   Flight Control's REST routes for other processes move to its internal listener in this step: configure
   `internal_bind_addr`, `internal_advertise_uri` and `internal_tls`. Workers that resolve through the directory follow
   the advertised URI. Every static endpoint of such a route, the GTS publication job's included, is changed from the
   edge listener to the host and port of `internal_advertise_uri`; changing only the scheme does not work, since the
   edge listener has no TLS setting.
3. **Require client certificates.** Verify every caller presents a trusted certificate, including direct
   gateway upstreams. Test a new connection with client authentication required before rolling this setting
   out to all replicas. Switch listeners to `client_auth: required`. Public traffic to Flight Control's
   edge does not require the gateway's internal client certificate.
4. **Enforce native transport.** Check static REST and gRPC addresses, Directory advertisements and
   Kubernetes DNS clients. Move all internal callers off the public edge. Remove explicit
   `require_tls: false` overrides before enabling `between_processes: native`. On FIPS builds this
   restores the TLS default, so complete the HTTPS cutover first, including any loopback HTTP clients
   subject to that default. Verify new connections under `native`.
5. **Enable the secure profile.** Set `tls.secure_profile: true` after verifying mTLS for every non-local
   hop. Flight Control removes internal routes from the edge. Stale callers there receive a 404.

A listener is either TLS or plaintext, so step 2 is not seamless for the service being switched: while its replicas
roll, a Service VIP balances over pods of both kinds and the directory holds both schemes. Calls that land on the wrong
kind fail at connect time. A retry hides such a failure only when a later attempt reaches a replica of the right kind:
the caller still sees an error when the attempts run out, when the method is not retryable, and while the circuit
breaker of the endpoint is open. Failed calls are therefore expected for the length of that roll, and each switch needs
a maintenance window or callers that tolerate them. The directory endpoint has the same window: until a worker
restarts with the `https` endpoint, its registration and heartbeats fail and it re-registers once it reaches Flight
Control again ([ADR-0011](0011-cpt-cf-adr-directory-persistence-and-replication.md)), so Flight Control's grpc-hub
switch is best done together with a restart of its workers.

### Certificate sources

In Gears 1.0, native TLS and mTLS use PEM files. The operator arranges certificate issuance, renewal and
delivery to each process, rotates the CA and monitors expiry. ToolKit validates the files and
[reloads them for new connections](#rotation). It does not request or renew certificates.

* **Kubernetes.** Use an existing Secret or supply an `issuerRef` so cert-manager can issue and renew
  certificates. The Helm charts mount the Secret and configure TLS and the probe port. With cert-manager, the charts
  request short-lived certificates by default because Gears 1.0 does not check revocation lists.
* **VMs, bare metal, Virtuozzo and multi-host Profile 2.** The operator or a local agent updates the PEM files
  in place.

[Gears 1.1](https://github.com/constructorfabric/gears-rust/issues/6784) will show how to automate certificate
renewal with an external CA. The main example uses
[Smallstep `step-ca` on VMs](https://github.com/constructorfabric/gears-rust/issues/6785).
A separate example uses [cert-manager on Kubernetes](https://github.com/constructorfabric/gears-rust/issues/6786).
Both examples use the existing PEM file support in Gears 1.0 and require no changes to ToolKit.

### Consequences

* ToolKit gets server-side TLS: a TLS listener for `oop_serve`, for Flight Control's new internal listener and for
  grpc-hub's TCP listener, and TLS for the gRPC client.
* Flight Control gets a second REST listener for inter-process routes, and its REST composition splits routes into
  edge and internal. The edge listener, its TLS and its probes are unchanged. The REST client gets a configurable CA bundle and client identity per contract client.
* Inter-process TLS no longer depends on an external mesh: an installation without Kubernetes can meet the channel
  conditions of SECURITY.md §15 requirement 7 (integrity, confidentiality, peer authentication to the installation
  CA) with the binary alone. Requirement 7's delivery of a verified workload identity to the application is not met
  until ADR-0006's SPIFFE phase.
* Peer authentication is at CA level: any certificate from the installation CA is accepted. Per-workload identity and
  authorization by workload remain ADR-0006's SPIFFE phase.
* Under `native` with `client_auth: required`, an external gateway or ingress
  ([ADR-0007](0007-cpt-cf-adr-edge-architecture.md)) that proxies directly to gear Services must present a client
  certificate that the `ca` of the gears' `oop_http` listeners accepts (Kong, Envoy and Tyk support upstream mTLS).
  Traffic to Flight Control's edge listener needs none.
* **Recommended split for such a gateway.** A client certificate issued to a gateway by the installation CA passes the
  handshake of every inter-process listener, Flight Control's internal listener included; from there only the
  per-request tokens separate its holder from the internal routes. Therefore issue the gateway's client certificate
  from a separate CA and trust that CA only where the gateway connects: a bundle whose `ca` holds both CAs for the
  gears' `oop_http` listeners, and a bundle whose `ca` does not issue gateway certificates for the internal listener,
  grpc-hub and every client (`tls.client`). `ca` is set per bundle and the bundle per use site, so this needs no new
  setting. The install guide describes the steps.
* The OpenAPI documents leave the plaintext probe listener when `oop_http.tls` is set.
* Under a mesh nothing changes on the wire: ToolKit stays plaintext to the proxy and pays no TLS cost.
* Each process re-reads its bundle files every 30 s by default; the cost is three small file reads and a hash.
* Established connections outlive a rotation or a revocation until they close. A maximum connection age, which would
  bound that delay as SECURITY.md §15 requirement 8 asks, is deferred; gRPC channels in particular stay open until
  they reconnect.
* No CRL or OCSP support in 1.0; revocation relies on short certificate lifetimes. CRL files in a bundle (rustls
  verifiers support them) are deferred.
* Configurations gain a top-level `tls` section, `tls` keys in `oop_http`, grpc-hub and `clients`, and the internal
  listener keys in api-gateway.
* The e2e OoP suite gains a TLS variant, and the charts gain TLS values.

### Confirmation

* Test strict `none` with internal routes reachable on a non-loopback edge and no separate listener.
  Startup must fail. Verify that a separate loopback internal listener permits a public edge
  with internal routes excluded.

* **Rollout tests:** exercise a gRPC override alongside a different REST endpoint, the cluster DNS source
  before and after enabling `native`, and a direct gateway with its own CA. With `require_tls` unset
  on a FIPS build, verify that the DNS client selects HTTPS in `none` and uses the local proxy in
  a declared mesh. Confirm gateway route synchronization after switching the loopback Directory
  connection to HTTPS. Verify that `native` rejects a non-local HTTP Directory endpoint configured for the
  gateway proxy at startup and refuses the endpoint before sending the platform credential on a connection
  attempt. Verify that native startup rejects a remaining `require_tls: false`. Check that a leaf-only reload
  leaves the logged CA set unchanged.
* **Bundle tests** with a CA and leaf certificates generated by `rcgen`: start-up refuses an unreadable file, a key that
  does not match, an expired leaf and an unknown bundle name; a reload swaps in new material; a failed reload keeps the
  old one; a reload is never half-applied.
* **REST tests:** a client with the bundle reaches an `oop_serve` TLS listener; `client_auth: required` refuses a client
  without a certificate and one with a certificate from another CA during the handshake; `optional` accepts a
  client without a certificate and one with a certificate from the bundle's `ca`, and refuses a certificate from
  another CA during the handshake; a client that requires TLS refuses an `http` endpoint; after rotating the server
  certificate a new connection sees the new serial while an open one keeps working; the default advertised URI is
  `https`; with `oop_http.tls` set the probe
  listener answers `/healthz`, `/readyz` and `/health` and not the OpenAPI routes, which the TLS listener serves; the
  same matrix for Flight Control's internal listener; a client dialling a loopback IP literal is exempt and one
  dialling `localhost` by name is not.
* **Flight Control tests:** a worker calls types-registry, GTS publication and the authn-resolver remote role over the
  internal listener with mTLS; the edge listener still serves external clients without a client certificate and its
  `/healthz` and `/readyz` still answer; under the secure profile the internal routes return 404 on the edge listener;
  the directory advertises `internal_advertise_uri` for those contracts; with split bundles, a certificate from the
  gateway CA is accepted by the gear-facing bundle and refused during the handshake of the internal listener.
* **gRPC tests:** the same matrix for a contract call and for directory registration through grpc-hub; grpc-hub
  registers `https`.
* **Mode tests:** each start-up error in [Failure behaviour](#failure-behaviour), each secure-profile refusal, and the
  FIPS warning under `mesh`.
* **FIPS smoke:** a FIPS build completes an mTLS handshake through the bundle path for REST and gRPC, and both configs
  report `fips()`.
* **E2E:** the e2e OoP suite runs REST and gRPC contract calls, edge routing, worker → Flight Control calls over the
  internal listener and directory registration with `between_processes: native` and `client_auth: required`.

### Implementation plan

[Implementation and deployment verification](https://github.com/constructorfabric/gears-rust/issues/6470)
cover the [hop inventory](#hop-inventory). Reject each mode and the secure profile until the runtime
can enforce all of its checks. The installation guide must describe any operator-enforced mesh conditions.

## Pros and Cons of the Options

### Option A: Mesh only

* Good, because ToolKit needs no server-side TLS and no certificate handling.
* Good, because a mesh brings workload identity, policy and telemetry at the same time.
* Bad, because installations without Kubernetes or a mesh (VMs, bare metal, Virtuozzo) stay unencrypted.
* Bad, because the TLS crypto moves into a sidecar whose build we do not control. The Gears process's provider
  selection does not apply to the sidecar.
* Bad, because it makes Istio or Linkerd a hard dependency of every multi-process installation.

### Option B: Native only

* Good, because Gears controls provider selection for native TLS on every inter-process channel it encrypts.
* Good, because it works the same in every environment.
* Bad, because under a mesh it encrypts twice, costs CPU on both layers and hides L7 traffic from the mesh.
* Bad, because operators who standardize on a mesh must also run a second PKI for Gears.

### Option C: Both (chosen)

* Good, because installations without a mesh can encrypt with the binary alone. Builds with the `fips` feature
  route native TLS through the selected provider for the target platform. Gears 1.0 makes no FIPS 140-3 claim.
  See [validation limits](../../../security/SECURITY.md#what-this-does-not-claim).
* Good, because installations with a mesh pay for one encryption layer only.
* Good, because the secure profile still guarantees one of the two, by explicit declaration.
* Good, because it follows established practice (Spring Boot SSL bundles, Kafka, Temporal, CockroachDB, etcd, Consul,
  Kubernetes components).
* Bad, because ToolKit carries TLS server, rotation and configuration code, and two modes to test.
* Bad, because mesh mode relies on the operator's declaration, which ToolKit cannot verify.

## Traceability

- [OoP requirements](../PRD.md) and [design](../DESIGN.md) define deployment profiles and listeners.
- [ADR-0006 (Platform-Plane Authentication)](0006-cpt-cf-adr-platform-plane-auth.md) governs workload
  identity. Every TLS listener rejects plaintext, regardless of `client_auth`. Native mode requires
  encryption outside local exemptions even during staged client authentication.
- **Amends**: [ADR-0008 (Two-Plane Authentication)](0008-cpt-cf-adr-two-plane-auth.md) — the per-request platform token
  is kept under transport mTLS until the SPIFFE phase.
- **Related**: [ADR-0002 (REST-First OoP)](0002-cpt-cf-adr-rest-first-oop.md) — the same bundle shape covers the
  opt-in gRPC projection.
- **Related**: [ADR-0007 (Edge Architecture)](0007-cpt-cf-adr-edge-architecture.md) — the edge listener and public
  TLS termination stay there; an external gateway that proxies directly to gear Services presents a client
  certificate under `required`.
- **Related**: [ADR-0008 (Two-Plane Authentication)](0008-cpt-cf-adr-two-plane-auth.md), "Remote AuthN topology"
  — the optional authn-resolver remote role. Where Flight Control hosts it, workers call it on the
  internal listener.
- **Related**: [ADR-0009 (Instance-Addressable Discovery)](0009-cpt-cf-adr-instance-addressable-discovery.md) — SANs
  for per-instance endpoints.
- **Related**: [ADR-0010 (Optional Service Discovery)](0010-cpt-cf-adr-optional-service-discovery.md) — explicit mode
  selection; `require_tls` on static endpoints.
- **Related**: [FIPS PRD](../../../security/fips/PRD.md) and [SECURITY.md §15](../../../security/SECURITY.md#15-zero-trust-architecture-support-nist-sp-800-207--sp-800-207a)
  — FIPS boundary and the requirement-7 conditions for a mesh.

This decision addresses the following requirements or design elements:

* `cpt-cf-fr-internal-auth` — the platform-plane credential no longer travels in cleartext between processes.
* `cpt-cf-fr-secctx-propagation` — the tenant bearer JWT no longer travels in cleartext between processes.
* `cpt-cf-fr-direct-communication` — direct gear-to-gear calls are encrypted end to end.
* `cpt-cf-component-oop-bootstrap` — builds TLS listeners and clients from the `tls` configuration.
* `cpt-cf-component-platform-plane-auth` — keeps the verified peer certificate for the SPIFFE phase.
* `cpt-toolkit-fips-fr-inbound-tls` — inbound TLS and mTLS between processes use the FIPS provider.
