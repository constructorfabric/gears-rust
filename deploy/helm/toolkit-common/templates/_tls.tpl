{{/*
Optional TLS between processes (ADR-0013). Everything here is inert unless the chart's values
turn it on, and a chart without a `tls` key renders as before.

Values (each chart carries the full set; see its values.yaml):
  tls.enabled            native TLS. Mounts a Secret, renders `tls.bundles` and `tls.client`.
  tls.listeners          true (default): the listeners serve TLS too. false: bundle and client only
                         (rollout step 1: clients present a certificate, listeners stay plaintext).
  tls.betweenProcesses   none | native | mesh. `native` needs `tls.enabled`; `mesh` forbids it.
  tls.secureProfile      renders `tls.secure_profile: true`; false renders nothing. Needs native or mesh: under
                         `none` the runtime profile allows local channels only, which pods cannot use. Refuses
                         `optional` client auth, needs `required` under native, removes Flight Control's internal
                         routes from the edge, and holds the rendered listeners to the runtime rule.
  tls.clientAuth         client_auth of the listeners: none | optional | required.
  tls.reloadInterval     bundle reload interval (default 30s).
  tls.secretName         an existing Secret (tls.crt, tls.key, ca.crt by default); or
  tls.certManager.*      a cert-manager Certificate that creates it.
  tls.probePort          plaintext probe listener port of an oop_http gear. Required (1-65535, distinct from the
                         service, gRPC and internal ports) while oop_http serves TLS. Must stay 0 in charts without
                         oop_http: Flight Control keeps its kubelet probes on the edge listener.
  tls.internalListener   {enabled, port, config}: Flight Control's internal listener (container port, Service,
                         and `config`, merged only while the listener is enabled).
  tls.loopbackIpSan      Flight Control: add the IP SAN 127.0.0.1, so the reverse proxy reaches its own grpc-hub
                         at https://127.0.0.1 (pod-local, never another replica's directory).
                         With cert-manager the render fails when the proxy's loopback address is not a SAN.
  tls.listenerConfig     Flight Control: the chart's own listener-side config (grpc-hub TLS, the proxy's https
                         endpoint), merged only while the listeners serve TLS.
  tls.config             the operator's config, merged whenever `tls.enabled` is true (also with `listeners: false`),
                         last: over the rendered config, `internalListener.config` and `listenerConfig`, so an
                         override always wins. A render error under `mesh`, where it would not be used. Without
                         `tls.enabled` under `none` it is left out without an error, so that a rollback which only
                         switches TLS off still renders.
*/}}

{{/* The fixed mount path of the TLS Secret. */}}
{{- define "toolkit-common.tls.mountPath" -}}
/etc/gears/tls
{{- end -}}

{{/* "true" when the secure installation profile is on (`tls.secureProfile: true`); empty otherwise. */}}
{{- define "toolkit-common.tls.secureProfile" -}}
{{- $tls := .Values.tls | default dict -}}
{{- if eq (toString (get $tls "secureProfile")) "true" -}}true{{- end -}}
{{- end -}}

{{/*
"true" when a grpc-hub `listen_addr` binds no TCP port: a Unix socket `uds://<path>`, a named pipe `pipe://<name>` or
`npipe://<name>`, or `none` (no listener). grpc-hub serves TLS on TCP only and refuses a `tls` block on such an address
at start-up. Takes the address.
*/}}
{{- define "toolkit-common.tls.ipcAddr" -}}
{{- $addr := toString . -}}
{{- if or (regexMatch "^(uds|pipe|npipe)://." $addr) (eq (lower $addr) "none") -}}true{{- end -}}
{{- end -}}

{{/*
Fails when the final config (a map) gives grpc-hub a `tls` block on an address of toolkit-common.tls.ipcAddr. The mode
and `tls.enabled` do not matter: grpc-hub refuses the pair in each. Prints nothing.
*/}}
{{- define "toolkit-common.tls.checkHub" -}}
{{- $hub := ((get (.gears | default dict) "grpc-hub") | default dict).config | default dict -}}
{{- if and $hub.tls (include "toolkit-common.tls.ipcAddr" ($hub.listen_addr | default "")) -}}
{{- fail (printf "gears.grpc-hub.config.tls: must not be set for a listener at %v: grpc-hub serves TLS on TCP only and would stop at start-up. Remove the block (set it to null where the chart renders it), or listen on a TCP address" $hub.listen_addr) -}}
{{- end -}}
{{- end -}}

{{/*
"true" when a listener address is local in the sense of ADR-0013, read as the listener's runtime parses it. Takes
(dict "addr" <address> "ipc" <bool>):

- Every listener: a loopback IP literal with a port, `127.x.y.z:port` or `[::1]:port` (a TCP socket address).
- With "ipc" (grpc-hub's `listen_addr` only): also an address of toolkit-common.tls.ipcAddr. grpc-hub refuses the IPC
  form its platform lacks at start-up.

Anything else is not local: a host name (`localhost` included), any other scheme, an IPC URI on a TCP-only listener
(oop_http, api-gateway), or an address the runtime cannot parse.
*/}}
{{- define "toolkit-common.tls.localAddr" -}}
{{- $addr := toString .addr -}}
{{- $octet := "(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])" -}}
{{- $loopback := printf "^(127\\.%s\\.%s\\.%s|\\[::1\\]):[0-9]{1,5}$" $octet $octet $octet -}}
{{- if regexMatch $loopback $addr -}}
true
{{- else if and .ipc (include "toolkit-common.tls.ipcAddr" $addr) -}}
true
{{- end -}}
{{- end -}}

