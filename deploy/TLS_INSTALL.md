# Installing with encryption between processes

How to protect the channels between Gears processes: native TLS/mTLS, or a service mesh you declare. The
decision and its rules are in
[ADR-0013](../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md); the design notes are in
[DESIGN.md](../docs/arch/toolkit-oop/DESIGN.md) (§3.9 TLS values, §4 Flight Control Composition). Chart mechanics
are in [README.md](README.md).

For a diagram of the certificate checks, see
[mTLS between Gears processes](../docs/toolkit_unified_system/17_mtls_between_processes.md).

Both modes are off by default, and a chart renders exactly as before until you switch them on.

## Who manages certificates in Gears 1.0?

For native TLS and mTLS, you arrange for certificates to be issued, renewed and delivered to each process.
You also rotate the certificate authority (CA) and set up expiry alerts. On VMs, an agent can update the PEM
files in place. On Kubernetes, use cert-manager with your own issuer or supply a Secret that you keep up to date.

Gears checks the PEM files every 30 seconds by default. It applies valid updates to new connections without
a restart. If an update fails validation, Gears keeps the last valid bundle. **Gears does not issue or renew
certificates.** Set up renewal before the first certificate expires.

The [Gears 1.1 deployment examples](https://github.com/constructorfabric/gears-rust/issues/6784) will show how
to automate renewal with an external CA. The main example uses
[Smallstep `step-ca` on VMs](https://github.com/constructorfabric/gears-rust/issues/6785).
A separate example uses [cert-manager on Kubernetes](https://github.com/constructorfabric/gears-rust/issues/6786).
Both use the PEM file support in Gears 1.0 and require no changes to ToolKit.

## Choose a mode

| Mode | Set | Who encrypts | Use when |
|---|---|---|---|
| none (default) | nothing | nobody | local development, single-host Profile 2 over UDS or loopback |
| native | `tls.between_processes: native` | each Gears process, inside its own rustls (FIPS) provider | Kubernetes without a mesh, VMs, bare metal, multi-host Profile 2 |
| mesh | `tls.between_processes: mesh` | the mesh proxies; Gears speaks plaintext to its local proxy | the cluster already runs Istio, Linkerd or similar |

Do not enable both on one listener: under `mesh` a `tls` block on an inter-process listener is a start-up error, and
the charts refuse `tls.enabled` together with `betweenProcesses: mesh`.

The [secure installation profile](#secure-installation-profile) (`tls.secure_profile: true`; in the charts
`tls.secureProfile: true`) is a separate switch, off by default. It is the last rollout step. The charts accept it with
`native` and `mesh` and refuse it with `none`: that pair is only for a single-host installation without the charts.

Process-level keys (the same for every process):

```yaml
tls:
  between_processes: native
  bundles:
    internal:
      certificate: /etc/gears/tls/tls.crt   # PEM chain, leaf first
      private_key: /etc/gears/tls/tls.key
      ca: /etc/gears/tls/ca.crt             # trust set for every peer; a CA dedicated to this installation
      reload_interval: 30s
  client:
    bundle: internal
oop_http:
  advertise_uri: "https://orders.gears.svc.cluster.local:8080"   # a host that is a SAN of the certificate
  probe_bind_addr: "0.0.0.0:8081"                                 # plaintext: /healthz, /readyz, /health only
  tls:
    bundle: internal
    client_auth: required                                         # none (runtime default) | optional | required
```

Set `client_auth` explicitly. The runtime default is `none`: a listener whose `tls` block leaves it out serves TLS but
asks for no client certificate, also under `native`. The charts always render it, from `tls.clientAuth`, whose default
is `required`.

Flight Control adds `gears.api-gateway.config.internal_bind_addr`, `internal_advertise_uri`, `internal_tls` and
`gears.grpc-hub.config.tls` (with `advertise_addr`); its edge listener stays outside this guide (ADR-0007).

## Kubernetes with cert-manager

Prerequisites: cert-manager is installed, and you have an `Issuer` or `ClusterIssuer` whose CA is dedicated to this
installation. Any certificate that CA issues is accepted as a peer, so never point this at a corporate root that also
signs unrelated hosts. The chart does not choose an issuer: `tls.certManager.issuerRef.name` has no default.

Four charts have the TLS integration: `flight-control`, `hello`, `api-contracts` and `api-contracts-consumer`. They take
the same values, and "the charts" in this guide means these four. In the umbrella chart the values go under each
subchart's key, see [The umbrella chart](#the-umbrella-chart).

The `cluster` and `event-broker` charts do not have it yet: no `tls` values, no values schema and no `Certificate`
template. Installed with these charts, both processes serve plaintext. Do not set `tls` values for them: the render does
not validate them as this guide describes.

```yaml
tls:
  enabled: true
  listeners: true                   # false: bundle and clients only (rollout step 1)
  clientAuth: optional              # tighten to `required` in step 3 of the rollout
  secureProfile: false              # true in step 5 of the rollout
  probePort: 8081                   # OoP charts: required while the listeners serve TLS; Flight Control: 0
  certManager:
    enabled: true
    issuerRef: { name: gears-ca, kind: ClusterIssuer }
    duration: 168h                  # short-lived: there is no revocation list
    renewBefore: 48h
```

What the chart then does:

- creates a `Certificate` (ECDSA P-256 by default; `tls.certManager.privateKey.algorithm: RSA` defaults to 2048 bits;
  usages digital signature, server auth and client auth, `rotationPolicy: Always`) whose
  `dnsNames` are the Service name and its `.<ns>`, `.<ns>.svc` and `.<ns>.svc.<clusterDomain>` forms (Flight Control
  also covers `<name>-internal`, already in step 1 of the rollout, and the IP address `127.0.0.1`); add per-instance
  names with `tls.extraDnsNames` and IP addresses with `tls.ipAddresses`;
- mounts the Secret read-only at `/etc/gears/tls` (keys `tls.crt`, `tls.key`, `ca.crt`; file mode `0440`, with
  `fsGroup: 1000` (`tls.fsGroup`) added to the pod security context so the uid 1000 process can read the key). Under
  admission that assigns groups per namespace (OpenShift's `restricted` SCC, for example), set `tls.fsGroup` to a
  group in the namespace's range, or set `podSecurityContext.fsGroup`, which takes precedence;
- merges the `tls` bundles, `oop_http.tls` and the `https` `advertise_uri` into the config;
- adds a `probe` port, sets `oop_http.probe_bind_addr` to it and points the kubelet probes there. The probe port is
  plaintext and serves only `/healthz`, `/readyz` and `/health`. The render fails when an OoP chart serves TLS
  with `tls.probePort: 0` or with a probe port equal to `service.port`, an enabled `grpc.port` or the port of
  `oop_http.listen_addr`. It also fails when an override moves `oop_http.probe_bind_addr` off `tls.probePort` or to
  loopback, where the kubelet cannot reach it. Flight Control keeps its probes on the edge listener and refuses a
  non-zero `tls.probePort`.

`ca.crt` in the Secret: cert-manager fills it for CA, Vault and Venafi issuers; a self-signed or ACME issuer does not.
For those, create the Secret yourself (`tls.secretName`, keys renamed with `tls.secretKeys` if needed). To use a
Secret you manage instead of a `Certificate`, set `tls.enabled: true` and `tls.secretName: <secret>` and leave
`certManager.enabled: false`. cert-manager always writes the keys `tls.crt`, `tls.key` and `ca.crt`, so the render fails
when `tls.secretKeys` names other keys together with `certManager.enabled: true`. The leaf must carry the SANs the chart
would have requested: the Service names above, and for Flight Control also the four `<name>-internal` forms and the IP
address `127.0.0.1` (its reverse proxy dials its own grpc-hub at `https://127.0.0.1:<grpc.port>`).
`tls.certManager.enabled` without `tls.enabled` is a render error.

Rotation needs no restart: cert-manager renews the Secret, the kubelet updates the mounted files, and the process
re-reads them within `reloadInterval`. A failed reload keeps the old material, logs the bundle and file and counts
`toolkit.tls.bundle.reload_failures`; alert on `toolkit.tls.bundle.leaf_remaining_validity` before an expiry. New
handshakes use the new leaf; established connections keep theirs until they close.

Rotate the CA in three phases, and start each one only when every replica of every process has loaded the material of
the previous one. A process whose reload failed stays ready with the old material, so readiness does not show the
difference.

1. Add the new CA to the trust set. With cert-manager, `ca.crt` holds only the issuing CA, so it cannot carry both CAs
   during the overlap. Distribute the trust set separately: a trust-manager `Bundle` (or a ConfigMap you manage) with
   the old and new CA, mounted with `extraVolumes` and `extraVolumeMounts`, and `tls.config.tls.bundles.internal.ca`
   pointed at that file (`tls.config` is merged last, also with `tls.listeners: false`). Every bundle that verifies these peers needs both CAs,
   `gear-facing` of the gateway split below included.
2. When every replica has loaded both CAs, switch the issuer to the new CA and renew every leaf. A process that still
   has the old trust set refuses peers with a new leaf.
3. When every replica has loaded its new leaf, drop the old CA from the trust set. A process that still presents an old
   leaf is refused by its peers after that.

Confirm each phase by comparing certificate fingerprints on every replica. Each time a process publishes a bundle, it
logs `TLS bundle loaded` (at start-up) or `TLS bundle reloaded`, level `INFO`, with these fields:

| Field | Value |
|---|---|
| `bundle`, `generation` | the bundle name, and a counter that rises with every reload |
| `leaf_sha256` | SHA-256 of the leaf certificate (DER, lowercase hex) |
| `trust_ca_sha256` | SHA-256 of each CA certificate in `ca` (DER, lowercase hex), sorted and joined with commas |

A reload line or a higher `generation` alone confirms nothing: a routine leaf renewal reloads the bundle while the
trust set is still the old one. Compute the expected values from the certificate files, one certificate per file:

```sh
fp() { openssl x509 -in "$1" -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1; }
trust() { for ca in "$@"; do fp "$ca"; done | sort -u | paste -sd, -; }

trust old-ca.crt new-ca.crt      # phase 1: trust_ca_sha256 on every replica (add any other CA the bundle holds)
trust new-ca.crt                 # phase 3: trust_ca_sha256 on every replica

# Phase 2: leaf_sha256 on every replica that mounts this Secret, and proof that the leaf comes from the new CA.
kubectl get secret -n <namespace> <secret> -o jsonpath='{.data.tls\.crt}' | base64 -d > leaf.crt
fp leaf.crt
openssl verify -CAfile new-ca.crt -untrusted leaf.crt leaf.crt
```

Print what each replica uses now, from the last line it logged for the bundle:

```sh
bundle=internal                  # repeat for every other bundle that verifies these peers, such as gear-facing
for pod in $(kubectl get pods -n <namespace> -l app.kubernetes.io/instance=<release> -o name); do
  line=$(kubectl logs -n <namespace> "$pod" | grep -E 'TLS bundle (re)?loaded' |
    grep -E "bundle\"?[:=]\"$bundle\"" | tail -n 1)
  echo "$pod"
  echo "  trust_ca_sha256 $(sed -nE 's/.*trust_ca_sha256"?[:=]"?([0-9a-f,]+).*/\1/p' <<<"$line")"
  echo "  leaf_sha256     $(sed -nE 's/.*leaf_sha256"?[:=]"?([0-9a-f]+).*/\1/p' <<<"$line")"
done
```

Start the next phase only when, on every replica of every release:

- phase 1: `trust_ca_sha256` equals the value for both CAs;
- phase 2: `leaf_sha256` equals the fingerprint of the new leaf of that process;
- phase 3: `trust_ca_sha256` equals the value for the new CA alone.

An empty value means that the line is no longer in the log or carries no fingerprints. Restart that pod and read its
`TLS bundle loaded` line. In phase 2, `toolkit.tls.bundle.leaf_remaining_validity` also rises on each replica that has
its new leaf. A flat `toolkit.tls.bundle.reload_failures` is not a confirmation: it also stays flat while the files have
not reached the pod. With `reload_interval: 0s` nothing is reloaded, so restart the processes in each phase.

Flight Control (the `flight-control` chart) with `tls.enabled: true`:

- opens the internal listener on `tls.internalListener.port` (8443) behind a separate Service
  `<name>-internal`, and sets `internal_advertise_uri` to that Service's DNS name. That host is routable, so do not
  set `internal_allow_loopback_advertise` in chart values. The port must differ from
  `service.port` and `grpc.port`. Change it only with `tls.internalListener.port`: an `internal_bind_addr` override
  on another port is a render error. When `<name>` is longer than 54 characters, the Service name uses its first 54,
  so that it fits the 63 characters Kubernetes allows; read the exact name from the rendered Service;
- turns grpc-hub's TCP listener into a TLS listener that advertises `<name>:<grpc.port>`;
- points its own reverse proxy at `https://127.0.0.1:<grpc.port>`: a plaintext endpoint cannot talk to a TLS
  listener, and the loopback address keeps the proxy on its own pod's in-memory directory (through the Service it
  could reach another replica during a rolling update). The certificate covers `127.0.0.1` (`tls.loopbackIpSan`).
  With cert-manager, the render fails when this address is not a SAN of the certificate;
- keeps `internal_routes_on_edge: true` until every worker uses the internal listener. Then set
  `tls.config.gears.api-gateway.config.internal_routes_on_edge: false`. With `tls.secureProfile: true` the chart
  renders `false` itself, and an override back to `true` is a render error. Remove the key before you go back to
  `tls.listeners: false`: api-gateway does not start with it when there is no internal listener.

The chart's own listener settings are in `tls.internalListener.config` and `tls.listenerConfig` (grpc-hub TLS and the
proxy endpoint). They are merged only while the listeners serve TLS. `tls.config` is yours: each chart merges it last
whenever `tls.enabled` is true, also with `tls.listeners: false`, so a key you set there overrides every chart default.
Three uses are render errors: a listener `tls` block in it while `tls.listeners` is `false`; an api-gateway `internal_*`
key that needs `internal_bind_addr` in a config without it; and any `tls.config` under `mesh`, where nothing would use
it. With `tls.enabled: false` and mode `none`, `tls.config` is left out **without an error**, so that you can roll back by
switching TLS off and keep your overrides. The other side of this is that a `tls.config` with a forgotten `tls.enabled`
gives a plaintext process, so check the rendered config. The render checks the merged result against the rules of the
mode and the secure profile.

Workers: set `directoryEndpoint` to `https://<flight-control>:50051` in the step that switches grpc-hub (below).
The charts do not rewrite it, because that switch is a rollout window of its own. With `betweenProcesses: native`
the chart refuses a plaintext non-loopback `directoryEndpoint` and a Flight Control chart with the internal
listener disabled. The default worker endpoint host is `flight-control`, which matches the Flight Control
certificate only when that release's full name is `flight-control` (the umbrella sets `fullnameOverride:
flight-control`). For any other release name, set `directoryEndpoint` to its Service name, which the certificate
covers.

Install order inside the cluster: install the issuer, then Flight Control, then the workers, as without TLS.

### The umbrella chart

`toolkit-platform` has no `tls` values of its own. Set them under the key of each subchart that you install. A `tls`
block at the top level would reach no subchart, so it is a render error:

```yaml
flight-control:
  tls:
    enabled: true
    betweenProcesses: native
    certManager: { enabled: true, issuerRef: { name: gears-ca, kind: ClusterIssuer } }
hello:
  directoryEndpoint: "https://flight-control:50051"
  tls:
    enabled: true
    betweenProcesses: native
    certManager: { enabled: true, issuerRef: { name: gears-ca, kind: ClusterIssuer } }
# the same for api-contracts and api-contracts-consumer
```

Give each of these subcharts that you enable a `tls` block. One without it stays plaintext, and the render cannot detect
that. The `event-broker` and `cluster` subcharts have no TLS integration yet and stay plaintext.

## An external gateway that calls gear Services directly

With `client_auth: required`, an external gateway or ingress (Kong, Envoy, Tyk) that proxies to gear Services, not to
Flight Control's edge listener, must present a client certificate. Do not issue it from the installation CA. Peers are
trusted by CA, so such a certificate would also pass the handshake of Flight Control's internal listener and of every
grpc-hub, and only the per-request tokens would separate its holder from the internal routes (ADR-0013,
"Consequences"). Split the trust instead:

1. Create a separate CA for gateways and issue the gateway's client certificate from it (extended usage client auth
   only). It must have its own root, not be an intermediate under the installation root: a certificate that chains to
   the root in `ca.crt` is accepted wherever `ca.crt` is trusted, so the split would have no effect. The gateway
   verifies the gears' server certificates against the installation CA.
2. Give each gear that the gateway calls a second bundle with the same certificate and key, whose `ca` file holds both
   CAs, and use it on `oop_http` only:

   ```yaml
   tls:
     bundles:
       internal:                                       # installation CA only
         certificate: /etc/gears/tls/tls.crt
         private_key: /etc/gears/tls/tls.key
         ca: /etc/gears/tls/ca.crt
       gear-facing:                                    # installation CA and gateway CA
         certificate: /etc/gears/tls/tls.crt
         private_key: /etc/gears/tls/tls.key
         ca: /etc/gears/gateway-trust/ca-bundle.crt
     client:
       bundle: internal
   oop_http:
     tls:
       bundle: gear-facing
       client_auth: required
   ```

3. Leave everything else on `internal`: `tls.client`, the gear's own grpc-hub, and in Flight Control `internal_tls` and
   grpc-hub. Never add the gateway CA to the `ca` of those: a listener would accept the gateway, and a client would
   accept a server certificate issued by the gateway CA.

With the charts, put both CA certificates in a ConfigMap (or a trust-manager `Bundle`), and in the values of each gear
that the gateway calls set:

```yaml
extraVolumes:
  - name: gateway-trust
    configMap: { name: gears-gateway-trust }           # key ca-bundle.crt: installation CA and gateway CA
extraVolumeMounts:
  - { name: gateway-trust, mountPath: /etc/gears/gateway-trust, readOnly: true }
tls:
  config:
    tls:
      bundles:
        gear-facing:
          certificate: /etc/gears/tls/tls.crt
          private_key: /etc/gears/tls/tls.key
          ca: /etc/gears/gateway-trust/ca-bundle.crt
    oop_http:
      tls: { bundle: gear-facing }
```

The Flight Control chart needs no change. To check the split, connect to the internal listener with the gateway's
certificate: the handshake must fail, and Flight Control logs an audit event with the reason
`untrusted_client_certificate` (target `toolkit::tls::audit`).

```sh
openssl s_client -connect flight-control-internal:8443 -CAfile ca.crt -cert gateway.crt -key gateway.key
```

## Certificates managed as files (VMs, bare metal, Virtuozzo, multi-host Profile 2)

You place PEM files from any CA (corporate PKI, Vault PKI, step-ca, OpenSSL) and renew them in place. ToolKit picks
the change up by polling; it needs no signal and no restart.

1. Issue one leaf per host or process. SANs must cover every host name or IP address that peers dial: the host
   in `advertise_uri` (Profile 2: the host or IP address), `internal_advertise_uri` and grpc-hub's `advertise_addr`.
   Include the key usage digital signature and the extended usages server auth and client auth. Use an ECDSA P-256 or RSA key; a FIPS build accepts only what
   its provider accepts.
2. Put `tls.crt` (leaf first, then intermediates), `tls.key` and `ca.crt` in one directory, for example
   `/etc/gears/tls`, readable by the service user only (`0750` directory, `0640` key, owner `root`, group `gears`,
   or `0400` owned by `gears`). The charts use `0440` with an `fsGroup` for the same reason.
3. Configure `tls.bundles`, `oop_http.tls` and the `https` advertise URI as in the example above. With
   `client_auth: required` set `oop_http.probe_bind_addr` to a loopback or management address and point your
   monitoring there: a probe without a client certificate fails the TLS listener.
4. Run the process under systemd. The unit needs nothing TLS-specific:

   ```ini
   [Service]
   User=gears
   ExecStart=/opt/gears/bin/orders-oop --config /etc/gears/orders.yaml
   Restart=on-failure
   ```

5. Renew by writing the new files in place: write each to a temporary name and `rename(2)` it over the old one,
   certificate and key within the same second. The process re-reads the three files every `reload_interval` (30 s by
   default; `0s` turns reloading off) and validates the chain, the key match and the validity period before it swaps.
   If a poll sees the new certificate with the old key, that poll fails once, keeps the old material and succeeds on
   the next tick.
   Rotate the CA in the three phases of the cert-manager section above, with the same confirmation in the log of every
   process; here `ca.crt` itself holds both CAs during the overlap.
6. Watch the same two metrics as above, and treat a rising `reload_failures` count as an incident.

A Profile 2 host that spawns children on loopback needs no certificates for them: a listener bound to loopback, a UDS
or a named pipe is exempt, as is a client that dials a loopback IP literal or a UDS. A host name, `localhost` included,
gets no exemption. Flight Control refuses to advertise its internal listener at a loopback host. When every process runs
on this one host, set `gears.api-gateway.config.internal_allow_loopback_advertise: true`, and
`oop_http.allow_loopback_advertise: true` in each worker.

## Mesh mode

`tls.between_processes: mesh` (in the charts `tls.betweenProcesses: mesh`) tells Gears that a mesh encrypts and
authenticates every inter-process hop. Gears then serves plaintext and refuses a `tls` block on its inter-process
listeners. No other key names or describes the mesh.

**Gears cannot check that the mesh exists, covers a hop or is strict.** Under `mesh` a client without its own
`require_tls` accepts a plaintext `http://` endpoint, also in a FIPS build. If the mesh is missing on a hop, the bearer
and platform tokens travel over that hop in cleartext, and no Gears process reports an error. Where you cannot confirm
the conditions below on every hop, use `native`.

The declaration is your statement, and you carry the conditions of
[SECURITY.md §15, requirement 7](../docs/security/SECURITY.md#requirements-for-a-zta-aligned-gears-service) for a
channel that is not ToolKit's own mTLS:

1. **Strict mTLS for every workload of the installation**: for example Istio `PeerAuthentication` in `STRICT`
   mode, Linkerd with its default mTLS and no opaque-port bypass. Include the control-plane workloads
   (Flight Control) and the probe path.
2. **The application port cannot be reached around the proxy**: a `NetworkPolicy` that admits only the proxy and
   kubelet probes, or a localhost bind where the mesh supports it.
3. **Any identity the proxy passes to the application arrives over a trusted path, and the proxy strips client-supplied
   copies.** ToolKit reads none today; both auth planes keep validating their own credentials (tenant JWT, platform
   token).

Confirm conditions 1 and 2 on every hop between Gears processes, not once for the namespace. Both ends need a proxy, and
the port must not be excluded from it:

| Hop | Server port to check |
|---|---|
| Gear to gear, REST and gRPC contract calls | the gear's `oop_http` port and its grpc-hub port |
| Worker to Flight Control: registration, heartbeat, resolution | Flight Control's grpc-hub port (50051) |
| Worker to Flight Control: types-registry, and any AuthN or AuthZ resolver it hosts | Flight Control's edge port, or its internal listener when configured |
| GTS publication Job to Flight Control | the same ports; the Job's pod needs a proxy too, and the proxy must let the Job complete |
| Flight Control to gear: reverse proxy and OpenAPI fetch | the gear's `oop_http` port |
| Any consumer to the cluster process (event-broker, for example) | the cluster process's grpc-hub port (50051) |
| External gateway to gear, when it calls gear Services directly | the gear's `oop_http` port; the gateway must be in the mesh |

Block the internal routes for traffic from outside the installation. Under `mesh` the charts render no internal
listener, so Flight Control's edge port serves the internal routes together with the public ones, also with the secure
profile. The chart's own Ingress sends `/` to that port by default.

**Recommended: allow only your public paths at the ingress and refuse everything else.** A new internal route then
stays closed without a change at the ingress. With the chart's Ingress, list the public path prefixes in
`ingress.hosts[].paths` instead of `/`.

If you cannot list your public paths, deny the internal ones as a fallback, at the ingress or in the mesh's
authorization policy, and allow them only from Gears workloads inside the mesh:

| Prefix | Served by |
|---|---|
| `/types-registry/v1/` | types-registry in Flight Control |
| `/types-registry/v2/` (includes `/types-registry/v2/platform/`) | types-registry in Flight Control |
| `/service-discovery/v1/gears` | service-discovery in Flight Control |
| `/authn-resolver/v1/` | authn-resolver, in every process that serves it on an edge with `gears.authn-resolver.config.rest.enabled: true` (default `false`). Flight Control contains the gear in its default build (feature `static-authn`) and with the feature `oidc-authn` |
| `/authz-resolver/v1/evaluate`, `/authz-resolver/v1/evaluations` | authz-resolver, only when you host it in the same process as an edge; Flight Control does not |

With `gears.api-gateway.config.prefix_path` set, each path starts with that prefix. The list covers the gears of this
repository only: any route that a gear does not declare as exposed, or that authenticates with a platform token, is
internal, so add such routes of your own gears and check the list again at each upgrade.

With either form, check from outside that each prefix in the table is refused at the ingress. A `401`
from Gears shows that the request still reaches the process.

For each hop, check three things with the mesh's own tools:

- the connection is mTLS and the mesh shows the expected identity on both ends (`istioctl x describe pod`,
  `linkerd viz edges`);
- a plaintext request from a pod without a proxy to the same port is refused;
- the workload cannot start without its proxy: injection is enforced for the namespace, and no pod annotation
  excludes a port.

Repeat the checks after an upgrade of the mesh and for each new workload or port.

Where the proxy sits in a FIPS deployment: the proxy's TLS is outside the binary's FIPS module, and a FIPS build
logs a warning under `mesh` for that reason.

### What native mTLS and a mesh do and do not meet

Both meet the channel conditions of requirement 7: integrity, confidentiality and authentication of the peer to the
installation's trust root. Neither delivers a verified peer workload identity to the application. Under a mesh
ToolKit reads no proxy-supplied identity; under native mTLS it keeps the verified certificate chain as a request
extension but maps it to no workload. Identity delivery waits for the SPIFFE phase of
[ADR-0006](../docs/arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md). Until then each call is
authenticated by the tenant JWT or the platform token, not by the channel, and the receiving service still has to
check that the calling workload may perform the operation (requirement 6).

Revocation: there is no revocation list. Use short-lived certificates and rotate the CA when a key is lost.

## Rollout order

Moving a running installation from none to native. Each step is one config or chart change; do not skip ahead.

1. **Bundles and clients.** Give every process the certificate Secret or files and set `tls.client`. Clients now
   present a certificate and verify TLS servers, and still accept `http` endpoints (not in a FIPS build, see
   [FIPS builds](#fips-builds)). With the charts: `tls.enabled:
   true` and `tls.listeners: false` (the Secret is mounted and `tls.bundles` and `tls.client` are rendered; the
   listeners, advertised URIs and probes stay as they were). `tls.config` is already merged in this step; add its
   listener `tls` overrides, if you have any, in step 2. First list the `https` endpoints the installation already
   uses and the CAs of their chains: the `ca` of a bundle replaces the public roots for the clients that select it.
   See step 1 of the
   [rollout order in ADR-0013](../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#rollout-order).
2. **Listeners, one service at a time, with `client_auth: optional`.** Switch a service (chart:
   `tls.listeners: true`, `tls.clientAuth: optional`): its listener turns to TLS and workers re-register with `https`. Change every static `clients.*.endpoint` that points at it to `https` in the
   same step. A listener is TLS or plaintext, never both, so this step is not seamless for the service being
   switched: while its replicas roll, a Service VIP balances over pods of both kinds and the directory holds both
   schemes. Calls that land on the wrong kind fail at connect time. A retry hides such a failure only when a later
   attempt reaches a replica of the right kind: callers still see errors when the attempts run out, when the method is
   not retryable, and while the circuit breaker of the endpoint is open. Expect failed calls for the length of that
   roll, plan a window per service and switch the least critical first.
   - **Directory endpoint window.** When Flight Control's grpc-hub switches, change every worker's
     `TOOLKIT_DIRECTORY_ENDPOINT` (the chart's `directoryEndpoint`) to `https` in the same step. A worker that has
     not restarted with the `https` endpoint cannot register or heartbeat; it re-registers once it reaches
     Flight Control again. Restart the workers together with the hub switch. Profile 2 children get the endpoint from
     grpc-hub's bound endpoint. Flight Control's own reverse proxy is a client of the same hub: without the charts,
     change `gears.api-gateway.config.gateway_proxy.directory_endpoint` to `https://127.0.0.1:<port>` in the same step
     and include the IP SAN `127.0.0.1` in Flight Control's certificate. Otherwise the proxy keeps dialling plaintext
     and receives no routes. The chart does both.
   - **Cluster endpoint.** In Kubernetes a consumer of the cluster gear without a configured address dials the
     Service name that it derives from Kubernetes DNS. It derives `https` automatically under `native` or when its
     effective `require_tls` is true, including the FIPS default in `none`, and verifies the Service DNS name against
     the server certificate. Otherwise it derives `http`. A failed handshake never switches it to `http`. When the
     cluster process's grpc-hub switches, set `gears.cluster-sdk.clients.consumes.cluster.require_tls: true` in every
     consumer in the same step. A FIPS build already has that default, so upgrade FIPS consumers together with this
     switch. An explicit `grpc_endpoint` is no longer needed. If you set one, it takes precedence and must use `https`.
   - To switch Flight Control's REST internal listener first and the hub later, set
     `tls.listenerConfig.gears.grpc-hub.config.tls=null`, `...grpc-hub.config.advertise_addr=null` and
     `...api-gateway.config.gateway_proxy.directory_endpoint=null`, then remove the overrides at the hub step. This
     order is not available in a FIPS build.
   - **Static Flight Control endpoints.** The routes that workers call (types-registry, GTS publication, a resolver
     hosted there) move to the internal listener. Workers that resolve through the directory follow it without a
     change. Change every static `clients.*.endpoint` that points at Flight Control, and the registry endpoint of the
     GTS publication Job, from the edge listener to the host and port of `internal_advertise_uri` (the chart:
     `https://<name>-internal:8443`). Changing only the scheme does not work: the edge
     listener has no TLS setting. Flight Control's `internal_routes_on_edge` stays `true` in this step, so workers that
     still have the edge endpoint keep working until they are changed.
3. **Require certificates.** Set `client_auth: required` (`tls.clientAuth: required`) on the listeners.
4. **Declare native.** First confirm that no static endpoint points at Flight Control's edge listener any more:
   native refuses its plaintext address. Remove explicit `require_tls: false` overrides. Set
   `tls.between_processes: native` (`tls.betweenProcesses: native`): every inter-process client now requires TLS,
   Kubernetes DNS clients derive `https`, a configured plaintext endpoint that is not local is a start-up error, and a
   discovered one is refused when a client dials it.
5. **Enable the secure profile.** First audit the SDK clients that your code builds itself. The checks of the mode and
   the profile cover only clients that ToolKit configures (`#[consumes]`, the directory, the cluster SDK, the reverse
   proxy). A client built directly from an SDK constructor or its own HTTP client uses only the TLS policy your code
   gives it. Find each one, give it the process's client TLS context or an equivalent bundle, and check that it uses
   an `https` endpoint. Integration of the SDKs is tracked in
   [#6470](https://github.com/constructorfabric/gears-rust/issues/6470). Then set `tls.secure_profile: true` (`tls.secureProfile: true`) on every process. Flight
   Control stops serving internal routes on the edge, so stale callers there receive a 404.

For mesh the order is the mesh's own (permissive, then strict); declare `tls.between_processes: mesh` once strict
mode is on, and remove any Gears TLS config at the same time. Enable the secure profile after that.

## FIPS builds

In a FIPS build an unset `require_tls` means `true`, and the directory clients have no setting of their own. Outside
`mesh` they refuse every plaintext endpoint, **in mode `none` too, loopback and UDS included**. This applies to:

- every worker's `TOOLKIT_DIRECTORY_ENDPOINT` (the charts' `directoryEndpoint`, default `http://flight-control:50051`);
- Flight Control's `gears.api-gateway.config.gateway_proxy.directory_endpoint` (the chart's default is
  `http://127.0.0.1:<grpc.port>`).

A FIPS build with either default stops at start-up, and the error names the endpoint. The charts do not know whether an
image is a FIPS build, so the render does not catch this. Releases before this TLS support accepted plaintext here.
Before you upgrade a FIPS installation, prepare one of these changes and apply it together with the new images:

- **Native TLS.** Enable TLS on grpc-hub and change both directory endpoints to `https` in the same step. Flight
  Control's certificate needs the IP SAN `127.0.0.1`, and every process needs `tls.client` with the CA. With the
  charts: `tls.enabled: true` with `tls.listeners: true` on Flight Control, which also switches the proxy endpoint and
  requests the SAN, and `tls.enabled: true` with `directoryEndpoint: https://<flight-control>:50051` on every worker.
  Start with `tls.clientAuth: optional`. Rollout step 1 (`tls.listeners: false`) does not work here on its own, because
  it leaves the hub plaintext. Do the endpoint and CA inventory of rollout step 1 before this upgrade: `tls.client`
  is set here, so a client that reaches a server with a public certificate stops trusting it.
- **A mesh you already run.** Declare `tls.between_processes: mesh` for the first start of the upgraded processes. The
  directory clients then accept the plaintext endpoints. The [mesh conditions](#mesh-mode) apply.

A grpc-hub on a UDS or a named pipe works in a FIPS build only under `mesh`: grpc-hub serves TLS only on a TCP
listener, and the directory clients refuse plaintext in the other modes. (ToolKit itself has no client for named
pipes.) For a single-host installation, move the hub to a TCP listener on loopback with TLS.

Kubernetes DNS clients of the cluster gear have the same default, see "Cluster endpoint" in the
[rollout order](#rollout-order).

## Secure installation profile

`tls.secure_profile: true` makes each process check at start-up, and again for each discovered endpoint, that its
inter-process traffic is protected. The charts render the key from `tls.secureProfile`, which needs
`tls.betweenProcesses: native` or `mesh`. With the default `false` they render nothing, and the runtime default is also
`false`.

| Mode | What the process accepts with the secure profile |
|---|---|
| `none` | Only inter-process listeners on a loopback IP literal, a UDS or a named pipe, and only endpoints on a loopback IP literal or a UDS: a single-host installation outside these charts. The charts refuse this combination. |
| `native` | mTLS on every non-local hop: each non-local inter-process listener has `client_auth: required`, and the default client bundle has a certificate, a key and a CA. |
| `mesh` | The mode checks only. You must enforce the [mesh conditions](#mesh-mode) and block the [internal routes](#mesh-mode) at the ingress or in the mesh policy. |

`client_auth: optional` is refused in every mode, even on loopback. So are `auth_disabled: true` and
`require_auth_by_default: false` in `gears.api-gateway.config`, in every process that runs api-gateway: a route without
an operation specification, such as OAGW's proxy, stays on the edge, and this default is its only bearer check. The
charts do not check these two keys, so a wrong value stops the process at start-up.

Flight Control serves its internal routes only on the internal listener. Under `native` that listener is mandatory, also
without the secure profile and also when the edge is bound to loopback. Under `mesh` the charts render none, and the
edge serves the internal routes. Under `none`, outside the charts, the edge may serve them only on loopback.

The charts check the other rules on the final config, after `tls.config` and `config.data` overrides, so an override
cannot weaken them. Each of these is a render error:

- `tls.secureProfile` with `tls.betweenProcesses: none`;
- `tls.secureProfile` with `tls.clientAuth: optional`, or with `native` and a `tls.clientAuth` other than `required`;
- a rendered listener whose `client_auth` breaks the rule of the mode;
- a `secure_profile` or `between_processes` in `tls.config.tls` or `config.data.tls` that differs from
  `tls.secureProfile` or `tls.betweenProcesses`. Set the chart values instead;
- on Flight Control, `internal_routes_on_edge: true` together with the internal listener.

Two more render errors do not depend on the secure profile, because the process would stop at start-up:

- `tls.betweenProcesses: native` on Flight Control without the internal listener (`internal_bind_addr`), whatever the
  address of the edge;
- in any mode, a `gears.grpc-hub.config.tls` block while grpc-hub's `listen_addr` is a UDS (`uds://`), a named pipe
  (`pipe://`, `npipe://`) or `none`: grpc-hub serves TLS on TCP only. The Flight Control chart renders the block itself
  while the listeners serve TLS, so set `tls.listenerConfig.gears.grpc-hub.config.tls: null` with such an address.

The secure profile with `none` allows local channels only. In Kubernetes a pod could then neither reach Flight Control
nor answer the kubelet's probes, so no chart renders it. Use it for a single-host installation (Profile 2) that you
configure without these charts, with every inter-process listener on loopback, a UDS or a named pipe.

The ToolKit transport check is not a full production
profile on its own: #6292 also requires a real IdP and platform authentication.

## Checks

```sh
helm lint <chart>
helm template demo <chart> --set tls.enabled=true --set tls.secretName=gears-tls     # existing Secret
helm template demo <chart> --set tls.enabled=true --set tls.betweenProcesses=native \
  --set directoryEndpoint=https://flight-control:50051 \
  --set tls.certManager.enabled=true --set tls.certManager.issuerRef.name=gears-ca  # cert-manager, native
helm template demo <chart> --set tls.enabled=true --set tls.secretName=gears-tls \
  --set tls.betweenProcesses=native --set tls.secureProfile=true \
  --set directoryEndpoint=https://flight-control:50051                              # secure profile
```

The `flight-control`, `hello`, `api-contracts` and `api-contracts-consumer` charts validate their `tls` values with a
`values.schema.json`, so a misspelt key, an unknown mode or a `secureProfile` that is not a boolean is an error instead
of a silent plaintext install. The `cluster` and `event-broker` charts have no such schema yet. Look for `https` in
`advertise_uri`, a `probe` port with the probes on it, the Secret mount, the SANs of the `Certificate`, and
`secure_profile: true` when the profile is on. With the default values the render is byte-identical to a chart that
has no `tls` block. CI renders the modes, the secure profile, conflicting and unused overrides, port collisions,
certificate names and the umbrella form with
`tools/scripts/helm-tls-render-tests.sh`.
