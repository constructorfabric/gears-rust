{{/*
Optional NetworkPolicy (opt-in) with operator-supplied rules. A direction in policyTypes is
denied except for its rules. Without an explicit policyTypes the Kubernetes default applies:
Ingress always, Egress only when egress rules are given, so ingress-only rules do not cut off
outbound traffic (DNS, database, API server). An empty `egress: []` is the same as no rules: to
deny all egress, list Egress in policyTypes.
*/}}
{{- define "toolkit-common.networkPolicy" -}}
{{- $np := .Values.networkPolicy | default dict -}}
{{- if $np.enabled -}}
{{- $defaultTypes := ternary (list "Ingress" "Egress") (list "Ingress") (not (empty $np.egress)) -}}
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "toolkit-common.fullname" . }}
  labels:
    {{- include "toolkit-common.labels" . | nindent 4 }}
spec:
  podSelector:
    matchLabels:
      {{- include "toolkit-common.selectorLabels" . | nindent 6 }}
  policyTypes:
    {{- toYaml ($np.policyTypes | default $defaultTypes) | nindent 4 }}
  {{- with $np.ingress }}
  ingress:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $np.egress }}
  egress:
    {{- toYaml . | nindent 4 }}
  {{- end }}
{{- end -}}
{{- end -}}
