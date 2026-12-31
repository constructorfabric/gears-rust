# mTLS architecture for Gears processes

> **Proposed for Gears 1.0.** The configuration and guarantees in this chapter describe
> [ADR-0013](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md)
> and [implementation issue #6470](https://github.com/constructorfabric/gears-rust/issues/6470).
> On `main`, `toolkit-http` supports outbound HTTPS with custom trust and client certificates.
> The built-in REST listener and gRPC hub serve plaintext. The examples require the proposed changes.

When gears run on different machines, each side needs to verify its peer. Mutual TLS (mTLS)
encrypts the connection, protects requests and responses against tampering and lets both sides
verify certificates. The same connection can carry many requests, each with its own access checks.

## Network connections between out-of-process gears

In this out-of-process (OoP) deployment, Flight Control, Orders and AuthZ run on separate hosts.
When a user asks to view an order, the gateway in Flight Control forwards the request to Orders.
Orders asks AuthZ whether the user may view that order.

```mermaid
flowchart LR
    subgraph FC[Flight Control process]
        G[API gateway]
        D[Directory]
    end
    G -->|Order request| O[Orders process]
    O -->|Permission check| A[AuthZ process]
    G -->|Route discovery| D
    O -->|Service lookup| D
```

The gateway and Orders use separate connections for these calls. Each network connection
needs protection, including connections to Directory.
Public HTTPS at the gateway protects only the incoming connection.

| Deployment | Example | How ToolKit treats the call |
| --- | --- | --- |
| Profile 1 | Orders and AuthZ share a process. | A direct Rust call has no network connection to encrypt. |
| Profile 2 | A host starts a child process on the same machine. | A loopback IP or Unix socket qualifies for the local exception. A process on another VM needs network protection under the secure profile. |
| Profile 3 | Orders calls `authz.gears.svc` in Kubernetes. | A Service name counts as a network destination even if both pods run on one node. |

The loopback exception applies to `http` and `https` URLs with an IP literal such as `127.0.0.1` or
`::1`. Hostnames, including `localhost`, do not qualify. A client's Unix socket endpoint is `unix:` in lowercase
with an absolute path; a `pipe:` or `npipe:` endpoint does not qualify.
An independent TLS requirement still applies locally.
For example, directory clients in a FIPS build refuse plaintext even over loopback or a Unix
socket, unless a mesh is declared. Clients of a remote AuthN resolver require TLS in every build
and every mode, on loopback and under a mesh too, unless that dependency sets `require_tls: false`
in its own entry. The same key in `clients.defaults` does not opt a remote AuthN resolver out.
Native mode rejects that setting at startup, so remote AuthN then needs HTTPS. A static plaintext
`endpoint` of that dependency also stops startup, in every mode, without the opt-out. See
[exemptions](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#exemptions).

## Inter-process protection modes

Set `tls.between_processes` to choose a mode. The separate `tls.secure_profile` switch controls
which configurations ToolKit accepts. The defaults are `none` and `false`.

| Mode | Secure profile off | Secure profile on |
| --- | --- | --- |
| `none` | Each client and listener can enable TLS independently. | Only local inter-process connections are permitted. |
| `native` | ToolKit requires TLS on network connections. Operators can introduce client certificates in stages. | ToolKit requires mTLS on non-local inter-process connections. |
| `mesh` | A declared service mesh protects traffic between workloads. | The operator must enforce mTLS, block proxy bypass and restrict access to internal routes. |

With the secure profile enabled, Orders and AuthZ can communicate across hosts using
either `native` or `mesh`. The examples below follow the same permission checks in both modes.

## Native mTLS

Each process has a certificate, a private key and a set of trusted certificate authorities (CAs).
On a new connection to AuthZ, each side proves it holds the private key for its certificate.
The private keys stay on their respective machines.

```mermaid
sequenceDiagram
    participant O as Orders
    participant A as AuthZ
    O->>A: Start TLS for authz.gears.svc
    A->>O: Send server certificate and request a client certificate
    Note over O: Verify the CA chain, dates and server name
    O->>A: Send client certificate
    Note over A: Verify the client CA chain and dates
    Note over O,A: One handshake completes for this connection
    O->>A: Request 1 with JWT for order 42
    Note over A: Validate the JWT and check access to order 42
    A-->>O: Allow
    O->>A: Request 2 with JWT for order 99 on the same connection
    Note over A: Validate the JWT and check access to order 99
    A-->>O: Deny
```

If the server certificate covers only `billing.gears.svc`, Orders stops before sending the JWT.
If AuthZ rejects the client certificate, it never processes the request. ToolKit never retries
a failed TLS handshake over plaintext.

### Connection reuse

The TLS peers perform one handshake when they establish a connection. In this example the
same user may view order 42 but cannot view order 99. Both requests and both decisions
travel over the same encrypted connection. AuthZ validates the JWT on each request.

| Transport | How calls reuse a connection |
| --- | --- |
| REST | Reuse the ToolKit HTTP client so it can take an open connection from its pool. The default idle timeout is 90 seconds. |
| gRPC | Reuse the client channel. HTTP/2 can carry multiple concurrent calls over one connection. |

A new connection needs a handshake, for example after an idle connection closes, when the
pool opens another connection or when a client reconnects to a different endpoint. Each
consumer retains its own TLS identity and trust settings. See [connection lifetime during rotation](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#rotation).

### Process configuration

The following example connects Orders to AuthZ. Give each process its own certificate chain
and matching private key. Mount a PEM trust bundle with the CAs it should trust. Use a CA
dedicated to this installation. A general corporate root could admit unrelated clients.

```yaml
tls:
  between_processes: native
  secure_profile: true
  bundles:
    internal:
      certificate: /etc/gears/tls/tls.crt
      private_key: /etc/gears/tls/tls.key
      ca: /etc/gears/tls/ca.crt
      reload_interval: 30s
  client:
    bundle: internal
```

The client and listener in one process can share the named bundle. Add this listener to
the AuthZ process. Its certificate must include `authz.gears.svc` as a subject alternative name.

```yaml
oop_http:
  listen_addr: "0.0.0.0:8080"
  advertise_uri: "https://authz.gears.svc:8080"
  probe_bind_addr: "0.0.0.0:8081"
  tls:
    bundle: internal
    client_auth: required
```

The `client_auth` setting applies to the listener. With `none`, the runtime default, only the
server presents a certificate. With `optional`, a caller may omit its certificate, but the
server rejects an untrusted one. With `required`, both cases fail. The secure profile rejects
`optional` even on loopback.

## Service mesh

In a deployment with sidecar proxies, Orders can send its request to the local proxy over HTTP.
On a new connection the proxies authenticate each other before forwarding the request across
the network. The AuthZ proxy delivers it locally. The response follows the same protected path.

```mermaid
sequenceDiagram
    participant O as Orders
    participant P as Orders proxy
    participant Q as AuthZ proxy
    participant A as AuthZ
    P->>Q: Start TLS
    Q->>P: Server certificate and proof of key ownership
    P->>Q: Client certificate and proof of key ownership
    Note over P,Q: One handshake establishes the proxy connection
    O->>P: Local request 1 with JWT for order 42
    P->>Q: Encrypted request 1 with JWT
    Q->>A: Check access to order 42 with JWT
    Note over A: Validate the JWT and check access
    A-->>Q: Allow
    Q-->>P: Encrypted decision
    P-->>O: Allow
    O->>P: Local request 2 with JWT for order 99
    P->>Q: Encrypted request 2 over the same connection
    Q->>A: Check access to order 99 with JWT
    Note over A: Validate the JWT and check access
    A-->>Q: Deny
    Q-->>P: Encrypted decision
    P-->>O: Deny
```

The proxies manage their own connection pools and idle timeouts. Here they establish mTLS
before the first call and reuse the connection for the second. A proxy can also open a
connection on demand when the first local request arrives.

### Mesh configuration

For a deployment with an existing mesh, set the mode to `mesh` and omit native TLS blocks on
inter-process listeners.

```yaml
tls:
  between_processes: mesh
  secure_profile: true

oop_http:
  advertise_uri: "http://authz.gears.svc:8080"
```

Here `http` describes the application side of the proxy. The operator installs the mesh
and configures strict mTLS for all workloads, including gateway and Directory traffic.
The declaration tells ToolKit that the mesh protects these connections. ToolKit cannot check
whether the mesh intercepts traffic or whether the operator enforces its policy. If a process
calls a remote AuthN resolver over HTTP through the mesh, also set `require_tls: false` on the
`authn-resolver` dependency. Declaring the mesh does not allow plaintext for that client.

### Verifying mesh coverage

1. Trace a fresh Orders call to AuthZ in the mesh. Verify that both proxies report mutual
   authentication for the expected workloads. Repeat for Directory and gateway connections.
2. Check that network policy or a local bind prevents callers from reaching the application
   port around the proxy. A successful application request alone cannot prove mTLS.
3. When public and internal routes share a listener, verify that ingress allows only intended
   callers to reach internal routes. Strip any caller-supplied copies of proxy identity headers.

See [mesh requirements](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#mesh-mode).

## Mutual authentication and authorization

The processes verify peer certificates in native mode. In mesh mode the proxies verify them.
In both cases the application still checks credentials. On every tenant request, each receiving
service validates the bearer JWT. On platform calls it checks `X-ToolKit-Internal-Token`.
See [the two authentication planes](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md).

For example, if the TLS handshake succeeds but the user's JWT is invalid, AuthZ still rejects
the request. If the user lacks permission, AuthZ denies access to the order.

## Service discovery and secure connections

In native mode, ToolKit checks the destination each time a managed REST or gRPC client connects. If AuthZ
restarts and Directory returns a non-local HTTP address, ToolKit rejects it before Orders
sends the token. Check custom transports separately. For example, an SDK caller that supplies
its own `with_http_client` transport must configure address checks, certificate verification
and protection against plaintext retries.

The gateway proxy has its own gRPC connection to Directory. It checks
`gears.api-gateway.config.gateway_proxy.directory_endpoint` at startup and on every attempt,
including retries. In native mode it rejects a non-local HTTP endpoint before sending the
platform credential.

In mesh mode, a new HTTP destination may be valid. Verify mesh coverage when a service moves
or Directory advertises a different endpoint.

### Gateway and internal routes

In secure native mode, Flight Control exposes internal REST routes on a separate listener.
The public listener returns `404` for those routes. A gateway calling a gear directly must
trust its upstream CA, verify the server name and present a trusted client certificate when
the upstream requires one. The operator configures these settings on external gateways.

A route that a gear registers without an operation specification (a raw route) stays on the public
listener under the secure profile. OAGW has one, its proxy `/oagw/v1/proxy/{*path}`. The default
policy of api-gateway is its only bearer check, so the secure profile needs these values, which are
the defaults, and refuses others at startup:

```yaml
gears:
  api-gateway:
    config:
      require_auth_by_default: true
      auth_disabled: false
```

With the profile on, api-gateway also logs a warning at startup that names the paths on the public
listener that no operation declares. It does not report a raw method on a declared path.

The types-registry reads that `eventctl type list` and `eventctl type describe` use with
`--source registry` (or `both` for `list`) are internal routes. With the secure profile on in native
mode, these commands get `404` from the public listener. They must call the internal listener, which
needs trust and client certificate settings for the registry that `eventctl` does not have yet. These
settings are work to be done under
[#6470](https://github.com/constructorfabric/gears-rust/issues/6470). Until then the commands
are unsupported under the secure profile in native mode. Commands that read from the broker still work.

An event broker that runs as split dispatcher, ingest and delivery roles is unsupported in native
mode, because the dispatcher forwards requests in plaintext only. It is unsupported under the secure
profile in every mode, because the dispatcher does not take the process TLS policy. Run the broker as
a single process, or protect this hop with a mesh and the profile off. ToolKit does not check this
client, so verify that the mesh covers the hop. In every mode, leave `oop_http.tls` off on the ingest
and delivery roles. TLS for the dispatcher is tracked in
[#7003](https://github.com/constructorfabric/gears-rust/issues/7003). See
[event-broker dispatcher](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#event-broker-dispatcher).

In mesh mode, Flight Control can share a listener if ingress restricts internal routes.
The mesh protects the path between the gateway and the destination, including OpenAPI fetches.

### Health checks and OpenAPI

| AuthZ port in the native example | Who connects | What the listener accepts |
| --- | --- | --- |
| `8081` over HTTP | Kubelet | Only `/healthz`, `/readyz` and `/health`. Probes need no client certificate. |
| `8080` over HTTPS | Orders and the gateway | API calls and both OpenAPI paths, `/.well-known/openapi.json` and `/openapi.json`. With `client_auth: required`, every caller must present a trusted certificate. |

On `main`, the probe port also serves OpenAPI. Under the proposal, enabling `oop_http.tls`
moves both OpenAPI paths exclusively to the API listener. A successful health check therefore
cannot tell you whether the gateway can fetch the specification.

If the gateway cannot load OpenAPI, check its upstream URL, server name and client certificate
against the API listener. In mesh mode, check the proxy path and routing policy instead of
assuming the native example's port or TLS settings.

## Certificate lifecycle and automatic renewal

### Native certificates

The operator arranges issuance, renewal and delivery before expiry. Gears 1.0 can consume
files updated by external automation. The deployment examples are planned for Gears 1.1.

| Environment | How the operator can automate renewal | Planned example |
| --- | --- | --- |
| VM | With Smallstep `step-ca` configured, run [`step ca renew --daemon`](https://smallstep.com/docs/step-ca/renewal/) with the certificate and key paths. The client updates the local certificate file. | [#6785](https://github.com/constructorfabric/gears-rust/issues/6785) |
| Kubernetes | Supply an existing Secret or configure `issuerRef` so [cert-manager](https://cert-manager.io/docs/usage/certificate/) renews the certificate and updates the Secret. The Gears Helm chart mounts it and configures TLS and the probe port. | [#6786](https://github.com/constructorfabric/gears-rust/issues/6786) |

A certificate without an extended key usage extension is accepted in both roles. If the extension
is present, it must list `server auth` for a listener and `client auth` for a client, and both when
one certificate serves both roles. A gateway client certificate needs `client auth` only.

ToolKit checks the files every 30 seconds by default. It validates the whole bundle before
replacing the active certificate, key and trust set together. New connections use the new
material. Established connections keep their original TLS session until they close.

### Mesh certificates

The mesh operator configures the issuer, renewal and delivery to the proxies. Use the mesh's
own diagnostics to check active identities, trust roots and expiry. After rotation, verify a
fresh connection between proxies. ToolKit's PEM reload interval applies only to native bundles.

### Native reload failures

At startup a mismatched key stops the process. During reload, ToolKit logs the error, counts
the failure and keeps the previous bundle until a later poll succeeds. The replica can stay
ready even after a failed reload. If the old certificate expires, new handshakes that rely
on it fail. Monitor remaining lifetime and check the active fingerprints on every replica.

### Native CA rotation

1. Add the new CA alongside the old one in every affected trust bundle, including the upstream
   trust stores of external gateways that connect directly to gears. Verify both CAs on every replica.
2. Replace every certificate that the old CA issued: service certificates, and gateway client
   certificates if the installation CA issued them. Verify each replica's active certificate and
   test fresh connections from each gateway replica to processes using the new certificate. Both CAs
   are still trusted, so a successful connection does not prove which client certificate the gateway
   presents. Check the fingerprint of its active client certificate, or connect from the gateway to a
   canary worker that trusts only the new CA (and the separate gateway CA, if there is one).
3. Remove the old CA from the affected bundles and gateway trust stores. Verify the remaining
   CA fingerprints everywhere. Keep any separate CA used for gateway client certificates. Finish
   with a fresh connection from every gateway replica to the gear processes.

Compare the SHA-256 fingerprints of the loaded certificates with the expected values.
A reload counter alone cannot confirm which CAs a replica trusts.
See [rotation checks](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#rotation).

## Choosing a protection mode

Choose native mode if the installation can supply each process with certificates and trust
roots. Choose mesh mode when an existing mesh enforces mutual TLS on every network path
and the operator can prevent proxy bypass.

### Transition to native mTLS

Plan a maintenance window per service. During the switch, a load balancer can send an HTTP
request to an HTTPS replica or the reverse. Calls can fail while replicas use different protocols.

0. **Upgrade the callers first.** Every caller of an endpoint must run a release with TLS support
   before that endpoint changes to HTTPS: workers, child processes, the gateway proxy, independently
   built clients and deployment jobs. An older Directory client connects to an HTTPS address in
   plaintext and may send its platform token in cleartext. FIPS processes that cannot start against
   the old endpoint switch together with it, as step 1 describes.
1. **Prepare trust and identities.** Start with `none` and the secure profile off. List the HTTPS
   endpoints already in use and the CAs behind them: the `ca` of a client bundle replaces the public
   roots. If the gateway proxy or a Directory client needs another CA, use a client-only bundle for
   `tls.client`. Give it the process's own certificate and key and a `ca` file with both CAs. Never
   add the other CA to a bundle that a listener uses. Configure
   clients, including direct gateway upstreams, before switching listeners. On FIPS builds,
   upgraded directory clients of every worker and of the gateway proxy require HTTPS even in
   `none`, on loopback too, and Kubernetes DNS cluster clients default to HTTPS. The cluster client
   of an event-broker process then refuses its HTTP `grpc_endpoint` as well. Upgrade Flight
   Control and all workers in one window. In that window switch grpc-hub to TLS, both directory
   endpoints to `https` and the cluster listener, or declare an existing mesh. A hub on a Unix
   socket must move to TCP with TLS. The default Flight Control configuration uses a plaintext
   loopback directory endpoint, so a FIPS build does not start with it. That window already sets
   `tls.client`, so list the HTTPS endpoints and their CAs before it starts.
2. **Switch one service at a time.** Enable HTTPS with `client_auth: optional`. This accepts
   a missing client certificate and rejects an untrusted one. Update advertised and static
   endpoints, direct gateways, gRPC and DNS clients at the same time. When grpc-hub switches,
   update Directory endpoints for every gear process and the gateway proxy. When the cluster listener
   switches, restart cluster clients with a static or Kubernetes DNS address. Until then their cache,
   lock and election calls fail, and a leader that cannot renew its claim loses leadership. Move
   internal REST calls to Flight Control's internal host and port.
3. **Require client certificates.** Verify every caller, including gateway replicas. Test a
   fresh connection with `client_auth: required` before applying it to every replica.
4. **Enforce native transport.** Remove explicit `require_tls: false` overrides. Enable
   `native` and verify fresh connections on every network path.
5. **Enable the secure profile.** Set `tls.secure_profile: true` across processes. This rejects
   `optional` even on loopback, and `auth_disabled: true` or `require_auth_by_default: false` in
   api-gateway. Check that callers have stopped using public URLs for internal routes,
   `eventctl` included.

Follow the [full rollout order](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#rollout-order)
for the exact settings and upgrade constraints. The cluster SDK on `main` rejects HTTPS
overrides. An explicit HTTPS `grpc_endpoint` as a workaround for missing DNS-based TLS applies
only to releases that already support gRPC TLS.

The steps do not undo one at a time. To go back, follow the
[rollback order](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#rollback-order).

### Transition to a service mesh

Before selecting `mesh`, verify the [mesh requirements](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#mesh-mode)
across the installation. For an existing compliant mesh, declare the mesh on the first start
of upgraded clients. Check that application endpoints use the expected URI scheme and
inter-process listeners omit native TLS blocks. Verify new connections and ingress restrictions
before enabling the secure profile. Delete a `tls.mesh` key left from an earlier revision of this
proposal: ToolKit no longer has it and refuses unknown keys at startup.

## Gears 1.0 guarantees and responsibilities

| Area | Proposed Gears 1.0 guarantees | Operator responsibilities |
| --- | --- | --- |
| Native mode with the secure profile | ToolKit requires mTLS for managed non-local REST and gRPC calls, checks certificates and server names, and refuses plaintext fallback. | Configure bundles, endpoint names, direct gateways and any independently built clients. |
| Native certificates | ToolKit validates and reloads PEM files, reports failures and expiry, and logs active certificate fingerprints. | Choose a dedicated CA, issue and deliver short-lived certificates, renew them, monitor expiry and rotate trust. |
| Mesh mode | ToolKit checks the mode configuration and continues to validate request credentials. | Install the mesh, manage proxy certificates, enforce mTLS and prevent access around the proxies. |

Gears 1.0 provides no built-in CA or certificate renewal service. It does not check certificate
revocation lists (CRLs) or query OCSP responders. Mapping a verified certificate to a workload
identity remains a [future SPIFFE phase](../arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md).
