{{/*
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
*/}}

{{/* The prefix of every object of a release. */}}
{{- define "alyvix.fullname" -}}
{{- if contains .Chart.Name .Release.Name -}}
{{- .Release.Name | trunc 40 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 40 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "alyvix.labels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
{{- end -}}

{{- define "alyvix.selector" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/*
The runners of the values, as JSON: "tokens" gives for each runner the name of its token Secret and,
when the chart makes that Secret, the token; "file" is runners.json for the server, with the SHA-256
of every token. A token Secret of the chart that is already there is read back, so an upgrade keeps
every token; only a runner without one gets a new random token. Each call makes new tokens for the
runners that have no Secret yet: the token Secrets and runners.json must come from the same call,
so call it once (runners.yaml does).
*/}}
{{- define "alyvix.runners" -}}
{{- $fullname := include "alyvix.fullname" . }}
{{- $tokens := dict }}
{{- $entries := list }}
{{- range .Values.runners }}
{{- $name := toString .name }}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$" $name) }}
{{- fail (printf "runners: %q is not a valid name; use lower-case letters, digits and '-'" $name) }}
{{- end }}
{{- if hasKey $tokens $name }}
{{- fail (printf "runners: %q is listed twice" $name) }}
{{- end }}
{{- $tenant := required (printf "runners: %s needs tenant, the name of its tenant" $name) .tenant }}
{{- $secret := "" }}
{{- $token := "" }}
{{- $sha256 := "" }}
{{- if .tokenSecret }}
{{- $secret = .tokenSecret }}
{{- $sha256 = required (printf "runners: %s gives tokenSecret, so it needs tokenSha256: the value that alyvix-server --new-runner-token prints" $name) .tokenSha256 }}
{{- else }}
{{- $secret = printf "%s-runner-%s" $fullname $name | trunc 57 | trimSuffix "-" | printf "%s-token" }}
{{- $kept := lookup "v1" "Secret" $.Release.Namespace $secret }}
{{- $token = dig "data" "token" "" $kept | b64dec }}
{{- if not $token }}
{{- $token = randAlphaNum 64 }}
{{- end }}
{{- $sha256 = sha256sum $token }}
{{- end }}
{{- $_ := set $tokens $name (dict "secret" $secret "token" $token) }}
{{- $entry := dict "name" $name "tenant" (toString $tenant) "token_sha256" (toString $sha256) }}
{{- with .location }}
{{- $_ := set $entry "location" (toString .) }}
{{- end }}
{{- if hasKey . "slots" }}
{{- $_ := set $entry "slots" (int .slots) }}
{{- end }}
{{- $entries = append $entries $entry }}
{{- end }}
{{- dict "tokens" $tokens "file" (dict "runners" $entries | toJson) | toJson }}
{{- end -}}

{{/* The volume claim of a pod, with the storage class when one is given. */}}
{{- define "alyvix.claim" -}}
accessModes: [ReadWriteOnce]
{{- with .storageClass }}
storageClassName: {{ . | quote }}
{{- end }}
resources:
  requests:
    storage: {{ .size }}
{{- end -}}
