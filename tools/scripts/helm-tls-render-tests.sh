#!/usr/bin/env bash
# Render regression cases for the `tls` values of the four charts built on toolkit-common and the umbrella
# (ADR-0013, #6524): modes and the secure profile, conflicting and unused overrides, probe and listener ports,
# and the names and addresses of the certificate.
#
# Usage, from the repository root after tools/scripts/update-helm-deps.sh:
#   bash tools/scripts/helm-tls-render-tests.sh
#
# A literal `{{ ... }}` value goes through --set-json: --set and --set-string read a value that starts with `{`
# as a list, so the template would never reach the chart.
set -uo pipefail

fc=apps/cf-gears-flight-control/deploy/helm/flight-control
oop_charts=(
  examples/toolkit/hello/deploy/helm/hello
  examples/toolkit/api-contracts/deploy/helm/api-contracts
  examples/toolkit/api-contracts/deploy/helm/api-contracts-consumer
)
umbrella=deploy/helm/toolkit-platform

secret=(--set tls.enabled=true --set tls.secretName=gears-tls)
certmanager=(--set tls.enabled=true --set tls.certManager.enabled=true --set tls.certManager.issuerRef.name=gears-ca)
native=("${secret[@]}" --set tls.betweenProcesses=native --set directoryEndpoint=https://flight-control:50051)
mesh=(--set tls.betweenProcesses=mesh)
secure=(--set tls.secureProfile=true)
oop_loopback=(--set config.data.oop_http.listen_addr=127.0.0.1:9000)
fc_loopback=(
  --set config.data.gears.api-gateway.config.bind_addr=127.0.0.1:8087
  --set config.data.gears.grpc-hub.config.listen_addr=127.0.0.1:50051
)

needs_mode='tls.secureProfile needs tls.betweenProcesses: native or mesh'

failures=0
out=""

error() {
  echo "::error::$*"
  failures=$((failures + 1))
}

# ok <chart> <label> [helm args...]: the render succeeds; the manifests are left in $out.
ok() {
  local chart=$1 label=$2
  shift 2
  if ! out=$(helm template demo "$chart" "$@" 2>&1); then
    error "$chart: $label: the render failed: $out"
    out=""
  fi
}

# refused <chart> <label> <pattern> [helm args...]: the render fails with an error matching <pattern> (ERE).
refused() {
  local chart=$1 label=$2 pattern=$3 err
  shift 3
  if err=$(helm template demo "$chart" "$@" 2>&1); then
    error "$chart: $label: rendered, expected an error matching '$pattern'"
  elif ! grep -qE -- "$pattern" <<<"$err"; then
    error "$chart: $label: the error does not match '$pattern': $err"
  fi
}

# has / lacks <chart> <label> <pattern>: $out of the last `ok` matches / does not match <pattern> (ERE).
has() {
  grep -qE -- "$3" <<<"$out" || error "$1: $2: '$3' is missing from the render"
}
lacks() {
  if grep -qE -- "$3" <<<"$out"; then
    error "$1: $2: '$3' must not be rendered"
  fi
}

for chart in "$fc" "${oop_charts[@]}"; do
  # Default output compatibility: the defaults render exactly like the chart without its `tls` block,
  # and an explicit `secureProfile: false` changes nothing. `--set <key>=null` is used only on keys the
  # chart's values.yaml defines: Helm then deletes the key while coalescing ("Deleting a default key").
  # A null on a key without a default may survive as a null and reach mergeOverwrite, which differs
  # between Helm versions, so the cases below never rely on it.
  base=$(helm template demo "$chart" 2>&1) || error "$chart: the default render failed: $base"
  ok "$chart" "no tls block" --set tls=null
  [[ "$out" == "$base" ]] || error "$chart: the default render differs from the render without the tls block"
  ok "$chart" "secureProfile false" --set tls.secureProfile=false
  [[ "$out" == "$base" ]] || error "$chart: tls.secureProfile=false changes the default render"
  out=$base
  lacks "$chart" "defaults" 'secure_profile|between_processes'
  refused "$chart" "secureProfile as a string" 'secureProfile' --set-string tls.secureProfile=true

  # tls.secure_profile is rendered in every mode, and only when the profile is on.
  ok "$chart" "mesh + secure profile" "${mesh[@]}" "${secure[@]}"
  has "$chart" "mesh + secure profile" 'between_processes: mesh'
  has "$chart" "mesh + secure profile" 'secure_profile: true'
  ok "$chart" "mesh" "${mesh[@]}"
  has "$chart" "mesh" 'between_processes: mesh'
  lacks "$chart" "mesh" 'secure_profile'
  # The mode is the whole declaration: the mesh has no name, and a leftover one is an unknown value.
  lacks "$chart" "mesh" '^ +mesh:'
  refused "$chart" "mesh with a name" "additional properties 'mesh' not allowed" "${mesh[@]}" --set tls.mesh=istio
  ok "$chart" "native + secure profile" "${native[@]}" "${secure[@]}"
  has "$chart" "native + secure profile" 'between_processes: native'
  has "$chart" "native + secure profile" 'secure_profile: true'
  has "$chart" "native + secure profile" "client_auth: '?required'?"
  lacks "$chart" "native + secure profile" "client_auth: '?(none|optional)"
  ok "$chart" "native" "${native[@]}"
  lacks "$chart" "native" 'secure_profile'
  ok "$chart" "native + secure profile, matching tls.config" "${native[@]}" "${secure[@]}" \
    --set tls.config.tls.secure_profile=true
  has "$chart" "native + secure profile, matching tls.config" 'secure_profile: true'

  # Strict client auth under the secure profile.
  refused "$chart" "secure profile + clientAuth optional" 'refuses tls.clientAuth: optional' \
    "${native[@]}" "${secure[@]}" --set tls.clientAuth=optional
  refused "$chart" "native + secure profile + clientAuth none" 'needs tls.clientAuth: required' \
    "${native[@]}" "${secure[@]}" --set tls.clientAuth=none
  # Under `none` the profile allows local channels only, so no pod could start or become ready.
  refused "$chart" "secure profile under none" "$needs_mode" "${secure[@]}"
  refused "$chart" "secure profile under none with native TLS on" "$needs_mode" "${secret[@]}" "${secure[@]}"
  refused "$chart" "secure profile under none on loopback" "$needs_mode" "${secure[@]}" \
    "${oop_loopback[@]}" "${fc_loopback[@]}"

  # Overrides that contradict tls.betweenProcesses or tls.secureProfile.
  refused "$chart" "tls.config secure_profile without the profile" 'conflicts with tls.secureProfile' \
    "${native[@]}" --set tls.config.tls.secure_profile=true
  refused "$chart" "tls.config between_processes off the mode" 'conflicts with tls.betweenProcesses' \
    "${secret[@]}" --set tls.config.tls.between_processes=native
  refused "$chart" "config.data secure_profile without the profile" 'config.data.tls.secure_profile' \
    "${secret[@]}" --set config.data.tls.secure_profile=true

  # The effective mode and profile after every merge and `tpl`: an explicit `false` without the
  # profile and a template resolving to the declared mode are compatible; a string where the runtime
  # reads a boolean, or a template resolving to another mode, is refused on the final config.
  ok "$chart" "native, explicit secure_profile false" "${native[@]}" --set tls.config.tls.secure_profile=false
  has "$chart" "native, explicit secure_profile false" 'secure_profile: false'
  ok "$chart" "native, between_processes as a matching template" "${native[@]}" \
    --set-json 'tls.config.tls.between_processes="{{ .Values.tls.betweenProcesses }}"'
  # Quoted: `toYaml` quotes the template string, so this is the override's value and not the chart's own.
  has "$chart" "native, between_processes as a matching template" "between_processes: 'native'"
  refused "$chart" "native, between_processes template resolving to mesh" 'rendered tls.between_processes: mesh' \
    "${native[@]}" --set-json 'tls.config.tls.between_processes="{{ \"mesh\" }}"'
  refused "$chart" "native + secure profile, secure_profile as a string" \
    'rendered tls.secure_profile: true \(string\)' \
    "${native[@]}" "${secure[@]}" --set-string tls.config.tls.secure_profile=true
  refused "$chart" "native + secure profile, secure_profile template rendering a string" \
    'rendered tls.secure_profile: true \(string\)' \
    "${native[@]}" "${secure[@]}" --set-json 'tls.config.tls.secure_profile="{{ .Values.tls.secureProfile }}"'
  # A value `tpl` turns into invalid YAML is a render error, not a ConfigMap the runtime cannot read.
  refused "$chart" "config.data that tpl breaks" 'does not parse as a YAML map' \
    "${mesh[@]}" --set-json 'config.data.broken="{{ printf \"%c\" 39 }}x"'

  # tls.config is merged whenever tls.enabled is true, also in rollout step 1, and refused where it is unused.
  ok "$chart" "listeners off, tls.config merged" "${secret[@]}" --set tls.listeners=false --set tls.probePort=0 \
    --set tls.config.tls.bundles.internal.ca=/etc/gears/trust/ca.crt
  has "$chart" "listeners off, tls.config merged" 'ca: /etc/gears/trust/ca\.crt'
  lacks "$chart" "listeners off, tls.config merged" 'https://|client_auth|advertise_addr|name: probe'
  refused "$chart" "mesh + tls.config" 'tls.config is merged only with tls.enabled: true' "${mesh[@]}" \
    --set tls.config.tls.client.bundle=internal
  # Switching TLS off is a rollback that must render with the overrides still in place: they are left out.
  ok "$chart" "TLS off, tls.config left out" --set tls.config.tls.client.bundle=internal
  [[ "$out" == "$base" ]] || error "$chart: tls.config changes the render although tls.enabled is false"

  # cert-manager writes fixed Secret keys, so other names in tls.secretKeys need a Secret of the operator's own.
  ok "$chart" "cert-manager, default Secret keys" "${certmanager[@]}"
  has "$chart" "cert-manager, default Secret keys" 'private_key: /etc/gears/tls/tls\.key'
  ok "$chart" "cert-manager, default Secret keys spelled out" "${certmanager[@]}" \
    --set-string 'tls.secretKeys.certificate=tls.crt,tls.secretKeys.privateKey=tls.key,tls.secretKeys.ca=ca.crt'
  for key in certificate privateKey ca; do
    refused "$chart" "cert-manager, custom Secret key for $key" \
      "tls\.secretKeys\.$key: identity\.pem cannot be used with tls\.certManager\.enabled" \
      "${certmanager[@]}" --set-string "tls.secretKeys.$key=identity.pem"
  done
  ok "$chart" "existing Secret, custom Secret key" "${secret[@]}" --set-string 'tls.secretKeys.privateKey=identity.pem'
  has "$chart" "existing Secret, custom Secret key" 'private_key: /etc/gears/tls/identity\.pem'
done

for chart in "${oop_charts[@]}"; do
  # oop_http binds a TCP socket address only: an IPC URI, another scheme or an address that is not an IP
  # literal is not local. Mesh permits a `tls` block on a local listener only.
  for addr in 127.0.0.1:9000 '[::1]:9000'; do
    ok "$chart" "mesh, oop_http with TLS on $addr" "${mesh[@]}" --set config.data.oop_http.tls.bundle=local \
      --set "config.data.oop_http.listen_addr=$addr"
  done
  for addr in uds:///run/gears/oop.sock http://127.0.0.1:9000 127.256.0.1:9000 localhost:9000; do
    refused "$chart" "mesh, oop_http with TLS on $addr" 'oop_http.tls: must not be set under' \
      "${mesh[@]}" --set config.data.oop_http.tls.bundle=local --set "config.data.oop_http.listen_addr=$addr"
  done
  refused "$chart" "listeners off, listener TLS in tls.config" 'oop_http.tls is set although tls.listeners: false' \
    "${secret[@]}" --set tls.listeners=false --set tls.config.oop_http.tls.bundle=gear-facing
  refused "$chart" "secure profile, client_auth optional in tls.config on loopback" \
    'oop_http.tls.client_auth: optional is refused' \
    "${native[@]}" "${secure[@]}" "${oop_loopback[@]}" --set tls.config.oop_http.tls.client_auth=optional
  refused "$chart" "native + secure profile, client_auth weakened in tls.config" \
    'oop_http.tls.client_auth: none' \
    "${native[@]}" "${secure[@]}" --set tls.config.oop_http.tls.client_auth=none

  # A config shared between processes can hold api-gateway's section. Only a chart that runs api-gateway needs its
  # internal listener.
  ok "$chart" "native, api-gateway section in a worker's config" "${native[@]}" \
    --set config.data.gears.api-gateway.config.bind_addr=0.0.0.0:8080
  ok "$chart" "native + secure profile, api-gateway section in a worker's config" "${native[@]}" "${secure[@]}" \
    --set config.data.gears.api-gateway.config.bind_addr=0.0.0.0:8080

  # Probe ports of a TLS oop_http gear.
  ok "$chart" "custom probe port" "${secret[@]}" --set tls.probePort=9090
  has "$chart" "custom probe port" "probe_bind_addr: '?0\.0\.0\.0:9090"
  has "$chart" "custom probe port" 'containerPort: 9090'
  has "$chart" "custom probe port" 'port: probe'
  ok "$chart" "probe_bind_addr override equal to the chart" "${secret[@]}" \
    --set tls.config.oop_http.probe_bind_addr=0.0.0.0:8081
  ok "$chart" "listeners off keep probes on the main port" "${secret[@]}" --set tls.listeners=false \
    --set tls.probePort=0
  lacks "$chart" "listeners off keep probes on the main port" 'name: probe'
  refused "$chart" "TLS without a probe port" 'tls.probePort is required' "${secret[@]}" --set tls.probePort=0
  refused "$chart" "probe port out of range" 'probePort' "${secret[@]}" --set tls.probePort=70000
  refused "$chart" "probe port on the service port" 'collides with service.port' "${secret[@]}" \
    --set service.port=8081
  refused "$chart" "probe port on the gRPC port" 'collides with grpc.port' "${secret[@]}" \
    --set grpc.enabled=true --set grpc.port=8081
  refused "$chart" "probe port on an overridden listen_addr" 'collides with oop_http.listen_addr' \
    "${secret[@]}" --set config.data.oop_http.listen_addr=0.0.0.0:8081
  refused "$chart" "probe_bind_addr override off tls.probePort" 'conflicts with tls.probePort' \
    "${secret[@]}" --set tls.config.oop_http.probe_bind_addr=0.0.0.0:9999
  refused "$chart" "loopback probe_bind_addr" 'is loopback' "${secret[@]}" \
    --set tls.config.oop_http.probe_bind_addr=127.0.0.1:8081
done

# Flight Control: probes stay on the edge, the internal listener has its own port, and the secure
# profile keeps the internal routes off the edge.
refused "$fc" "probe port" 'no oop_http listener' --set tls.probePort=8081
refused "$fc" "internal port on the edge port" 'tls.internalListener.port 8087 collides with service.port' \
  "${secret[@]}" --set tls.internalListener.port=8087
refused "$fc" "internal port on the gRPC port" 'collides with grpc.port' "${secret[@]}" \
  --set tls.internalListener.port=50051
ok "$fc" "native + secure profile" "${native[@]}" "${secure[@]}"
has "$fc" "native + secure profile" 'internal_routes_on_edge: false'
has "$fc" "native + secure profile" 'port: http$'
lacks "$fc" "native + secure profile" 'name: probe'
ok "$fc" "native" "${native[@]}"
has "$fc" "native" 'internal_routes_on_edge: true'
refused "$fc" "secure profile + internal_routes_on_edge override" 'internal_routes_on_edge: true conflicts' \
  "${native[@]}" "${secure[@]}" --set tls.config.gears.api-gateway.config.internal_routes_on_edge=true
refused "$fc" "native + secure profile, grpc-hub client_auth weakened" \
  'gears.grpc-hub.config.tls.client_auth: none' \
  "${native[@]}" "${secure[@]}" --set tls.config.gears.grpc-hub.config.tls.client_auth=none
refused "$fc" "native without grpc-hub TLS" 'gears.grpc-hub.config.tls: tls.betweenProcesses: native needs TLS' \
  "${native[@]}" --set tls.listenerConfig.gears.grpc-hub.config.tls=null
# api-gateway refuses to start under native without its internal listener, whatever the profile and the edge
# address are. Each case names that rule, not another one it may break too.
no_internal='internal_bind_addr is not set: tls.betweenProcesses: native needs'
for profile in "" secure; do
  args=("${native[@]}")
  [ -z "$profile" ] || args+=("${secure[@]}")
  refused "$fc" "native, routable edge without the internal listener (${profile:-no} profile)" "$no_internal" \
    "${args[@]}" --set tls.internalListener=null
  refused "$fc" "native, edge on a UDS URI without the internal listener (${profile:-no} profile)" "$no_internal" \
    "${args[@]}" --set tls.internalListener=null \
    --set config.data.gears.api-gateway.config.bind_addr=uds:///run/gears/edge.sock
  refused "$fc" "native, loopback edge without the internal listener (${profile:-no} profile)" "$no_internal" \
    "${args[@]}" --set tls.internalListener=null "${fc_loopback[@]}"
  refused "$fc" "native, no api-gateway section and no internal listener (${profile:-no} profile)" "$no_internal" \
    "${args[@]}" --set tls.internalListener=null --set config.data.gears.api-gateway=null \
    --set tls.listenerConfig.gears.api-gateway=null
  refused "$fc" "native, internal_bind_addr removed in tls.config (${profile:-no} profile)" "$no_internal" \
    "${args[@]}" --set tls.config.gears.api-gateway.config.internal_bind_addr=
done

# grpc-hub also takes a UDS, a named pipe or `none`. It serves TLS on TCP only, so a `tls` block on one of these
# stops the binary in every mode; without the block the render passes. `unix://` is a client scheme, not a
# grpc-hub listener. (`--set` treats a backslash as an escape, so the pipe name here has none.)
hub=config.data.gears.grpc-hub.config
hub_on_ipc='gears.grpc-hub.config.tls: must not be set for a listener at'
for addr in uds:///run/gears/hub.sock pipe://gears-hub npipe://gears-hub none; do
  refused "$fc" "none, grpc-hub with a tls block on $addr" "$hub_on_ipc" \
    --set $hub.tls.bundle=local --set-string "$hub.listen_addr=$addr"
  refused "$fc" "none with native TLS on, grpc-hub on $addr" "$hub_on_ipc" "${secret[@]}" --set-string "$hub.listen_addr=$addr"
  refused "$fc" "native, grpc-hub with the chart's tls block on $addr" "$hub_on_ipc" "${native[@]}" \
    --set-string "$hub.listen_addr=$addr"
  refused "$fc" "mesh, grpc-hub with a tls block on $addr" "$hub_on_ipc" "${mesh[@]}" --set $hub.tls.bundle=local \
    --set-string "$hub.listen_addr=$addr"
  ok "$fc" "native, grpc-hub without a tls block on $addr" "${native[@]}" --set-string "$hub.listen_addr=$addr" \
    --set tls.listenerConfig.gears.grpc-hub.config.tls=null
  ok "$fc" "mesh, grpc-hub without a tls block on $addr" "${mesh[@]}" --set-string "$hub.listen_addr=$addr"
done
refused "$fc" "mesh, grpc-hub with a tls block on unix://" 'gears.grpc-hub.config.tls: must not be set under' \
  "${mesh[@]}" --set config.data.gears.grpc-hub.config.tls.bundle=local \
  --set config.data.gears.grpc-hub.config.listen_addr=unix:///run/gears/hub.sock

# Rollout: step 1 leaves every Flight Control listener plaintext; the hub can switch after the REST listener.
ok "$fc" "listeners off" "${secret[@]}" --set tls.listeners=false
has "$fc" "listeners off" 'directory_endpoint: "?http://127\.0\.0\.1:50051'
lacks "$fc" "listeners off" 'https://|internal_bind_addr|advertise_addr|client_auth'
refused "$fc" "listeners off, hub TLS in tls.config" 'gears.grpc-hub.config.tls is set although tls.listeners: false' \
  "${secret[@]}" --set tls.listeners=false --set tls.config.gears.grpc-hub.config.tls.bundle=internal
# api-gateway refuses these keys at start-up without internal_bind_addr, which listeners: false leaves out.
gateway=tls.config.gears.api-gateway.config
for key in internal_routes_on_edge=false internal_tls.bundle=internal \
  internal_advertise_uri=https://fc-internal:8443 internal_allow_loopback_advertise=true; do
  refused "$fc" "listeners off, $key" "${key%%[.=]*}.* needs internal_bind_addr" \
    "${secret[@]}" --set tls.listeners=false --set "$gateway.$key"
done
refused "$fc" "no internal listener, internal_routes_on_edge false" 'internal_routes_on_edge: false needs' \
  "${secret[@]}" --set tls.internalListener.enabled=false --set "$gateway.internal_routes_on_edge=false"
ok "$fc" "listeners off, internal_routes_on_edge true" "${secret[@]}" --set tls.listeners=false \
  --set "$gateway.internal_routes_on_edge=true"
ok "$fc" "internal_routes_on_edge false with the internal listener" "${secret[@]}" \
  --set "$gateway.internal_routes_on_edge=false"
has "$fc" "internal_routes_on_edge false with the internal listener" 'internal_routes_on_edge: false'
ok "$fc" "hub later" "${secret[@]}" --set tls.listenerConfig.gears.grpc-hub.config.tls=null \
  --set tls.listenerConfig.gears.grpc-hub.config.advertise_addr=null \
  --set tls.listenerConfig.gears.api-gateway.config.gateway_proxy.directory_endpoint=null
has "$fc" "hub later" 'internal_bind_addr: 0\.0\.0\.0:8443'
has "$fc" "hub later" 'directory_endpoint: "?http://127\.0\.0\.1:50051'
lacks "$fc" "hub later" 'advertise_addr'

# tls.config wins over the chart's listener config.
ok "$fc" "tls.config over listenerConfig" "${secret[@]}" \
  --set tls.config.gears.grpc-hub.config.advertise_addr=hub.example.test:50051
has "$fc" "tls.config over listenerConfig" 'advertise_addr: hub\.example\.test:50051'

# The internal listener stays where the container port, the Service and the advertised URI point.
refused "$fc" "internal_bind_addr override off the internal port" 'is not on tls.internalListener.port 8443' \
  "${secret[@]}" --set tls.config.gears.api-gateway.config.internal_bind_addr=0.0.0.0:9443
ok "$fc" "internal_bind_addr override on the internal port" "${secret[@]}" \
  --set 'tls.config.gears.api-gateway.config.internal_bind_addr=[::]:8443'
ok "$fc" "custom internal port" "${secret[@]}" --set tls.internalListener.port=9443
has "$fc" "custom internal port" 'internal_bind_addr: 0\.0\.0\.0:9443'
has "$fc" "custom internal port" 'internal_advertise_uri: https://demo-flight-control-internal:9443'

# The reverse proxy's loopback address is a SAN of the Certificate the chart creates.
ok "$fc" "cert-manager, loopback SAN" "${certmanager[@]}"
has "$fc" "cert-manager, loopback SAN" '^    - 127\.0\.0\.1$'
refused "$fc" "cert-manager without the loopback SAN" 'has no IP SAN 127\.0\.0\.1' "${certmanager[@]}" \
  --set tls.loopbackIpSan=false
ok "$fc" "cert-manager, loopback SAN from tls.ipAddresses" "${certmanager[@]}" --set tls.loopbackIpSan=false \
  --set 'tls.ipAddresses={127.0.0.1}'
refused "$fc" "cert-manager, proxy on the IPv6 loopback" 'has no IP SAN ::1' "${certmanager[@]}" \
  --set 'tls.config.gears.api-gateway.config.gateway_proxy.directory_endpoint=https://[::1]:50051'

# The internal Service name fits the 63 characters of a DNS label, and the SANs and the advertised URI follow it.
long=(--set "fullnameOverride=platform-production-eu-central-1-tenant-a01-flight-control-edge")
internal=platform-production-eu-central-1-tenant-a01-flight-con-internal
ok "$fc" "long release name" "${certmanager[@]}" "${long[@]}"
has "$fc" "long release name" "^  name: $internal\$"
has "$fc" "long release name" "^    - $internal\.default\.svc\.cluster\.local\$"
has "$fc" "long release name" "internal_advertise_uri: https://$internal:8443"
lacks "$fc" "long release name" '[a-z0-9-]{55,}-internal'

# The effective mode and profile include tls.internalListener.config, which tls.validate does not see.
refused "$fc" "internalListener.config secure_profile without the profile" \
  'rendered tls.secure_profile: true \(bool\)' \
  "${native[@]}" --set tls.internalListener.config.tls.secure_profile=true
refused "$fc" "native + secure profile, internalListener.config secure_profile false" \
  'rendered tls.secure_profile: false \(bool\)' \
  "${native[@]}" "${secure[@]}" --set tls.internalListener.config.tls.secure_profile=false
refused "$fc" "internalListener.config between_processes off the mode" \
  'rendered tls.between_processes: none \(string\)' \
  "${native[@]}" --set tls.internalListener.config.tls.between_processes=none

# The umbrella: `tls` works under a subchart's key; at the top level it reaches no chart, so it is refused.
ok "$umbrella" "tls per subchart" --set hello.enabled=true \
  --set flight-control.tls.enabled=true --set flight-control.tls.secretName=fc-tls \
  --set flight-control.tls.betweenProcesses=native \
  --set hello.tls.enabled=true --set hello.tls.secretName=hello-tls --set hello.tls.betweenProcesses=native \
  --set hello.directoryEndpoint=https://flight-control:50051
has "$umbrella" "tls per subchart" 'between_processes: native'
has "$umbrella" "tls per subchart" 'internal_advertise_uri: https://flight-control-internal:8443'
has "$umbrella" "tls per subchart" 'advertise_uri: .?https://hello:9091'
refused "$umbrella" "tls at the top level" 'tls at the top level of toolkit-platform reaches no subchart' \
  "${native[@]}"

if ((failures > 0)); then
  echo "$failures TLS render case(s) failed"
  exit 1
fi
echo "All TLS render cases passed"