{{/* "true" when a value is a string `tpl` still renders (it contains `{{`); empty otherwise. */}}
{{- define "toolkit-common.tls.isTpl" -}}
{{- if and (kindIs "string" .) (contains "{{" (toString .)) -}}true{{- end -}}
{{- end -}}

{{/*
Value-level checks that need no rendered config: the secure profile's client auth, overrides of the mode or the
profile that contradict the chart values, and the probe and internal listener ports. Prints nothing.
*/}}
{{- define "toolkit-common.tls.validate" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $mode := $tls.betweenProcesses | default "none" -}}
{{- $secure := include "toolkit-common.tls.secureProfile" . -}}
{{- $secureText := ternary "true" "false" (eq $secure "true") -}}
{{- $serve := and $tls.enabled (ne (toString (get $tls "listeners")) "false") -}}
{{- $clientAuth := $tls.clientAuth | default "required" -}}
{{- if and $secure (eq $mode "none") -}}
{{- fail "tls.secureProfile needs tls.betweenProcesses: native or mesh. With none the secure profile allows only loopback, UDS and named pipe channels: a single-host install outside Kubernetes. A pod could not reach another pod, and the kubelet could not probe it" -}}
{{- end -}}
{{- if and (eq $mode "mesh") $tls.config -}}
{{- fail "tls.config is merged only with tls.enabled: true, and tls.betweenProcesses: mesh excludes it, so its values would be dropped: move them to config.data or remove them" -}}
{{- end -}}
{{- if and $secure $serve (eq $clientAuth "optional") -}}
{{- fail "tls.secureProfile refuses tls.clientAuth: optional, even on loopback: it is a rollout setting; use required" -}}
{{- end -}}
{{- if and $secure (eq $mode "native") (ne $clientAuth "required") -}}
{{- fail (printf "tls.secureProfile with tls.betweenProcesses: native needs tls.clientAuth: required (got %s): every non-local inter-process listener must require a client certificate" $clientAuth) -}}
{{- end -}}
{{- /*
The mode and the profile come from tls.betweenProcesses and tls.secureProfile only. These early checks name the
source of a conflicting raw override; a value `tpl` still renders, and the type, are judged on the final config by
toolkit-common.tls.checkRendered.
*/ -}}
{{- $override := ($tls.config | default dict).tls | default dict -}}
{{- if not (kindIs "map" $override) -}}{{- $override = dict -}}{{- end -}}
{{- if and (hasKey $override "secure_profile") (not (include "toolkit-common.tls.isTpl" $override.secure_profile)) (ne (toString $override.secure_profile) $secureText) -}}
{{- fail (printf "tls.config.tls.secure_profile: %v conflicts with tls.secureProfile: %s; set tls.secureProfile instead" $override.secure_profile $secureText) -}}
{{- end -}}
{{- if and (hasKey $override "between_processes") (not (include "toolkit-common.tls.isTpl" $override.between_processes)) (ne (toString $override.between_processes) $mode) -}}
{{- fail (printf "tls.config.tls.between_processes: %v conflicts with tls.betweenProcesses: %s; set tls.betweenProcesses instead" $override.between_processes $mode) -}}
{{- end -}}
{{- $data := (.Values.config | default dict).data | default dict -}}
{{- if or $tls.enabled (eq $mode "mesh") $secure -}}
{{- $runtime := $data.tls | default dict -}}
{{- if not (kindIs "map" $runtime) -}}{{- $runtime = dict -}}{{- end -}}
{{- if and (hasKey $runtime "secure_profile") (not (include "toolkit-common.tls.isTpl" $runtime.secure_profile)) (ne (toString $runtime.secure_profile) $secureText) -}}
{{- fail (printf "config.data.tls.secure_profile: %v conflicts with tls.secureProfile: %s; set tls.secureProfile instead" $runtime.secure_profile $secureText) -}}
{{- end -}}
{{- if and (hasKey $runtime "between_processes") (not (include "toolkit-common.tls.isTpl" $runtime.between_processes)) (ne (toString $runtime.between_processes) $mode) -}}
{{- fail (printf "config.data.tls.between_processes: %v conflicts with tls.betweenProcesses: %s; set tls.betweenProcesses instead" $runtime.between_processes $mode) -}}
{{- end -}}
{{- end -}}
{{- /* Ports: the probe listener of an oop_http gear, and Flight Control's internal listener. */ -}}
{{- $probe := int ($tls.probePort | default 0) -}}
{{- $servicePort := int ((.Values.service | default dict).port | default 0) -}}
{{- $grpc := .Values.grpc | default dict -}}
{{- $grpcPort := ternary (int ($grpc.port | default 0)) -1 (not (not $grpc.enabled)) -}}
{{- $internal := $tls.internalListener | default dict -}}
{{- $internalPort := ternary (int ($internal.port | default 0)) -1 (not (not (and $serve $internal.enabled))) -}}
{{- if $data.oop_http -}}
{{- if and $serve (le $probe 0) -}}
{{- fail "tls.probePort is required while oop_http serves TLS (tls.enabled with tls.listeners): kubelet httpGet probes speak plaintext without a client certificate and need the plaintext probe listener; set a free container port, for example 8081" -}}
{{- end -}}
{{- if gt $probe 65535 -}}
{{- fail (printf "tls.probePort %d is not a TCP port: use 1-65535" $probe) -}}
{{- end -}}
{{- if and $serve (gt $probe 0) -}}
{{- if eq $probe $servicePort -}}
{{- fail (printf "tls.probePort %d collides with service.port, the TLS listener of oop_http: choose another port" $probe) -}}
{{- end -}}
{{- if eq $probe $grpcPort -}}
{{- fail (printf "tls.probePort %d collides with grpc.port: choose another port" $probe) -}}
{{- end -}}
{{- if eq $probe $internalPort -}}
{{- fail (printf "tls.probePort %d collides with tls.internalListener.port: choose another port" $probe) -}}
{{- end -}}
{{- end -}}
{{- else if gt $probe 0 -}}
{{- fail (printf "tls.probePort %d: this chart has no oop_http listener. Flight Control keeps its kubelet probes on the edge listener; set tls.probePort: 0" $probe) -}}
{{- end -}}
{{- if gt $internalPort 0 -}}
{{- if eq $internalPort $servicePort -}}
{{- fail (printf "tls.internalListener.port %d collides with service.port, the edge listener: the internal listener needs its own port" $internalPort) -}}
{{- end -}}
{{- if eq $internalPort $grpcPort -}}
{{- fail (printf "tls.internalListener.port %d collides with grpc.port: the internal listener needs its own port" $internalPort) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* "true" when TLS, a mesh declaration or the secure profile changes the rendered config; empty otherwise. */}}
{{- define "toolkit-common.tls.active" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $mode := $tls.betweenProcesses | default "none" -}}
{{- if and $tls.enabled (eq $mode "mesh") -}}
{{- fail "tls.enabled and tls.betweenProcesses: mesh exclude each other: under a mesh the proxy encrypts and the processes serve plaintext (ADR-0013)" -}}
{{- end -}}
{{- if and (eq $mode "native") (not $tls.enabled) -}}
{{- fail "tls.betweenProcesses: native needs tls.enabled: true" -}}
{{- end -}}
{{- if and (eq $mode "native") (eq (toString (get $tls "listeners")) "false") -}}
{{- fail "tls.betweenProcesses: native needs tls.listeners: true: native refuses plaintext inter-process listeners" -}}
{{- end -}}
{{- if and (get ($tls.certManager | default dict) "enabled") (not $tls.enabled) -}}
{{- fail "tls.certManager.enabled needs tls.enabled: true: without it the chart renders no Certificate and mounts no Secret" -}}
{{- end -}}
{{- if and $tls.enabled (get ($tls.certManager | default dict) "enabled") $tls.secretName -}}
{{- fail "tls.certManager.enabled and tls.secretName exclude each other: the Certificate would write into your Secret. Use one or the other" -}}
{{- end -}}
{{- if and $tls.enabled (get ($tls.certManager | default dict) "enabled") -}}
{{- $keys := $tls.secretKeys | default dict -}}
{{- range $name, $written := dict "certificate" "tls.crt" "privateKey" "tls.key" "ca" "ca.crt" -}}
{{- $key := get $keys $name | default $written -}}
{{- if ne $key $written -}}
{{- fail (printf "tls.secretKeys.%s: %s cannot be used with tls.certManager.enabled: cert-manager always writes this Secret key as %s, so the process would not find its file. Remove the override, or use your own Secret with tls.secretName" $name $key $written) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if eq $mode "native" -}}
{{- $dir := .Values.directoryEndpoint | default "" -}}
{{- if and (hasPrefix "http://" $dir) (not (regexMatch "^http://(127\\.[0-9.]+|\\[::1\\])(:|/|$)" $dir)) -}}
{{- fail (printf "tls.betweenProcesses: native refuses the plaintext directoryEndpoint %q: set it to the https:// endpoint of Flight Control's grpc-hub" $dir) -}}
{{- end -}}
{{- if and (hasKey $tls "internalListener") (not ($tls.internalListener | default dict).enabled) -}}
{{- fail "tls.betweenProcesses: native needs tls.internalListener.enabled: true (Flight Control's internal listener)" -}}
{{- end -}}
{{- end -}}
{{- $_ := include "toolkit-common.tls.validate" . -}}
{{- if or $tls.enabled (eq $mode "mesh") (include "toolkit-common.tls.secureProfile" .) -}}true{{- end -}}
{{- end -}}

