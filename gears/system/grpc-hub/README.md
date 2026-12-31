# gRPC Hub Gear

This gear builds and hosts the single `tonic::Server` instance for the process.

## Overview

The `cf-gears-grpc-hub` crate implements the `grpc-hub` gear and is responsible for:

- Hosting the gRPC server
- Installing gRPC services collected from other gears

## Configuration

```yaml
gears:
  grpc-hub:
    config:
      # TCP example: "0.0.0.0:50051"
      # Unix example (unix only): "uds:///tmp/cf-gears.sock"
      # Use an absolute socket path: clients under `tls.between_processes: native` or the
      # secure profile refuse a relative one, which depends on the working directory.
      # Windows named pipe example (windows only): "pipe://\\\\.\\pipe\\cf-gears"
      listen_addr: "0.0.0.0:50051"

      # Platform-plane (internal) authentication for ALL inbound gRPC RPCs
      # served by this hub, enforced by a transport-level Tower layer
      # (cpt-cf-adr-platform-plane-auth). When omitted, enforcement is
      # disabled (Profile 1 / in-process only) and every inbound RPC is
      # unauthenticated — a warning is logged at startup in that case, and a
      # TCP listener not bound to loopback refuses to start.
      internal_auth:
        # "shared_secret": a single pre-shared token (dev / single-node).
        provider: shared_secret
        secret: "dev-internal-token"
        peer_name: "toolkit-internal" # optional, defaults shown

        # "kube": a projected ServiceAccount token, validated via the
        # Kubernetes TokenReview API. Requires this gear's `k8s-auth`
        # Cargo feature to be enabled at build time; without it,
        # `provider: kube` is a hard `init` error, not a silent downgrade.
        # The hub only validates inbound tokens, so it needs the `verify`
        # block (an `init` error without it); a `present` block is unused.
        # provider: kube
        # verify:
        #   audiences: ["toolkit-internal"]

      # How an ABSENT credential is treated when `internal_auth` is set.
      # "required" (default) rejects every non-exempt RPC with no token;
      # "permissive" lets an absent token through (a present-but-invalid
      # token is always rejected, in either mode). Has no effect when
      # `internal_auth` is unset.
      internal_auth_enforcement: required

      # Optional override of the exempt gRPC method-path prefixes (default:
      # gRPC health-check + both reflection services). Each entry must be
      # non-empty and start with "/"; entries are matched on a method-path
      # segment boundary, so "/pkg.Svc/List" does not also exempt
      # "/pkg.Svc/ListSecrets". An empty list enforces on every method.
      # internal_auth_exempt_methods: ["/my.pkg.Svc/"]

      # Seconds a SUCCESSFUL platform-plane validation is cached, collapsing
      # a burst of calls carrying the same token into a single validation
      # round-trip (only benefits a remote backend, i.e. `kube` — the
      # shared-secret provider is a local comparison and is never cached).
      # `0` disables caching. Bounded at `init` by a maximum of 300s (5
      # minutes) to keep the token-revocation window tight; exceeding it is
      # a hard `init` error.
      internal_auth_cache_ttl_secs: 30
```

## TLS

[ADR-0013](../../../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md)
(`cpt-cf-adr-encryption-between-processes`). `tls` serves TLS on a TCP `listen_addr` with a
bundle from the process `tls.bundles` section:

```yaml
tls:
  between_processes: native
  bundles:
    internal:
      certificate: /etc/gears/tls/tls.crt
      private_key: /etc/gears/tls/tls.key
      ca: /etc/gears/tls/ca.crt

gears:
  grpc-hub:
    config:
      listen_addr: "0.0.0.0:50051"
      advertise_addr: "grpc-hub.gears.svc.cluster.local:50051" # host must be a SAN of the leaf
      tls:
        bundle: internal          # needs certificate + private_key
        client_auth: required     # none (default) | optional | required (need `ca`)
      internal_auth:              # still required on a non-loopback TCP listener, with or without tls
        provider: shared_secret
        secret: "dev-internal-token"
```

- The TLS listener of `oop_http` (`toolkit::runtime::TlsIncoming`, tokio-rustls on the process
  rustls provider), here with ALPN `h2` only: a client that offers ALPN protocols without `h2` is
  refused during the handshake, and one that offers no ALPN at all completes it and then fails
  at HTTP/2. tonic's own TLS features stay off. Each handshake runs in its own task with a 10 s
  timeout, so a client that never finishes its handshake does not hold up accepts. At most 1024
  connections are pending at once, from the TCP accept until the server takes the completed
  connection, and at most a quarter of them from one peer address (one /64 for IPv6); a
  connection beyond either limit is closed at once. A rotated bundle applies to new
  connections; open ones keep theirs.
- `client_auth: optional` verifies a client certificate when one is presented (a foreign-CA one
  is still refused); `required` refuses a connection without a certificate from the bundle's
  `ca` during the handshake. The verified chain reaches services as the request extension
  `grpc_hub::TlsConnectInfo`; nothing authorizes on it, platform-plane authentication stays with
  `internal_auth`.
- With `tls` set, the endpoint registered in the directory and the bound endpoint handed to
  Profile 2 children (`TOOLKIT_DIRECTORY_ENDPOINT`) are `https://`. The bound endpoint uses the
  `advertise_addr` host, or else the bound IP (`127.0.0.1` / `[::1]` for an unspecified bind).
- Start-up errors: an undefined bundle, a bundle without `certificate`/`private_key`,
  `client_auth: optional | required` with a bundle without `ca`, and `tls` on a UDS or named-pipe
  listener. Under `between_processes: native`, a listener not bound
  to loopback needs `tls` and an `advertise_addr` whose host is a SAN of the leaf, and a
  plaintext listener may advertise only a loopback IP literal. Under `mesh`, `tls` on a listener
  not bound to loopback is refused. Otherwise an `advertise_addr` host that is not a SAN of the
  leaf is logged as a warning. These are the rules of the `oop_http` listener.
- A reloaded leaf that no longer names the `advertise_addr` host is logged as a warning on the
  first handshake after the reload, and is served all the same.
- A failed handshake closes the connection, counts in `toolkit.tls.handshake.failures`
  (attributes `listener = grpc_hub`, `reason`) and emits a rate-limited audit event on the
  tracing target `toolkit::tls::audit`: at most 10 events per reason in 10 seconds, with the
  number left out in `suppressed` of the next event of that reason. Its fields are `event`
  (`tls_handshake_failed`), `listener`, `local_addr`, `peer_addr`, `bundle`, `reason`, `detail`
  and `suppressed`.

| `reason` | The handshake failed because |
|---|---|
| `timeout` | it did not complete within the handshake timeout |
| `closed_before_hello` | the connection closed before a complete `ClientHello` arrived (TCP health checks, port scans); counted in the metric, **not audited** |
| `not_tls` | the first bytes were not a TLS `ClientHello`, for example plaintext HTTP/2 |
| `no_client_certificate` | `client_auth: required` and the client presented no certificate |
| `untrusted_client_certificate` | the client certificate does not verify against the bundle's `ca` (another CA, expired, wrong usage) |
| `peer_rejected_server_certificate` | the client refused the hub's certificate (unknown CA, expired, no matching SAN) |
| `protocol_mismatch` | there is no common protocol version, cipher suite, signature scheme or ALPN protocol |
| `connection_closed` | the connection was reset or closed after the `ClientHello` |
| `overloaded` | the limit on pending connections, or one peer address's share of it, was reached; the connection was closed without a handshake, and `detail` says which |
| `other` | of anything else; see `detail` |

## License

Licensed under Apache-2.0.
