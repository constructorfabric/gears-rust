{{/*
TokenReview permission for this chart's ServiceAccount. The binding is cluster-scoped, so its
name includes the namespace: the same release name may be installed in several namespaces.
":" is valid in RBAC names and cannot occur in either part, so two installs never collide.
*/}}
{{- define "toolkit-common.rbac" -}}
{{- if and .Values.saToken.enabled .Values.serviceAccount.create }}
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: {{ printf "%s:%s:auth-delegator" (include "toolkit-common.fullname" .) .Release.Namespace | quote }}
  labels:
    {{- include "toolkit-common.labels" . | nindent 4 }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: system:auth-delegator
subjects:
  - kind: ServiceAccount
    name: {{ include "toolkit-common.serviceAccountName" . }}
    namespace: {{ .Release.Namespace }}
{{- end }}
{{- end -}}
