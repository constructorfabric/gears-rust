{{/*
Optional TLS between processes (ADR-0013). Everything here is inert unless the chart's values
turn it on, and a chart without a `tls` key renders as before.

Values (each chart carries the full set; see its values.yaml):
  tls.enabled            native TLS. Mounts a Secret, renders `tls.bundles` and `tls.client`.
  tls.listeners          true (default): the listeners serve TLS too. false: bundle and client only
                         (rollout step 1: clients present a certificate, listeners stay plaintext).
  tls.betweenProcesses   none | native | mesh. `native` needs `tls.enabled`; `mesh` forbids it.
  tls.mesh               the declared mesh name, required with `mesh`.
  tls.clientAuth         client_auth of the listeners: none | optional | required.
  tls.reloadInterval     bundle reload interval (default 30s).
  tls.secretName         an existing Secret (tls.crt, tls.key, ca.crt by default); or
  tls.certManager.*      a cert-manager Certificate that creates it.
  tls.probePort          plaintext probe listener port when TLS is on; 0 keeps probes on the main port.
  tls.internalListener   {enabled, port, config}: Flight Control's internal listener (container port, Service,
                         and `config`, merged only while the listener is enabled).
  tls.loopbackIpSan      Flight Control: add the IP SAN 127.0.0.1, so the reverse proxy reaches its own grpc-hub
                         at https://127.0.0.1 (pod-local, never another replica's directory).
  tls.config             chart-specific config merged when TLS is on, last: over the rendered config and over
                         `internalListener.config`, so an operator's override always wins.
*/}}

{{/* The fixed mount path of the TLS Secret. */}}
{{- define "toolkit-common.tls.mountPath" -}}
/etc/gears/tls
{{- end -}}

{{/* "true" when TLS or a mesh declaration changes the rendered config; empty otherwise. */}}
{{- define "toolkit-common.tls.active" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $mode := $tls.betweenProcesses | default "none" -}}
{{- if and $tls.enabled (eq $mode "mesh") -}}
{{- fail "tls.enabled and tls.betweenProcesses: mesh exclude each other: under a mesh the proxy encrypts and the processes serve plaintext (ADR-0013)" -}}
{{- end -}}
{{- if and (eq $mode "native") (not $tls.enabled) -}}
{{- fail "tls.betweenProcesses: native needs tls.enabled: true" -}}
{{- end -}}
{{- if and (eq $mode "mesh") (not $tls.mesh) -}}
{{- fail "tls.betweenProcesses: mesh needs tls.mesh (the name of the declared mesh)" -}}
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
{{- if eq $mode "native" -}}
{{- $dir := .Values.directoryEndpoint | default "" -}}
{{- if and (hasPrefix "http://" $dir) (not (regexMatch "^http://(127\\.[0-9.]+|\\[::1\\])(:|/|$)" $dir)) -}}
{{- fail (printf "tls.betweenProcesses: native refuses the plaintext directoryEndpoint %q: set it to the https:// endpoint of Flight Control's grpc-hub" $dir) -}}
{{- end -}}
{{- if and (hasKey $tls "internalListener") (not ($tls.internalListener | default dict).enabled) -}}
{{- fail "tls.betweenProcesses: native needs tls.internalListener.enabled: true (Flight Control's internal listener)" -}}
{{- end -}}
{{- end -}}
{{- if or $tls.enabled (eq $mode "mesh") -}}true{{- end -}}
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

{{/* The `tls` config (and listener TLS) merged into config.data when TLS or a mesh is declared. */}}
{{- define "toolkit-common.tls.config" -}}
{{- $tls := .Values.tls | default dict -}}
{{- $mode := $tls.betweenProcesses | default "none" -}}
{{- $out := dict -}}
{{- if eq $mode "mesh" -}}
{{- $_ := set $out "tls" (dict "between_processes" "mesh" "mesh" $tls.mesh) -}}
{{- else -}}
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
{{- if include "toolkit-common.tls.serve" . -}}
{{- if include "toolkit-common.tls.internal" . -}}
{{- $out = mustMergeOverwrite $out (deepCopy (($tls.internalListener | default dict).config | default dict)) -}}
{{- end -}}
{{- /* tls.config last: an operator's override in it wins over every chart default above. */ -}}
{{- $out = mustMergeOverwrite $out (deepCopy ($tls.config | default dict)) -}}
{{- end -}}
{{- toYaml $out -}}
{{- end -}}

{{/*
config.data with the TLS config merged in when TLS or a mesh is declared. With neither, this is
exactly `toYaml .Values.config.data`, so the rendered ConfigMap does not change.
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
{{- $services = append $services (printf "%s-internal" (include "toolkit-common.fullname" .)) -}}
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

{{/* Separate Service for the internal listener (Flight Control), `<fullname>-internal`. */}}
{{- define "toolkit-common.internalService" -}}
{{- if include "toolkit-common.tls.internal" . -}}
apiVersion: v1
kind: Service
metadata:
  name: {{ include "toolkit-common.fullname" . }}-internal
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
