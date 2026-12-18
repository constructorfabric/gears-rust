# How mTLS works in Gears

Imagine a user asks CredStore to read a secret. CredStore asks the authorization service (AuthZ) whether
the user has permission. The two services run on different machines. How can they exchange the user's
token and the answer safely?

In the Gears 1.0 design, **mutual TLS (mTLS)** encrypts the connection and lets each side check the
other's certificate. AuthZ still decides whether the user may read the secret.

## What changes when you turn on mTLS?

| Connection | Can someone on the network read the request? | Who checks a certificate? |
|---|---|---|
| Plain HTTP | Yes, if nothing else protects the connection. | Neither side. |
| HTTPS with server authentication | No. TLS encrypts the request. | CredStore checks AuthZ. |
| HTTPS with mutual TLS | No. TLS encrypts the request. | Each service checks the other. |

A certificate authority (CA) signs certificates. Each service has a certificate, a private key and
a list of CAs it trusts. During the initial exchange, called the **handshake**, each service proves
it holds the private key for its certificate. The private key stays on its own machine.

## One permission check, step by step

Suppose CredStore uses a client configured by ToolKit to connect to `authz.gears.svc` with native mTLS.
Here is a simplified view of a new connection.

```mermaid
sequenceDiagram
    participant C as CredStore
    participant A as AuthZ
    C->>A: Start a TLS connection
    A->>C: Send server certificate and ask for a client certificate
    Note over C,A: CredStore checks the CA, dates and server name
    C->>A: Send client certificate
    Note over C,A: AuthZ checks the CA and dates
    Note over C,A: Both checks pass and the handshake finishes
    C->>A: May this user read the secret? (request with token)
    A-->>C: Allow or deny
```

Even a certificate signed by a trusted CA fails the server check if it only names `billing.gears.svc`.
If either check fails, CredStore stops before sending the token. It never retries over plain HTTP.

Once the connection is open, it can carry many requests. Each tenant request still carries a bearer
token (JWT) that the receiving service validates at every hop. Platform calls use
`X-ToolKit-Internal-Token`. In 1.0, a trusted client certificate alone gives the caller no roles or permissions.

## Who protects the connection?

The `tls.between_processes` setting selects a mode. The separate `tls.secure_profile` switch sets stricter
rules. Both default to off (`none` and `false`).

| Mode | Secure profile off | Secure profile on |
|---|---|---|
| `none` | Each connection can use TLS or plaintext. | Only local connections are allowed. |
| `native` | ToolKit requires TLS over the network. You can introduce client certificates in stages. | ToolKit requires mTLS over the network. |
| `mesh` | A named service mesh protects traffic between processes. | The operator must enforce mTLS and restrict access to internal routes in the mesh. |

In **native** mode, ToolKit handles TLS for the REST and gRPC clients it configures. This includes
calls to Directory, where services register and look up addresses. ToolKit checks each address before
connecting, even if a service restarts and Directory returns a different address.

An SDK can also create a client independently. Before enabling the secure profile, verify that this
client checks certificates and addresses and never retries a failed TLS connection over plaintext.
See [the client checks in #6470](https://github.com/constructorfabric/gears-rust/issues/6470).

On a TLS listener, `client_auth` controls the client certificate check. With `none`, only the server
presents a certificate. During a rollout, `optional` accepts a missing certificate but rejects an
untrusted one. With `required`, both cases fail. The secure profile rejects `optional` even on loopback.

In **mesh** mode, a local proxy can handle TLS for each service. Here is the same call with two proxies.

```mermaid
flowchart LR
    C[CredStore] -->|Local HTTP| P1[Proxy A]
    P1 ==>|mTLS over the network| P2[Proxy B]
    P2 -->|Local HTTP| A[AuthZ]
```

The operator must prevent callers from bypassing the proxies. Naming the mesh in Gears cannot
install it or verify its rules.

## What counts as local?

Deployment profiles describe where processes run. The secure profile controls which connections they may use.

- **Profile 1.** Both gears run in one process. A direct Rust call has no network connection to encrypt.
- **Profile 2.** Processes on one machine can use a loopback address, a Unix socket or a named pipe.
  If a worker moves to another VM, the secure profile requires native mTLS or a mesh for that network call.
- **Profile 3.** In Kubernetes, calls to a Service name such as `authz.gears.svc` count as network calls,
  even when both pods happen to run on the same node.

A loopback IP such as `127.0.0.1` or `::1` qualifies for the local exception. A name such as `localhost`
does not. A client that already requires TLS keeps that requirement.

## Where does the protection start?

A browser's HTTPS connection to the public gateway and the gateway's connection to a worker are
separate. With strict native mTLS, workers use Flight Control's internal listener for internal REST
routes. Those routes return `404` on the public listener. Browser users need no internal certificate.

A worker with TLS enabled can expose a separate HTTP port for health checks. Only health checks
work there. The gateway still needs the protected port to fetch the worker's OpenAPI document.

## Who renews certificates?

In 1.0, operators arrange for a CA to issue certificates and for new files to reach each process before
expiry. A VM agent can update the PEM files. On Kubernetes, cert-manager can update a mounted Secret.
Operators also monitor expiry and rotate the CA.

**Renewal** gives a service a new certificate. **Reloading** is how Gears starts using it. ToolKit checks
the files every 30 seconds by default. After a successful reload, new connections use the new certificate.
Existing connections stay open.

For example, the new certificate might arrive before its matching key. ToolKit logs the failed reload,
keeps using the previous certificate and key and tries again. If the old certificate expires first, new connections
that require it will fail. A healthy process alone does not prove that renewal worked.

To replace a CA, first make every process trust both CAs. Then replace the service certificates.
Remove the old CA only after every process has switched. Check the `TLS bundle reloaded` log on each
process after each change.

## Further reading

- [ADR-0013](ADR/0013-cpt-cf-adr-encryption-between-processes.md) explains the design and its limits.
- The [installation guide](https://github.com/constructorfabric/gears-rust/blob/779eac050e35df61acbff32362820b50b6cc0cec/deploy/TLS_INSTALL.md) covers configuration and rollout.
- The planned Gears 1.1 examples show automatic renewal with
  [Smallstep `step-ca` on VMs](https://github.com/constructorfabric/gears-rust/issues/6785) and
  [cert-manager on Kubernetes](https://github.com/constructorfabric/gears-rust/issues/6786).