{{/* "true" when native TLS is on (certificate mounted, listeners serve TLS). */}}
{{- define "toolkit-common.tls.on" -}}
{{- $tls := .Values.tls | default dict -}}
{{- if and (include "toolkit-common.tls.active" .) $tls.enabled -}}true{{- end -}}
{{- end -}}

{{/* "true" when native TLS is on and the listeners serve it (tls.listeners is not false). */}}
{{- define "toolkit-common.tls.serve" -}}
{{- $tls := .Values.tls | default dict -}}
{{- if and (include "toolkit-common.tls.on" .) (ne (toString (get $tls "listeners")) "false") -}}true{{- end -}}
{{- end -}}

{{/* "http" or "https", the scheme of the URIs a chart writes for its own listeners. */}}
{{- define "toolkit-common.scheme" -}}
{{- if include "toolkit-common.tls.serve" . -}}https{{- else -}}http{{- end -}}
{{- end -}}

{{/* The probe port number when probes move off the main listener; empty otherwise. */}}
{{- define "toolkit-common.tls.probePort" -}}
{{- $tls := .Values.tls | default dict -}}
{{- if and (include "toolkit-common.tls.serve" .) .Values.config.data.oop_http (gt (int ($tls.probePort | default 0)) 0) -}}
{{- int $tls.probePort -}}
{{- end -}}
{{- end -}}

{{/* "true" when the internal listener (Flight Control) is enabled with TLS on. */}}
{{- define "toolkit-common.tls.internal" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $internal := $tls.internalListener | default dict -}}
{{- if and (include "toolkit-common.tls.serve" .) $internal.enabled -}}true{{- end -}}
{{- end -}}

{{/* The name of the Secret that holds the certificate material. */}}
{{- define "toolkit-common.tls.secretName" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $cm := $tls.certManager | default dict -}}
{{- if $tls.secretName -}}
{{- $tls.secretName -}}
{{- else if $cm.enabled -}}
{{- printf "%s-tls" (include "toolkit-common.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- fail "tls.enabled needs tls.secretName (an existing Secret) or tls.certManager.enabled: true" -}}
{{- end -}}
{{- end -}}

{{/*
The `tls` config (and listener TLS) merged into config.data when TLS, a mesh or the secure profile is declared.
`secure_profile: true` is rendered in every mode; with the profile off the key is left out (runtime default false).
*/}}
{{- define "toolkit-common.tls.config" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $mode := $tls.betweenProcesses | default "none" -}}
{{- $secure := include "toolkit-common.tls.secureProfile" . -}}
{{- $out := dict -}}
{{- if eq $mode "mesh" -}}
{{- $_ := set $out "tls" (dict "between_processes" "mesh") -}}
{{- else if $tls.enabled -}}
{{- $dir := include "toolkit-common.tls.mountPath" . -}}
{{- $keys := $tls.secretKeys | default dict -}}
{{- $bundle := dict
      "certificate" (printf "%s/%s" $dir ($keys.certificate | default "tls.crt"))
      "private_key" (printf "%s/%s" $dir ($keys.privateKey | default "tls.key"))
      "ca" (printf "%s/%s" $dir ($keys.ca | default "ca.crt"))
      "reload_interval" ($tls.reloadInterval | default "30s") -}}
{{- $_ := set $out "tls" (dict "between_processes" $mode "bundles" (dict "internal" $bundle) "client" (dict "bundle" "internal")) -}}
{{- $listener := dict "bundle" "internal" "client_auth" ($tls.clientAuth | default "required") -}}
{{- $oop := .Values.config.data.oop_http | default dict -}}
{{- $serve := include "toolkit-common.tls.serve" . -}}
{{- if and $serve .Values.config.data.oop_http -}}
{{- $oopOut := dict "tls" $listener -}}
{{- $advertise := $oop.advertise_uri | default "" -}}
{{- if hasPrefix "http://" $advertise -}}
{{- $_ := set $oopOut "advertise_uri" (regexReplaceAll "^http://" $advertise "https://") -}}
{{- end -}}
{{- with (include "toolkit-common.tls.probePort" .) -}}
{{- $_ := set $oopOut "probe_bind_addr" (printf "0.0.0.0:%s" .) -}}
{{- end -}}
{{- $_ := set $out "oop_http" $oopOut -}}
{{- end -}}
{{- end -}}
{{- if $secure -}}
{{- $tlsOut := get $out "tls" | default dict -}}
{{- $_ := set $tlsOut "secure_profile" true -}}
{{- $_ := set $out "tls" $tlsOut -}}
{{- end -}}
{{- if include "toolkit-common.tls.serve" . -}}
{{- if include "toolkit-common.tls.internal" . -}}
{{- $out = mustMergeOverwrite $out (deepCopy (($tls.internalListener | default dict).config | default dict)) -}}
{{- if $secure -}}
{{- /* Edge isolation: under the secure profile the internal routes are served on the internal listener only. */ -}}
{{- $out = mustMergeOverwrite $out (dict "gears" (dict "api-gateway" (dict "config" (dict "internal_routes_on_edge" false)))) -}}
{{- end -}}
{{- end -}}
{{- $out = mustMergeOverwrite $out (deepCopy ($tls.listenerConfig | default dict)) -}}
{{- end -}}
{{- if $tls.enabled -}}
{{- /* tls.config last, also with `listeners: false`: an operator's override wins over every chart default above. */ -}}
{{- $out = mustMergeOverwrite $out (deepCopy ($tls.config | default dict)) -}}
{{- end -}}
{{- toYaml $out -}}
{{- end -}}

{{/*
config.data with the TLS config merged in when TLS, a mesh or the secure profile is declared. With none of them,
this is exactly `toYaml .Values.config.data`, so the rendered ConfigMap does not change.
*/}}
{{- define "toolkit-common.configData" -}}
{{- if include "toolkit-common.tls.active" . -}}
{{- $merged := mustMergeOverwrite (deepCopy .Values.config.data) (include "toolkit-common.tls.config" . | fromYaml) -}}
{{- toYaml $merged -}}
{{- else -}}
{{- toYaml .Values.config.data -}}
{{- end -}}
{{- end -}}

{{/*
config.data as the ConfigMap carries it: configData passed through `tpl`. When TLS, a mesh or the secure profile is
declared, the result is checked first (toolkit-common.tls.checkRendered). Otherwise only the rule that needs no
declaration is (toolkit-common.tls.checkHub). The output is the same either way.
*/}}
{{- define "toolkit-common.renderedConfig" -}}
{{- $rendered := tpl (include "toolkit-common.configData" .) . -}}
{{- if include "toolkit-common.tls.active" . -}}
{{- $_ := include "toolkit-common.tls.checkRendered" (dict "root" . "rendered" $rendered) -}}
{{- else -}}
{{- $_ := include "toolkit-common.tls.checkHub" (fromYaml $rendered) -}}
{{- end -}}
{{- $rendered -}}
{{- end -}}

{{/*
The ADR-0013 rules applied to the final config, after every merge (`config.data`, `tls.internalListener.config`,
`tls.listenerConfig`, `tls.config`) and `tpl`, so an override cannot weaken or contradict what the chart values declare. Takes
(dict "root" $ "rendered" <rendered YAML>) and prints nothing. The rendered YAML must parse as a map.

- `tls.secure_profile` is the boolean `true` with tls.secureProfile, and absent or the boolean `false` without it.
- `tls.between_processes` is the string tls.betweenProcesses; it may be absent only under `none`.

The inter-process listeners are oop_http, api-gateway's internal listener and grpc-hub. A loopback IP literal is
local and exempt on each; on grpc-hub also a UDS, a named pipe or `none` (toolkit-common.tls.localAddr):

- native: a non-local listener has a `tls` block; mesh: a non-local listener has none.
- Every mode: a grpc-hub on a UDS, a named pipe or `none` has no `tls` block (toolkit-common.tls.checkHub).
- native: a chart that runs api-gateway sets `internal_bind_addr`, with or without the secure profile and whatever the
  address of the edge. Such a chart says so in its Chart.yaml (`annotations`, `gears.constructorfabric.io/runs-api-gateway:
  "true"`), because a config shared between processes can hold `gears.api-gateway` in a chart that does not run it.
- tls.enabled with `listeners: false`: no listener has a `tls` block, since the advertised URIs, the Services and the
  probes stay plaintext.
- Secure profile: `client_auth: optional` is refused everywhere; a non-local listener needs `client_auth: required`
  under native. (toolkit-common.tls.validate refuses the profile under none.)
- Secure profile, Flight Control: with the internal listener, `internal_routes_on_edge: true` is a conflict. Without it
  the mode is mesh, which permits the internal routes on the edge.
- oop_http with the chart's probe listener: `probe_bind_addr` stays on `tls.probePort` (the kubelet probes target that
  container port), is reachable from the kubelet (not loopback) and differs from the `listen_addr` port.
- Flight Control's internal listener: `internal_bind_addr` stays on `tls.internalListener.port`, where the container
  port, the `-internal` Service and the advertised URI point.
- An api-gateway without `internal_bind_addr` sets none of the keys that need it, as its config check requires at
  start-up. `internal_routes_on_edge: true` needs no internal listener.
- Flight Control's reverse proxy at a loopback `https` directory endpoint: a chart-made Certificate has that IP SAN.
*/}}
{{- define "toolkit-common.tls.checkRendered" -}}
{{- $root := .root -}}
{{- $cfg := fromYaml .rendered -}}
{{- if and (hasKey $cfg "Error") (eq (len $cfg) 1) -}}
{{- fail (printf "config.data does not parse as a YAML map after merging and tpl: %v" (get $cfg "Error")) -}}
{{- end -}}
{{- $tls := $root.Values.tls | default dict -}}
{{- $mode := $tls.betweenProcesses | default "none" -}}
{{- $secure := include "toolkit-common.tls.secureProfile" $root -}}
{{- /* The effective mode and profile: what the runtime reads, after every override. */ -}}
{{- $final := dict -}}
{{- if hasKey $cfg "tls" -}}{{- $final = get $cfg "tls" -}}{{- end -}}
{{- if kindIs "invalid" $final -}}{{- $final = dict -}}{{- end -}}
{{- if not (kindIs "map" $final) -}}
{{- fail (printf "tls in the rendered config is %v, not a map: an override replaced it" $final) -}}
{{- end -}}
{{- if hasKey $final "secure_profile" -}}
{{- $profile := get $final "secure_profile" -}}
{{- $profileOk := false -}}
{{- if kindIs "bool" $profile -}}{{- $profileOk = eq $profile (eq $secure "true") -}}{{- end -}}
{{- if not $profileOk -}}
{{- fail (printf "rendered tls.secure_profile: %v (%s) conflicts with tls.secureProfile: %t, which renders the boolean true or leaves the key out; remove the override from config.data, tls.internalListener.config, tls.listenerConfig or tls.config" $profile (kindOf $profile) (eq $secure "true")) -}}
{{- end -}}
{{- else if $secure -}}
{{- fail "rendered tls.secure_profile is missing although tls.secureProfile: true: an override removed it; remove the override from config.data, tls.internalListener.config, tls.listenerConfig or tls.config" -}}
{{- end -}}
{{- if hasKey $final "between_processes" -}}
{{- $between := get $final "between_processes" -}}
{{- $betweenOk := false -}}
{{- if kindIs "string" $between -}}{{- $betweenOk = eq $between $mode -}}{{- end -}}
{{- if not $betweenOk -}}
{{- fail (printf "rendered tls.between_processes: %v (%s) conflicts with tls.betweenProcesses: %s; remove the override from config.data, tls.internalListener.config, tls.listenerConfig or tls.config" $between (kindOf $between) $mode) -}}
{{- end -}}
{{- else if ne $mode "none" -}}
{{- fail (printf "rendered tls.between_processes is missing although tls.betweenProcesses: %s: an override removed it; remove the override from config.data, tls.internalListener.config, tls.listenerConfig or tls.config" $mode) -}}
{{- end -}}
{{- include "toolkit-common.tls.checkHub" $cfg -}}
{{- $gears := $cfg.gears | default dict -}}
{{- $gateway := ((get $gears "api-gateway") | default dict).config | default dict -}}
{{- $hub := ((get $gears "grpc-hub") | default dict).config | default dict -}}
{{- $listeners := list -}}
{{- /* oop_http and api-gateway parse a TCP socket address only; grpc-hub also takes UDS, named pipes and `none`. */ -}}
{{- with $cfg.oop_http -}}
{{- $listeners = append $listeners (dict "path" "oop_http.tls" "addr" (.listen_addr | default "") "ipc" false "tls" .tls) -}}
{{- end -}}
{{- if $gateway.internal_bind_addr -}}
{{- $listeners = append $listeners (dict "path" "gears.api-gateway.config.internal_tls" "addr" $gateway.internal_bind_addr "ipc" false "tls" $gateway.internal_tls) -}}
{{- end -}}
{{- if $hub.listen_addr -}}
{{- $listeners = append $listeners (dict "path" "gears.grpc-hub.config.tls" "addr" $hub.listen_addr "ipc" true "tls" $hub.tls) -}}
{{- end -}}
{{- range $listener := $listeners -}}
{{- $listenerTls := $listener.tls | default dict -}}
{{- $auth := toString ($listenerTls.client_auth | default "none") -}}
{{- $local := include "toolkit-common.tls.localAddr" (dict "addr" $listener.addr "ipc" $listener.ipc) -}}
{{- if and $tls.enabled $listener.tls (not (include "toolkit-common.tls.serve" $root)) -}}
{{- fail (printf "%s is set although tls.listeners: false keeps the listeners, their URIs and the probes plaintext: set tls.listeners: true, or remove the override until then" $listener.path) -}}
{{- end -}}
{{- if and (eq $mode "native") (not $listener.tls) (not $local) -}}
{{- fail (printf "%s: tls.betweenProcesses: native needs TLS on the listener at %v, which is not loopback; an override removed it" $listener.path $listener.addr) -}}
{{- end -}}
{{- if and (eq $mode "mesh") $listener.tls (not $local) -}}
{{- fail (printf "%s: must not be set under tls.betweenProcesses: mesh (listener at %v): the mesh already encrypts" $listener.path $listener.addr) -}}
{{- end -}}
{{- if $secure -}}
{{- if and $listener.tls (eq $auth "optional") -}}
{{- fail (printf "%s.client_auth: optional is refused under tls.secureProfile, even on loopback; use required" $listener.path) -}}
{{- end -}}
{{- if and (eq $mode "native") (not $local) (ne $auth "required") -}}
{{- fail (printf "%s.client_auth: %s; tls.secureProfile with tls.betweenProcesses: native needs required on the listener at %v" $listener.path $auth $listener.addr) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- /* The rule of api-gateway's check_internal_listener_configured: native needs the internal listener. */ -}}
{{- $runsGateway := eq (index ($root.Chart.Annotations | default dict) "gears.constructorfabric.io/runs-api-gateway" | toString) "true" -}}
{{- if and (eq $mode "native") $runsGateway (not $gateway.internal_bind_addr) -}}
{{- fail "gears.api-gateway.config.internal_bind_addr is not set: tls.betweenProcesses: native needs api-gateway's internal listener, with or without tls.secureProfile and also on a loopback edge, or api-gateway stops at start-up; set tls.listeners: true and tls.internalListener.enabled: true, and remove an override that clears it" -}}
{{- end -}}
{{- /* The rule of ApiGatewayConfig::validate_internal_listener; a null is an unset key there too. */ -}}
{{- if not $gateway.internal_bind_addr -}}
{{- $dangling := "" -}}
{{- if and (hasKey $gateway "internal_routes_on_edge") (eq (toString $gateway.internal_routes_on_edge) "false") -}}
{{- $dangling = "internal_routes_on_edge: false" -}}
{{- else if and (hasKey $gateway "internal_tls") (not (kindIs "invalid" $gateway.internal_tls)) -}}
{{- $dangling = "internal_tls" -}}
{{- else if and (hasKey $gateway "internal_advertise_uri") (not (kindIs "invalid" $gateway.internal_advertise_uri)) -}}
{{- $dangling = "internal_advertise_uri" -}}
{{- else if eq (toString (get $gateway "internal_allow_loopback_advertise")) "true" -}}
{{- $dangling = "internal_allow_loopback_advertise: true" -}}
{{- end -}}
{{- if $dangling -}}
{{- fail (printf "gears.api-gateway.config.%s needs internal_bind_addr, which the rendered config does not set (the chart sets it only with tls.listeners: true and tls.internalListener.enabled: true): api-gateway would stop at start-up. Remove the key until the internal listener is on" $dangling) -}}
{{- end -}}
{{- end -}}
{{- if and $secure $gateway.bind_addr $gateway.internal_bind_addr (eq (toString (get $gateway "internal_routes_on_edge")) "true") -}}
{{- fail "gears.api-gateway.config.internal_routes_on_edge: true conflicts with tls.secureProfile: the secure profile serves the internal routes only on the internal listener; remove the override" -}}
{{- end -}}
{{- if include "toolkit-common.tls.internal" $root -}}
{{- $internalPort := toString (int $tls.internalListener.port) -}}
{{- $internalAddr := toString ($gateway.internal_bind_addr | default "") -}}
{{- if ne (regexReplaceAll "^.*:" $internalAddr "") $internalPort -}}
{{- fail (printf "gears.api-gateway.config.internal_bind_addr %q is not on tls.internalListener.port %s, where the container port, the -internal Service and internal_advertise_uri point: set tls.internalListener.port instead of overriding internal_bind_addr" $internalAddr $internalPort) -}}
{{- end -}}
{{- end -}}
{{- $proxy := $gateway.gateway_proxy | default dict -}}
{{- $proxyDir := toString ($proxy.directory_endpoint | default "") -}}
{{- if and $tls.enabled ($tls.certManager | default dict).enabled $proxy.enabled (regexMatch "^https://(127\\.[0-9.]+|\\[::1\\])(:|/|$)" $proxyDir) -}}
{{- $proxyIp := regexReplaceAll "^https://\\[?([0-9.]+|::1)\\]?([:/].*)?$" $proxyDir "${1}" -}}
{{- if not (has $proxyIp (include "toolkit-common.tls.ipAddresses" $root | fromYamlArray)) -}}
{{- fail (printf "gears.api-gateway.config.gateway_proxy.directory_endpoint %s: the Certificate this chart creates has no IP SAN %s, so the reverse proxy could not verify its own grpc-hub: set tls.loopbackIpSan: true (127.0.0.1) or add the address to tls.ipAddresses" $proxyDir $proxyIp) -}}
{{- end -}}
{{- end -}}
{{- with include "toolkit-common.tls.probePort" $root -}}
{{- $probePort := . -}}
{{- $oop := $cfg.oop_http | default dict -}}
{{- $probeAddr := toString ($oop.probe_bind_addr | default "") -}}
{{- if not (regexMatch "^([^:\\[\\]]+|\\[[0-9A-Fa-f:.]+\\]):[0-9]+$" $probeAddr) -}}
{{- fail (printf "oop_http.probe_bind_addr %q is not host:port; the kubelet probes need the plaintext probe listener on tls.probePort %s" $probeAddr $probePort) -}}
{{- end -}}
{{- if ne (regexReplaceAll "^.*:" $probeAddr "") $probePort -}}
{{- fail (printf "oop_http.probe_bind_addr %s conflicts with tls.probePort %s, where the kubelet probes go; set tls.probePort instead of overriding probe_bind_addr" $probeAddr $probePort) -}}
{{- end -}}
{{- if include "toolkit-common.tls.localAddr" (dict "addr" $probeAddr "ipc" false) -}}
{{- fail (printf "oop_http.probe_bind_addr %s is loopback: the kubelet probes the pod address; bind 0.0.0.0 or [::]" $probeAddr) -}}
{{- end -}}
{{- if eq (regexReplaceAll "^.*:" (toString ($oop.listen_addr | default "")) "") $probePort -}}
{{- fail (printf "oop_http.probe_bind_addr %s collides with oop_http.listen_addr %v: the probe listener needs its own port" $probeAddr $oop.listen_addr) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
The name of the internal listener's Service (Flight Control), `<fullname>-internal`: the base is cut so that the
name fits the 63 characters of a Service name. The Service, the SANs and `internal_advertise_uri` all use it.
*/}}
{{- define "toolkit-common.internalName" -}}
{{- printf "%s-internal" (include "toolkit-common.fullname" . | trunc 54 | trimSuffix "-") -}}
{{- end -}}

{{/*
The DNS names a peer may dial for a Service of this release. The `-internal` Service names are
included whenever the internal listener is enabled, also with `listeners: false`, so turning the
listeners on later needs no new certificate.
*/}}
{{- define "toolkit-common.tls.dnsNames" -}}
{{- $ns := .Release.Namespace -}}
{{- $tls := .Values.tls | default dict -}}
{{- $domain := $tls.clusterDomain | default "cluster.local" -}}
{{- $names := list -}}
{{- $services := list (include "toolkit-common.fullname" .) -}}
{{- if and (include "toolkit-common.tls.on" .) ($tls.internalListener | default dict).enabled -}}
{{- $services = append $services (include "toolkit-common.internalName" .) -}}
{{- end -}}
{{- range $svc := $services -}}
{{- $names = concat $names (list $svc (printf "%s.%s" $svc $ns) (printf "%s.%s.svc" $svc $ns) (printf "%s.%s.svc.%s" $svc $ns $domain)) -}}
{{- end -}}
{{- $names = concat $names ($tls.extraDnsNames | default list) -}}
{{- toYaml $names -}}
{{- end -}}

{{/* The IP SANs: 127.0.0.1 with `tls.loopbackIpSan`, then `tls.ipAddresses`. */}}
{{- define "toolkit-common.tls.ipAddresses" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $ips := list -}}
{{- if $tls.loopbackIpSan -}}
{{- $ips = append $ips "127.0.0.1" -}}
{{- end -}}
{{- $ips = concat $ips ($tls.ipAddresses | default list) | uniq -}}
{{- if $ips -}}
{{- toYaml $ips -}}
{{- end -}}
{{- end -}}

{{/* The cert-manager privateKey: size defaults by algorithm (ECDSA 256, RSA 2048, none for Ed25519). */}}
{{- define "toolkit-common.tls.privateKey" -}}
{{- $pk := ((.Values.tls | default dict).certManager | default dict).privateKey | default dict -}}
{{- $alg := $pk.algorithm | default "ECDSA" -}}
{{- $size := int ($pk.size | default 0) -}}
{{- if eq $alg "ECDSA" -}}
{{- $size = ternary 256 $size (eq $size 0) -}}
{{- if not (has $size (list 256 384 521)) -}}
{{- fail (printf "tls.certManager.privateKey.size %d is not an ECDSA size: use 256, 384 or 521" $size) -}}
{{- end -}}
{{- else if eq $alg "RSA" -}}
{{- $size = ternary 2048 $size (eq $size 0) -}}
{{- if lt $size 2048 -}}
{{- fail (printf "tls.certManager.privateKey.size %d is too small for RSA: use 2048 or more" $size) -}}
{{- end -}}
{{- else if eq $alg "Ed25519" -}}
{{- if $size -}}
{{- fail "tls.certManager.privateKey.size must be 0 (unset) for Ed25519" -}}
{{- end -}}
{{- else -}}
{{- fail (printf "tls.certManager.privateKey.algorithm %q: use ECDSA, RSA or Ed25519" $alg) -}}
{{- end -}}
algorithm: {{ $alg }}
{{- if $size }}
size: {{ $size }}
{{- end }}
rotationPolicy: Always
{{- end -}}

{{/* cert-manager Certificate for the process (opt-in, `tls.certManager.enabled`). */}}
{{- define "toolkit-common.certificate" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $cm := $tls.certManager | default dict -}}
{{- if and (include "toolkit-common.tls.on" .) $cm.enabled -}}
{{- $issuer := $cm.issuerRef | default dict -}}
{{- $keys := $tls.secretKeys | default dict -}}
{{- if not $issuer.name -}}
{{- fail "tls.certManager.issuerRef.name is required: Gears does not choose an issuer for you" -}}
{{- end -}}
apiVersion: cert-manager.io/v1
kind: Certificate
metadata:
  name: {{ include "toolkit-common.tls.secretName" . }}
  labels:
    {{- include "toolkit-common.labels" . | nindent 4 }}
spec:
  secretName: {{ include "toolkit-common.tls.secretName" . }}
  duration: {{ $cm.duration | default "168h" }}
  renewBefore: {{ $cm.renewBefore | default "48h" }}
  privateKey:
    {{- include "toolkit-common.tls.privateKey" . | nindent 4 }}
  usages:
    - digital signature
    - server auth
    - client auth
  dnsNames:
    {{- include "toolkit-common.tls.dnsNames" . | nindent 4 }}
  {{- with (include "toolkit-common.tls.ipAddresses" .) }}
  ipAddresses:
    {{- . | nindent 4 }}
  {{- end }}
  issuerRef:
    name: {{ $issuer.name }}
    kind: {{ $issuer.kind | default "Issuer" }}
    group: {{ $issuer.group | default "cert-manager.io" }}
{{- end -}}
{{- end -}}

{{/* Separate Service for the internal listener (Flight Control), toolkit-common.internalName. */}}
{{- define "toolkit-common.internalService" -}}
{{- if include "toolkit-common.tls.internal" . -}}
apiVersion: v1
kind: Service
metadata:
  name: {{ include "toolkit-common.internalName" . }}
  labels:
    {{- include "toolkit-common.labels" . | nindent 4 }}
spec:
  type: ClusterIP
  ports:
    - port: {{ .Values.tls.internalListener.port }}
      targetPort: internal
      protocol: TCP
      name: internal
  selector:
    {{- include "toolkit-common.selectorLabels" . | nindent 4 }}
{{- end -}}
{{- end -}}
