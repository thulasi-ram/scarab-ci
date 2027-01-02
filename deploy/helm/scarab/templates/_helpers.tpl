{{/* Expand the name of the chart. */}}
{{- define "scarab.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
  Which Scarab release owns the plugin namespace: `<release namespace>.<release
  name>`, a label value. The runtime refuses a plugin namespace stamped for
  another release, so two releases never sweep each other's plugins.
*/}}
{{- define "scarab.pluginOwner" -}}
{{- $owner := .Values.plugins.owner | default (printf "%s.%s" .Release.Namespace .Release.Name) -}}
{{- if gt (len $owner) 63 -}}
{{- fail (printf "the plugin owner %q is longer than 63 characters, the most a label value holds; truncating could give two releases the same owner, so set plugins.owner to a shorter name unique to this release" $owner) -}}
{{- end -}}
{{- $owner -}}
{{- end -}}

{{/* Fully qualified app name. */}}
{{- define "scarab.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "scarab.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "scarab.labels" -}}
helm.sh/chart: {{ include "scarab.chart" . }}
{{ include "scarab.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "scarab.selectorLabels" -}}
app.kubernetes.io/name: {{ include "scarab.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/* ServiceAccount name. */}}
{{- define "scarab.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "scarab.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/* Does the workspace service (ADR-0061) actually render?

     `workspace.enabled` is not enough on its own: the service REFUSES to boot
     without SCARAB_WORKSPACE_TOKEN_SECRET (a workspace service with no token
     secret would serve every step's inputs to any caller that reaches the port),
     so rendering a StatefulSet that can only CrashLoopBackOff would be a worse
     default than rendering nothing. An install that has not set a secret gets no
     service; the NOTES say so.

     `existingSecret` counts, because in that mode the key is supplied
     out-of-band and the chart cannot see it. */}}
{{- define "scarab.workspaceEnabled" -}}
{{- if and .Values.workspace.enabled (or .Values.secrets.workspaceTokenSecret .Values.secrets.existingSecret) -}}
true
{{- end -}}
{{- end -}}

{{/* Selector labels for the workspace StatefulSet (ADR-0061).

     `app.kubernetes.io/name` is `<name>-workspace`, NOT `<name>` plus a
     component label, and that is load-bearing. The main Service selects on
     `scarab.selectorLabels` = {name, instance}; a workspace Pod carrying those
     two labels plus a third would still MATCH it, so control-plane traffic to
     svc/<fullname> would round-robin into a data-plane Pod that serves no
     control-plane route — intermittent 404s on half the API, which is exactly
     the "reports success but structurally cannot work" class. Kubernetes label
     selectors are subset matches; the only way out is a distinct `name`.

     Same reason the ServiceMonitor keeps working: it selects the main Service's
     labels, so it does not accidentally scrape both workloads through one
     endpoint set. (Scraping the workspace service is a separate ServiceMonitor;
     not shipped, because serviceMonitor.enabled is off by default.) */}}
{{- define "scarab.workspaceSelectorLabels" -}}
app.kubernetes.io/name: {{ printf "%s-workspace" (include "scarab.name" .) }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "scarab.workspaceLabels" -}}
helm.sh/chart: {{ include "scarab.chart" . }}
{{ include "scarab.workspaceSelectorLabels" . }}
app.kubernetes.io/component: workspace
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/* ServiceAccount name for the workspace StatefulSet (ADR-0061). Separate from
     the server's, and deliberately UNBOUND — see serviceaccount-workspace.yaml. */}}
{{- define "scarab.workspaceServiceAccountName" -}}
{{- printf "%s-workspace" (include "scarab.fullname" .) -}}
{{- end -}}

{{/* In-cluster base URL of the workspace service — the value of
     SCARAB_WORKSPACE_URL. One definition so the ConfigMap and the Service name
     cannot disagree. Overridable via scarab.workspaceUrl for a split install. */}}
{{- define "scarab.workspaceUrl" -}}
{{- if .Values.scarab.workspaceUrl -}}
{{- .Values.scarab.workspaceUrl -}}
{{- else -}}
{{- printf "http://%s-workspace.%s.svc" (include "scarab.fullname" .) .Release.Namespace -}}
{{- end -}}
{{- end -}}

{{/* One Depot replica's URL with `{ordinal}` for its StatefulSet ordinal —
     the value of SCARAB_WORKSPACE_HOME_URL_TEMPLATE (git-bug 12e2f6b). Each
     ordinal has its own Service (service-workspace-replicas.yaml), named like
     its Pod, so the default here and those Services cannot disagree. */}}
{{- define "scarab.workspaceHomeUrlTemplate" -}}
{{- if .Values.workspace.homeUrlTemplate -}}
{{- .Values.workspace.homeUrlTemplate -}}
{{- else -}}
{{- printf "http://%s-workspace-{ordinal}.%s.svc" (include "scarab.fullname" .) .Release.Namespace -}}
{{- end -}}
{{- end -}}

{{/* Whether the chart names and renders the step namespace
     `<release namespace>-steps`: scarab.namespace is empty, the executor is
     k8s, the chart renders the executor's Role (rbac.create) and may create a
     Namespace (scarab.createNamespace). Otherwise the default is the release
     namespace: with rbac.create false the operator's own RoleBinding is there,
     and with createNamespace false a namespace-only installer keeps working. */}}
{{- define "scarab.createExecNamespace" -}}
{{- if and (not .Values.scarab.namespace) (eq .Values.scarab.executor "k8s") .Values.rbac.create .Values.scarab.createNamespace -}}true{{- end -}}
{{- end -}}

{{/* Namespace the executor launches step Pods into: scarab.namespace, else
     `<release namespace>-steps` when the chart creates it (above), else the
     release namespace. A derived name longer than a namespace may be fails the
     render rather than being cut back to the release namespace. */}}
{{- define "scarab.execNamespace" -}}
{{- if .Values.scarab.namespace -}}
{{- .Values.scarab.namespace -}}
{{- else if include "scarab.createExecNamespace" . -}}
{{- $ns := printf "%s-steps" .Release.Namespace -}}
{{- if gt (len $ns) 63 -}}
{{- fail (printf "scarab: the step namespace `%s` is longer than 63 characters; set scarab.namespace." $ns) -}}
{{- end -}}
{{- $ns -}}
{{- else -}}
{{- .Release.Namespace -}}
{{- end -}}
{{- end -}}

{{/* plugins.namespace must be a namespace of its own (ADR-0072 §9). The
     runtime applies a default-deny NetworkPolicy selecting EVERY Pod there and
     the chart grants Scarab Pod/Deployment create rights in it, so pointing it
     at the release's namespace would cut the server off from Postgres/S3, at
     the step namespace would put PR code beside plugins, and at `default` or a
     `kube-*` namespace would hand Scarab's ServiceAccount create rights where
     it has no business. Refused at render time, before any RBAC is granted. */}}
{{- define "scarab.validatePlugins" -}}
{{- if .Values.plugins.enabled -}}
{{- $ns := .Values.plugins.namespace -}}
{{- $reserved := dict
      .Release.Namespace "the release namespace (scarab-server's own)"
      (include "scarab.execNamespace" .) "scarab.namespace (where step Pods run)"
      "default" "the `default` namespace" -}}
{{- if hasKey $reserved $ns -}}
{{- fail (printf "scarab: plugins.namespace `%s` is %s. Plugins need a namespace of their own: the runtime's default-deny NetworkPolicy selects every Pod in it (ADR-0072 §9)." $ns (get $reserved $ns)) -}}
{{- end -}}
{{- if hasPrefix "kube-" $ns -}}
{{- fail (printf "scarab: plugins.namespace `%s` is a Kubernetes system namespace; plugins need a namespace of their own (ADR-0072 §9)." $ns) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* Cloud identities (ADR-0090): on when both scarab.cloudIdentity values
     are set. */}}
{{- define "scarab.cloudIdentityConfigured" -}}
{{- $c := .Values.scarab.cloudIdentity | default dict -}}
{{- if and $c.issuer $c.keysSecret -}}true{{- end -}}
{{- end -}}

{{/* Directory the cloud identity key files are mounted into. */}}
{{- define "scarab.cloudIdentityDir" -}}
/etc/scarab/cloud-identity
{{- end -}}

{{/* Refuse half a cloud identity config: the server refuses to boot on a
     partial set. */}}
{{- define "scarab.validateCloudIdentity" -}}
{{- $c := .Values.scarab.cloudIdentity | default dict -}}
{{- if and (or $c.issuer $c.keysSecret) (not (and $c.issuer $c.keysSecret)) -}}
{{- fail "scarab.cloudIdentity needs both issuer (an https:// URL naming this install) and keysSecret (a Secret holding the token-key.pem, ca.pem and ca-key.pem that `scarab-server identity keygen` writes), or neither." -}}
{{- end -}}
{{- if and $c.issuer (not (hasPrefix "https://" $c.issuer)) -}}
{{- fail (printf "scarab.cloudIdentity.issuer %q is not an https:// URL. It is every cloud identity token's iss; nothing fetches it." $c.issuer) -}}
{{- end -}}
{{- end -}}

{{/* The per-step OIDC issuer values 0.18 removed that are still set: not
     rendered, and named in NOTES.txt, so an operator sees that Steps no
     longer get the token. A warning, not a failure, as the server does. */}}
{{- define "scarab.removedOidcValues" -}}
{{- $set := list -}}
{{- range $old := list "oidcIssuer" "oidcPublicKeys" "oidcTokenMaxTtlSecs" -}}
{{- if index $.Values.scarab $old -}}
{{- $set = append $set (printf "scarab.%s" $old) -}}
{{- end -}}
{{- end -}}
{{- join ", " $set -}}
{{- end -}}

{{/* Directory the file-mounted GitHub App PEM is projected into (enh 245a99c). */}}
{{- define "scarab.githubAppPemDir" -}}
/etc/scarab/forge
{{- end -}}

{{/* Absolute path of the file-mounted GitHub App PEM — the value of
     SCARAB_GITHUB_APP_PEM_FILE, and the mount the Pod projects it at. One
     definition so the ConfigMap and the Deployment can never disagree. */}}
{{- define "scarab.githubAppPemPath" -}}
{{- printf "%s/%s" (include "scarab.githubAppPemDir" .) .Values.secrets.githubAppPemSecret.key -}}
{{- end -}}

{{/* SCARAB_DEPOT_EXPIRY: retention.depotExpiry as written. YAML reads an
     unquoted `on` or `off` as a boolean; both mean the word. Another word
     fails the render: the server would refuse to start with it, after the
     running one has stopped (`strategy: Recreate`). */}}
{{- define "scarab.depotExpiry" -}}
{{- $mode := .Values.retention.depotExpiry -}}
{{- if kindIs "bool" $mode -}}
{{- $mode = ternary "on" "off" $mode -}}
{{- end -}}
{{- if not (kindIs "invalid" $mode) -}}
{{- if not (has (toString $mode) (list "" "on" "report" "off")) -}}
{{- fail (printf "retention.depotExpiry is %q: it takes on, report or off, or empty for the server's default" (toString $mode)) -}}
{{- end -}}
{{- if eq (toString $mode) "on" -}}
{{- $verify := .Values.depotVerify | default dict -}}
{{- if and $verify.enabled (not $verify.withExpiryOn) -}}
{{- fail "retention.depotExpiry is on together with depotVerify.enabled. Look at the result of the check first; then set on, and turn the check off, in another upgrade. To check an install whose expiry is on already, set depotVerify.withExpiryOn to true" -}}
{{- end -}}
{{- with include "scarab.depotRepairRecordsMode" . -}}
{{- fail (printf "retention.depotExpiry is on together with depotRepairRecords.mode=%s. Look at its result first; then set on, and depotRepairRecords.mode to off, in another upgrade" .) -}}
{{- end -}}
{{- end -}}
{{- $mode -}}
{{- end -}}
{{- end -}}

{{/* SCARAB_RUN_FILE_DELETION: retention.runFileDeletion as written, a YAML
     boolean read as its word. Another word fails the render: the server would
     refuse to start with it. */}}
{{- define "scarab.runFileDeletion" -}}
{{- $mode := .Values.retention.runFileDeletion -}}
{{- if kindIs "bool" $mode -}}
{{- $mode = ternary "on" "off" $mode -}}
{{- end -}}
{{- if not (kindIs "invalid" $mode) -}}
{{- if not (has (toString $mode) (list "" "on" "off")) -}}
{{- fail (printf "retention.runFileDeletion is %q: it takes on or off, or empty for the server's default" (toString $mode)) -}}
{{- end -}}
{{- $mode -}}
{{- end -}}
{{- end -}}

{{/* metrics.port, or nothing while /metrics is on the API's port. Another port
     of the Pod, or no port, fails the render: the server would not start. */}}
{{- define "scarab.metricsPort" -}}
{{- $value := (.Values.metrics | default dict).port -}}
{{- if not (or (kindIs "invalid" $value) (eq (toString $value) "")) -}}
{{- $port := ternary (toString (int64 $value)) (toString $value) (kindIs "float64" $value) -}}
{{- if not (and (regexMatch "^[1-9][0-9]{0,4}$" $port) (le (atoi $port) 65535)) -}}
{{- fail (printf "metrics.port is %q: it takes a port from 1 to 65535, or empty to leave /metrics on the API's port" (toString $value)) -}}
{{- end -}}
{{- if eq $port "8080" -}}
{{- fail "metrics.port is 8080, the port of the API. Pick another one, or leave it empty to keep /metrics there" -}}
{{- end -}}
{{- if and .Values.plugins.enabled (eq (atoi $port) (int .Values.plugins.brokerPort)) -}}
{{- fail (printf "metrics.port is %s, the port of the broker (plugins.brokerPort). Pick another one" $port) -}}
{{- end -}}
{{- $port -}}
{{- end -}}
{{- end -}}

{{/* SCARAB_ACCESS_LOG: scarab.accessLog, with an unquoted `off` (a boolean in
     YAML) turned back into the word; empty when it is not set. The server
     refuses to start with another word. */}}
{{- define "scarab.accessLog" -}}
{{- $mode := .Values.scarab.accessLog -}}
{{- if kindIs "bool" $mode -}}
{{- $mode = ternary "on" "off" $mode -}}
{{- end -}}
{{- if not (kindIs "invalid" $mode) -}}
{{- if not (has (toString $mode) (list "" "sensitive" "off")) -}}
{{- fail (printf "scarab.accessLog is %q: it takes sensitive or off, or empty for the server's default" (toString $mode)) -}}
{{- end -}}
{{- $mode -}}
{{- end -}}
{{- end -}}

{{/* SCARAB_RUN_EXPIRY: retention.runExpiry as written, with an unquoted `on` or
     `off` read as in scarab.depotExpiry. `on` and any other word fail the
     render: the server would refuse to start with them. */}}
{{- define "scarab.runExpiry" -}}
{{- $mode := .Values.retention.runExpiry -}}
{{- if kindIs "bool" $mode -}}
{{- $mode = ternary "on" "off" $mode -}}
{{- end -}}
{{- if not (kindIs "invalid" $mode) -}}
{{- if eq (toString $mode) "on" -}}
{{- fail "retention.runExpiry is on: this version of Scarab cannot delete Runs. It takes report or off, or empty for the server's default" -}}
{{- end -}}
{{- if not (has (toString $mode) (list "" "report" "off")) -}}
{{- fail (printf "retention.runExpiry is %q: it takes report or off, or empty for the server's default" (toString $mode)) -}}
{{- end -}}
{{- $mode -}}
{{- end -}}
{{- end -}}

{{/* SCARAB_DEPOT_EXPIRY_BATCH: retention.depotExpiryBatch; empty when it is not
     set. The server refuses to start with another number. */}}
{{- define "scarab.depotExpiryBatch" -}}
{{- $value := .Values.retention.depotExpiryBatch -}}
{{- $batch := ternary "" (toString $value) (kindIs "invalid" $value) -}}
{{- if and $batch (not (regexMatch "^([1-9][0-9]{0,2}|1000)$" $batch)) -}}
{{- fail (printf "retention.depotExpiryBatch is %q: it takes a whole number from 1 to 1000, or empty for the server's default" $batch) -}}
{{- end -}}
{{- $batch -}}
{{- end -}}

{{/* Directory the declarative `connections:` block is projected into
     (ADR-0060 part D). */}}
{{- define "scarab.connectionsDir" -}}
/etc/scarab/connections
{{- end -}}

{{/* Absolute path of the rendered connections block — the value of
     SCARAB_CONNECTIONS_FILE and the file the ConfigMap is mounted as. One
     definition so the ConfigMap, the env var and the mount cannot disagree. */}}
{{- define "scarab.connectionsPath" -}}
{{- printf "%s/connections.yaml" (include "scarab.connectionsDir" .) -}}
{{- end -}}

{{/* Name of the ConfigMap holding the declarative connections block. Separate
     from the main ConfigMap because that one is consumed with `envFrom`, where a
     key named `connections.yaml` is not a legal env var name. */}}
{{- define "scarab.connectionsConfigMapName" -}}
{{- printf "%s-connections" (include "scarab.fullname" .) -}}
{{- end -}}

{{/* "true" when scarab.connections is in the values, an empty list included.
     Without it the server gets no file and changes nothing: values that lost
     the key must not hand every connection back to the UI. A value that is
     neither (`{}`, "", false) is a mistake, so it must not read as an empty
     list. */}}
{{- define "scarab.connectionsSet" -}}
{{- $connections := .Values.scarab.connections -}}
{{- if kindIs "slice" $connections -}}
true
{{- else if not (kindIs "invalid" $connections) -}}
{{- fail (printf "scarab.connections is a list with one entry for each connection, and not a %s. [] hands every connection back to the UI; leave the key out to change nothing" (kindOf $connections)) -}}
{{- end -}}
{{- end -}}

{{/* The file scarab.connections renders to, for the server and for the check
     before an upgrade. */}}
{{- define "scarab.connectionsFile" -}}
connections:
  {{- toYaml .Values.scarab.connections | nindent 2 }}
{{- end -}}

{{/* Directory the org settings the chart owns (ADR-0101) are projected into. */}}
{{- define "scarab.orgSettingsDir" -}}
/etc/scarab/org-settings
{{- end -}}

{{- define "scarab.orgSettingsPath" -}}
{{- printf "%s/org-settings.yaml" (include "scarab.orgSettingsDir" .) -}}
{{- end -}}

{{- define "scarab.orgSettingsConfigMapName" -}}
{{- printf "%s-org-settings" (include "scarab.fullname" .) -}}
{{- end -}}

{{/* "true" when scarab.orgSettings is in the values, an empty list included.
     Without it the server gets no file and changes nothing: values that lost
     the key must not hand every item back to the UI. A value that is neither
     (`{}`, "", false) is a mistake, so it must not read as an empty list. */}}
{{- define "scarab.orgSettingsSet" -}}
{{- $orgs := .Values.scarab.orgSettings -}}
{{- if kindIs "slice" $orgs -}}
true
{{- else if not (kindIs "invalid" $orgs) -}}
{{- fail (printf "scarab.orgSettings is a list with one entry for each org, [{org: acme, environments: [...]}], and not a %s. [] hands every item back to the UI; leave the key out to change nothing" (kindOf $orgs)) -}}
{{- end -}}
{{- end -}}

{{/* The file scarab.orgSettings renders to, for the server and for the check
     before an upgrade. The values are the server's own format, snake_case. */}}
{{- define "scarab.orgSettingsFile" -}}
org_settings:
  {{- toYaml .Values.scarab.orgSettings | nindent 2 }}
{{- end -}}

{{/* The name of the check before an upgrade (config-check.yaml) and of what
     it reads, short enough for the Pod's own suffix. */}}
{{- define "scarab.configCheckName" -}}
{{- printf "%s-config-check" (include "scarab.fullname" . | trunc 48 | trimSuffix "-") -}}
{{- end -}}

{{/* Directory the operator placement config (ADR-0055) is projected into. */}}
{{- define "scarab.placementDir" -}}
/etc/scarab/placement
{{- end -}}

{{/* Absolute path of the rendered placement config — the value of
     SCARAB_PLACEMENT_CONFIG_FILE and the file the ConfigMap is mounted as. One
     definition so the ConfigMap, the env var and the mount cannot disagree. */}}
{{- define "scarab.placementPath" -}}
{{- printf "%s/placement.yaml" (include "scarab.placementDir" .) -}}
{{- end -}}

{{/* Name of the ConfigMap holding the placement config. Separate from the main
     ConfigMap for the same reason as the connections one: that one is consumed
     with `envFrom`. */}}
{{- define "scarab.placementConfigMapName" -}}
{{- printf "%s-placement" (include "scarab.fullname" .) -}}
{{- end -}}

{{/* Is OAuth login (ADR-0049) configured at all? Emits a non-empty string when
     ANY of the login knobs is set, so a half-configured provider is caught by
     scarab.validateAuth instead of silently rendering nothing. */}}
{{/* The env var a named provider's client secret is injected as (ADR-0069). */}}
{{- define "scarab.providerSecretEnv" -}}
{{- printf "SCARAB_OAUTH_SECRET_%s" (. | upper | replace "-" "_") -}}
{{- end -}}

{{- define "scarab.oauthConfigured" -}}
{{- $o := .Values.scarab.oauth -}}
{{- if or $o.clientId $o.authorizeUrl $o.tokenUrl $o.userinfoUrl $o.issuer .Values.secrets.oauthClientSecret.name -}}
true
{{- end -}}
{{- end -}}

{{/* Authenticator sanity, evaluated at render time so a contradictory or partial
     login config fails `helm upgrade` with an operator-facing message rather
     than producing env the server refuses to boot under (ADR-0048). Included by
     the ConfigMap, which always renders. Emits nothing when the config is sane.

     Deliberately NOT checked here: "no authenticator at all". That case is the
     chart's default, the server owns the refusal (ConfigError::NoAuthenticator),
     and NOTES.txt warns about it — failing the render would break `helm lint`. */}}
{{- define "scarab.validateAuth" -}}
{{- $o := .Values.scarab.oauth -}}
{{- if include "scarab.oauthConfigured" . -}}
{{- $missing := list -}}
{{- if not $o.clientId -}}{{- $missing = append $missing "scarab.oauth.clientId" -}}{{- end -}}
{{- if not $o.authorizeUrl -}}{{- $missing = append $missing "scarab.oauth.authorizeUrl" -}}{{- end -}}
{{- if not $o.tokenUrl -}}{{- $missing = append $missing "scarab.oauth.tokenUrl" -}}{{- end -}}
{{- if not $o.userinfoUrl -}}{{- $missing = append $missing "scarab.oauth.userinfoUrl" -}}{{- end -}}
{{- if $missing -}}
{{- fail (printf "scarab: OAuth login is only partially configured — missing %s. scarab-server takes all five knobs or none and refuses to boot on a partial provider (ADR-0049); set the rest, or clear scarab.oauth entirely." (join ", " $missing)) -}}
{{- end -}}
{{- if not (or .Values.secrets.oauthClientSecret.name .Values.secrets.existingSecret) -}}
{{- fail "scarab: OAuth login is configured but no client secret can reach the Pod. Set secrets.oauthClientSecret.name to a Secret you manage out-of-band (key defaults to oauth-client-secret), or put a SCARAB_OAUTH_CLIENT_SECRET key in secrets.existingSecret. The client secret is never accepted as a plaintext chart value." -}}
{{- end -}}
{{- end -}}
{{- range .Values.scarab.oauth.providers -}}
{{- if not (and .id .clientId .authorizeUrl .tokenUrl .userinfoUrl) -}}
{{- fail (printf "scarab: scarab.oauth.providers entry `%s` needs id, clientId, authorizeUrl, tokenUrl and userinfoUrl (ADR-0069)." (default "<no id>" .id)) -}}
{{- end -}}
{{- if not (and .clientSecret .clientSecret.name) -}}
{{- fail (printf "scarab: scarab.oauth.providers entry `%s` needs clientSecret.name — a Secret you manage; the client secret is never a plaintext chart value." .id) -}}
{{- end -}}
{{- end -}}
{{- if or (include "scarab.oauthConfigured" .) .Values.scarab.oauth.providers -}}
{{- if .Values.scarab.devInsecure -}}
{{- fail "scarab: scarab.devInsecure=true AND scarab.oauth are both set — that is a contradiction, not a fallback: dev-insecure makes EVERY caller a synthetic Owner and would silently neuter the login you just configured. Pick one: clear scarab.devInsecure for real authn (ADR-0049), or clear scarab.oauth for a dev/eval install." -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* Name of the Secret holding sensitive env (existing or chart-managed). */}}
{{- define "scarab.secretName" -}}
{{- if .Values.secrets.existingSecret -}}
{{- .Values.secrets.existingSecret -}}
{{- else -}}
{{- include "scarab.fullname" . -}}
{{- end -}}
{{- end -}}

{{/* The keys of a Secret that say which database to use and how, space-separated:
     the URL, and every PG* variable sqlx 0.8 reads. */}}
{{- define "scarab.databaseSecretKeys" -}}
SCARAB_DATABASE_URL PGHOST PGHOSTADDR PGPORT PGUSER PGPASSWORD PGPASSFILE PGDATABASE PGSSLMODE PGSSLROOTCERT PGSSLCERT PGSSLKEY PGAPPNAME PGOPTIONS
{{- end -}}

{{/* The keys of the Secret (the chart's own or secrets.existingSecret) the
     Data Depot's Pod gets, and no other (git-bug 9615349), space-separated:
     its secrets, the object store settings an existingSecret may hold beside
     them, what the AWS and Postgres clients read by name, then
     workspace.extraSecretKeys. The chart cannot see which of them an
     existingSecret has, so each is an optional secretKeyRef. Without PGSSLMODE
     a `verify-full` becomes sqlx's default, `prefer`, which checks no
     certificate. AWS_REGION is not one: the Depot takes its region from
     SCARAB_S3_REGION, and a name listed here is in the Pod's spec even when
     the Secret lacks it, which keeps a cloud's identity webhook from setting
     it (git-bug ef5a57e). For the same reason the list never names
     AWS_ROLE_ARN or AWS_WEB_IDENTITY_TOKEN_FILE. Of the extra keys,
     the names the Pod sets itself are refused (one name twice in `env` fails
     the apply), and so are the server's: a SCARAB_* name the Depot does not
     read, and the credential of a forge connection. */}}
{{- define "scarab.depotSecretKeys" -}}
{{- $keys := list "SCARAB_WORKSPACE_TOKEN_SECRET" "SCARAB_S3_ACCESS_KEY" "SCARAB_S3_SECRET_KEY" "SCARAB_S3_BUCKET" "SCARAB_S3_ENDPOINT" "SCARAB_S3_REGION" "AWS_ACCESS_KEY_ID" "AWS_SECRET_ACCESS_KEY" "AWS_SESSION_TOKEN" -}}
{{- $keys = concat (splitList " " (include "scarab.databaseSecretKeys" .)) $keys -}}
{{- $extra := .Values.workspace.extraSecretKeys | default list -}}
{{- if not (kindIs "slice" $extra) -}}
{{- fail "workspace.extraSecretKeys is a list of key names, e.g. [AWS_ENDPOINT_URL_S3]" -}}
{{- end -}}
{{- $forge := list -}}
{{- range (.Values.scarab.connections | default list) -}}
{{- with (.credential | default dict).env -}}{{- $forge = append $forge . -}}{{- end -}}
{{- end -}}
{{- range $extra -}}
{{- if has . (list "SCARAB_ROLE" "SCARAB_ADDR" "SCARAB_WORKSPACE_DATA_DIR") -}}
{{- fail (printf "workspace.extraSecretKeys: the chart sets %s for the Data Depot itself" .) -}}
{{- end -}}
{{- if and (hasPrefix "SCARAB_" .) (not (regexMatch (include "scarab.depotExtraEnv" $) .)) -}}
{{- fail (printf "workspace.extraSecretKeys: the Data Depot does not read %s, and must not hold a secret of the server" .) -}}
{{- end -}}
{{- if has . $forge -}}
{{- fail (printf "workspace.extraSecretKeys: %s is the credential of a forge connection (scarab.connections), which only the server uses" .) -}}
{{- end -}}
{{- end -}}
{{- join " " (concat $keys $extra | uniq) -}}
{{- end -}}

{{/* The scarab.extraEnv names that reach the Data Depot, as a regular
     expression: its own settings (but the three its Pod sets), the logging
     filter, the allocator, and what the AWS, Postgres, TLS and HTTP clients
     read by name. Anything else is the server's, a forge token among them. */}}
{{- define "scarab.depotExtraEnv" -}}
^(SCARAB_(DATABASE_URL|OBJECT_DIR|LOG_FORMAT|S3_(BUCKET|ENDPOINT|REGION|ACCESS_KEY|SECRET_KEY)|CAS_CONCURRENCY|WORKSPACE_(TOKEN_SECRET|WARM_BUDGET_BYTES|WARM_MIN_FREE_INODES_PERCENT)|DEPOT_BLOB_AUTHZ)|RUST_[A-Z_]+|MALLOC_[A-Z_]+|GLIBC_TUNABLES|AWS_[A-Z0-9_]+|PG[A-Z]+|SSL_CERT_(FILE|DIR)|(HTTP|HTTPS|ALL|NO)_PROXY|(http|https|all|no)_proxy|TZ)$
{{- end -}}

{{/* Whether the values ask for the step Pod admission policy
     (admission-policy.yaml, git-bug 07f0de3), with the k8s executor.
     scarab.admissionPolicy.enabled is `auto` (default), `true` or `false`.
     `auto` is on unless scarab.createNamespace is false: that is the setting
     for an installer with rights in the release namespace only, and the
     policy and its binding are cluster-scoped objects such an installer
     cannot create. */}}
{{- define "scarab.admissionPolicyWanted" -}}
{{- $a := .Values.scarab.admissionPolicy | default dict -}}
{{- $enabled := toString (hasKey $a "enabled" | ternary $a.enabled "auto") -}}
{{- if not (has $enabled (list "auto" "true" "false")) -}}
{{- fail (printf "scarab.admissionPolicy.enabled is %q; it takes auto, true or false." $enabled) -}}
{{- end -}}
{{- if and (eq .Values.scarab.executor "k8s") (or (eq $enabled "true") (and (eq $enabled "auto") .Values.scarab.createNamespace)) -}}true{{- end -}}
{{- end -}}

{{/* Whether the step Pod admission policy renders: the values ask for it
     (above), and either the cluster serves admissionregistration.k8s.io/v1
     ValidatingAdmissionPolicy (Kubernetes 1.30+) or
     scarab.admissionPolicy.force is set. `helm template` without a cluster
     sees the API only with
     `--api-versions admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy`
     or `force`. */}}
{{- define "scarab.admissionPolicyRenders" -}}
{{- $a := .Values.scarab.admissionPolicy | default dict -}}
{{- if and (include "scarab.admissionPolicyWanted" .) (or $a.force (.Capabilities.APIVersions.Has "admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy")) -}}true{{- end -}}
{{- end -}}

{{/* Whether the chart closes the node metadata service to the Pods of Runs
     (networkpolicy-node-metadata.yaml): scarab.nodeMetadata.block, with the
     k8s executor. Fails the render on values that would leave the service
     open without saying so, and, when Helm can read the cluster, on a
     NetworkPolicy of the operator's that already limits what step Pods may
     reach: policies add up, so the chart's would open what it closes. */}}
{{- define "scarab.nodeMetadataBlocks" -}}
{{- if eq .Values.scarab.executor "k8s" -}}
{{- $m := .Values.scarab.nodeMetadata | default dict -}}
{{- $block := toString $m.block -}}
{{- if not (has $block (list "true" "false")) -}}
{{- fail (printf "scarab.nodeMetadata.block is %q; it takes true or false." $block) -}}
{{- end -}}
{{- if eq $block "true" -}}
{{- if not (and $m.addresses (kindIs "slice" $m.addresses)) -}}
{{- fail "scarab.nodeMetadata.addresses is not a list with an address in it, so scarab.nodeMetadata.block would close nothing. List the node metadata addresses of your cloud, or set block to false." -}}
{{- end -}}
{{- range $m.addresses -}}
{{- if not (contains "/" (toString .)) -}}
{{- fail (printf "scarab.nodeMetadata.addresses: %q is not a CIDR; write one address as `<address>/32` (`/128` for IPv6)." (toString .)) -}}
{{- end -}}
{{- end -}}
{{- if and $m.allowedOrgs (not (kindIs "slice" $m.allowedOrgs)) -}}
{{- fail "scarab.nodeMetadata.allowedOrgs is a list of org names." -}}
{{- end -}}
{{- $ns := include "scarab.execNamespace" . -}}
{{- $own := printf "%s-node-metadata" (include "scarab.fullname" .) -}}
{{- $found := lookup "networking.k8s.io/v1" "NetworkPolicy" $ns "" -}}
{{- range $p := ($found.items | default list) -}}
{{- $sel := $p.spec.podSelector | default dict -}}
{{- $labels := $sel.matchLabels | default dict -}}
{{- $selects := or (and (not $labels) (not $sel.matchExpressions)) (eq (toString (get $labels "app.kubernetes.io/managed-by")) "scarab") -}}
{{- if and (has "Egress" ($p.spec.policyTypes | default list)) $selects (not (hasPrefix $own $p.metadata.name)) -}}
{{- fail (printf "NetworkPolicy %s in namespace %s already sets what step Pods may reach. Kubernetes adds policies up, so the one scarab.nodeMetadata.block renders would open every address but the node metadata ones to them. Keep yours: check that it does not allow the addresses in scarab.nodeMetadata.addresses, and set scarab.nodeMetadata.block to false." $p.metadata.name $ns) -}}
{{- end -}}
{{- end -}}
true
{{- end -}}
{{- end -}}
{{- end -}}

{{/* Every IPv6 address except the CIDRs given (a list), as a JSON list of the
     fewest CIDRs that cover them: `["::/0"]` for an empty list.

     It is here for networkpolicy-node-metadata.yaml, which must not write an
     IPv6 `except`. On an IPv4 cluster the AWS network policy agent skips an
     IPv6 `cidr` but not the entries of its `except` (read in v1.2.7; v1.6.0
     skips both): the kernel refuses them, the agent stops partway, and step
     Pods lose addresses the policy allows, DNS among them. That agent knows an
     IPv6 CIDR by the `::` in its text, so every CIDR here has one.

     An address is a string of 128 bits here. For a closed CIDR of n bits, what
     stays open is, for each of its first n bits, the CIDR that agrees up to
     that bit and differs in it, less what another closed CIDR covers. */}}
{{- define "scarab.ipv6Except" -}}
{{- $bits := dict -}}{{- $digit := dict -}}
{{- range $i, $d := splitList "" "0123456789abcdef" -}}
{{- $b := printf "%04b" $i -}}{{- $_ := set $bits $d $b -}}{{- $_ := set $digit $b $d -}}
{{- end -}}
{{- $closed := list -}}
{{- range $cidr := . -}}
{{- $bad := printf "scarab.nodeMetadata.addresses: %q is not an IPv6 CIDR such as fd00:ec2::254/128." $cidr -}}
{{- $parts := splitList "/" (lower $cidr) -}}
{{- $written := first $parts -}}
{{- /* The last 32 bits may be written as IPv4: 64:ff9b::169.254.169.254. */ -}}
{{- $octet := "(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])" -}}
{{- with regexFind (printf ":%s([.]%s){3}$" $octet $octet) $written -}}
{{- $o := splitList "." (trimPrefix ":" .) -}}
{{- $written = printf "%s:%x:%x" (trimSuffix . $written) (add (mul 256 (atoi (index $o 0))) (atoi (index $o 1))) (add (mul 256 (atoi (index $o 2))) (atoi (index $o 3))) -}}
{{- end -}}
{{- $halves := splitList "::" $written -}}
{{- if or (ne (len $parts) 2) (gt (len $halves) 2) (not (regexMatch "^([0-9]|[1-9][0-9]|1[01][0-9]|12[0-8])$" (last $parts))) -}}{{- fail $bad -}}{{- end -}}
{{- $head := list -}}{{- with first $halves -}}{{- $head = splitList ":" . -}}{{- end -}}
{{- $tail := list -}}{{- if eq (len $halves) 2 -}}{{- with last $halves -}}{{- $tail = splitList ":" . -}}{{- end -}}{{- end -}}
{{- $left := int (sub 8 (len (concat $head $tail))) -}}
{{- if or (lt $left 0) (ne (gt $left 0) (eq (len $halves) 2)) -}}{{- fail $bad -}}{{- end -}}
{{- $address := "" -}}
{{- range $group := concat $head (splitList "" (repeat $left "0")) $tail -}}
{{- if not (regexMatch "^[0-9a-f]{1,4}$" $group) -}}{{- fail $bad -}}{{- end -}}
{{- range $d := splitList "" (printf "%s%s" (repeat (int (sub 4 (len $group))) "0") $group) -}}{{- $address = printf "%s%s" $address (get $bits $d) -}}{{- end -}}
{{- end -}}
{{- $prefix := trunc (atoi (last $parts)) $address -}}
{{- /* Networks read ::ffff:0:0/96 as IPv4, so ranges around an address in it
       would open IPv4 addresses that another entry closes. */ -}}
{{- if hasPrefix (printf "%s1111111111111111" (repeat 80 "0")) $prefix -}}
{{- fail (printf "scarab.nodeMetadata.addresses: %q is an IPv4 address written as IPv6. List it as IPv4, such as 169.254.169.254/32." $cidr) -}}
{{- end -}}
{{- $closed = append $closed $prefix -}}
{{- end -}}
{{- $open := list -}}
{{- if not $closed -}}{{- $open = list "" -}}{{- end -}}
{{- range $c := $closed -}}
{{- range $i := until (len $c) -}}
{{- $o := printf "%s%s" (trunc $i $c) (ternary "1" "0" (eq (substr $i (int (add1 $i)) $c) "0")) -}}
{{- $apart := not (has $o $open) -}}
{{- range $other := $closed -}}{{- if or (hasPrefix $other $o) (hasPrefix $o $other) -}}{{- $apart = false -}}{{- end -}}{{- end -}}
{{- if $apart -}}{{- $open = append $open $o -}}{{- end -}}
{{- end -}}
{{- end -}}
{{- $cidrs := list -}}
{{- range $o := $open -}}
{{- $address := printf "%s%s" $o (repeat (int (sub 128 (len $o))) "0") -}}
{{- $text := ":" -}}
{{- range $g := until 8 -}}
{{- $group := "" -}}
{{- range $d := until 4 -}}{{- $at := int (add (mul $g 16) (mul $d 4)) -}}{{- $group = printf "%s%s" $group (get $digit (substr $at (int (add $at 4)) $address)) -}}{{- end -}}
{{- $text = printf "%s%s:" $text (regexReplaceAll "^0{1,3}" $group "") -}}
{{- end -}}
{{- /* The first of the longest runs of zero groups becomes `::`. A run of one
       counts too, for the agent above; Kubernetes reads both spellings. */ -}}
{{- $short := "" -}}
{{- range $run := untilStep 8 0 -1 -}}
{{- $zeros := printf ":%s" (repeat $run "0:") -}}
{{- if and (not $short) (contains $zeros $text) -}}
{{- $around := splitn $zeros 2 $text -}}
{{- $short = printf "%s::%s" (trimPrefix ":" $around._0) (trimSuffix ":" $around._1) -}}
{{- end -}}
{{- end -}}
{{- if not $short -}}
{{- fail (printf "scarab.nodeMetadata.addresses: %s closes fewer addresses than a /112 and has no group of zeros in it. The policy cannot be written so that every network reads it the same way. Close the /112 that holds it." (join ", " $)) -}}
{{- end -}}
{{- $cidrs = append $cidrs (printf "%s/%d" $short (len $o)) -}}
{{- end -}}
{{- toJson $cidrs -}}
{{- end -}}

{{/* The placement config's Pod fragments, as JSON [{"where": ..., "spec":
     {...}}]: the baseline and each profile's `k8s`. */}}
{{- define "scarab.placementFragments" -}}
{{- $placement := .Values.scarab.placement | default dict -}}
{{- $fragments := list -}}
{{- with $placement.baseline }}{{- $fragments = append $fragments (dict "where" "the baseline" "spec" (.spec | default dict)) -}}{{- end -}}
{{- range $p := $placement.profiles }}{{- with $p.k8s }}{{- $fragments = append $fragments (dict "where" (printf "profile %q" (toString $p.name)) "spec" (.spec | default dict)) -}}{{- end -}}{{- end -}}
{{- toJson $fragments -}}
{{- end -}}

{{/* The ServiceAccounts and Secrets the step Pod admission policy allows
     besides a Pod's own per-Pod Secrets, as JSON {"serviceAccounts": [...],
     "secrets": [...]}: `default` (the ServiceAccount of a step Pod that names
     none), what the placement config (the baseline and each profile's `k8s`)
     puts on step Pods, and scarab.admissionPolicy.allowServiceAccounts and
     .allowSecrets, for names the chart cannot see (a placement file mounted
     another way). The policy allows them on any step Pod: it cannot tell
     which profile a Pod was placed with. */}}
{{- define "scarab.admissionPolicyAllowed" -}}
{{- $a := .Values.scarab.admissionPolicy | default dict -}}
{{- $sas := concat (list "default") ($a.allowServiceAccounts | default list) -}}
{{- $secrets := $a.allowSecrets | default list -}}
{{- range $fragment := include "scarab.placementFragments" . | fromJsonArray -}}
{{- $spec := $fragment.spec -}}
{{- with $spec.serviceAccountName }}{{- $sas = append $sas . -}}{{- end -}}
{{- with $spec.serviceAccount }}{{- $sas = append $sas . -}}{{- end -}}
{{- range $v := $spec.volumes -}}
{{- if $v.secret }}{{- with $v.secret.secretName }}{{- $secrets = append $secrets . -}}{{- end -}}{{- end -}}
{{- if $v.projected -}}
{{- range $s := $v.projected.sources -}}
{{- if $s.secret }}{{- with $s.secret.name }}{{- $secrets = append $secrets . -}}{{- end -}}{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- range $c := concat ($spec.containers | default list) ($spec.initContainers | default list) -}}
{{- range $e := $c.env -}}
{{- if and $e.valueFrom $e.valueFrom.secretKeyRef }}{{- with $e.valueFrom.secretKeyRef.name }}{{- $secrets = append $secrets . -}}{{- end -}}{{- end -}}
{{- end -}}
{{- range $f := $c.envFrom -}}
{{- if $f.secretRef }}{{- with $f.secretRef.name }}{{- $secrets = append $secrets . -}}{{- end -}}{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- dict "serviceAccounts" ($sas | uniq) "secrets" ($secrets | uniq) | toJson -}}
{{- end -}}

{{/* Refuse, at render time, values under which the step Pod admission policy
     would refuse every step Pod placement puts a host field on, or would let
     a step Pod run as the server's own ServiceAccount. Included by
     admission-policy.yaml, so it runs only when the policy renders. */}}
{{- define "scarab.validateAdmissionPolicy" -}}
{{- $uses := list -}}
{{- range $fragment := include "scarab.placementFragments" . | fromJsonArray -}}
{{- $spec := $fragment.spec -}}
{{- $fields := list -}}
{{- range $v := $spec.volumes }}{{- if $v.hostPath }}{{- $fields = append $fields (printf "hostPath volume %q" $v.name) -}}{{- end -}}{{- end -}}
{{- range $f := list "hostNetwork" "hostPID" "hostIPC" }}{{- if get $spec $f }}{{- $fields = append $fields $f -}}{{- end -}}{{- end -}}
{{- if $fields }}{{- $uses = append $uses (printf "%s (%s)" $fragment.where (join ", " $fields)) -}}{{- end -}}
{{- end -}}
{{- if $uses -}}
{{- fail (printf "scarab.placement: %s asks for what the step Pod admission policy refuses, so every step Pod placed with it would fail. Remove the field from the placement config, or set scarab.admissionPolicy.enabled=false to leave the policy out." (join "; " $uses)) -}}
{{- end -}}
{{- $serverSa := include "scarab.serviceAccountName" . -}}
{{- if and (eq (include "scarab.execNamespace" .) .Release.Namespace) (has $serverSa (include "scarab.admissionPolicyAllowed" . | fromJson).serviceAccounts) -}}
{{- fail (printf "scarab: step Pods run in the release namespace %q, where the server's ServiceAccount is %q, and the step Pod admission policy allows step Pods to run as %q (a step Pod that names none runs as `default`; a placement profile or scarab.admissionPolicy.allowServiceAccounts can name others). A step Pod could then run as the server. Give the server its own ServiceAccount (serviceAccount.create=true, or serviceAccount.name), run step Pods in another namespace (scarab.namespace), or set scarab.admissionPolicy.enabled=false." .Release.Namespace $serverSa $serverSa) -}}
{{- end -}}
{{- end -}}

{{/* What the server reads: its environment, its volume mounts and its volumes.
     For the server and for the check of the Data Depot (depot-verify.yaml),
     which starts with the server's configuration. */}}
{{- define "scarab.serverEnv" -}}
# Plain config from the ConfigMap; sensitive vars from the Secret.
# A missing Secret key simply leaves the env var unset.
envFrom:
  - configMapRef:
      name: {{ include "scarab.fullname" . }}
  - secretRef:
      name: {{ include "scarab.secretName" . }}
      optional: true
{{- if or .Values.secrets.oauthClientSecret.name .Values.scarab.oauth.providers }}
# OAuth client secrets (ADR-0049, ADR-0069) come from Secrets you
# manage out-of-band, by reference — they never pass through Helm
# values. An explicit `env` entry wins over the `envFrom` above, so
# this also overrides any same-named key in the referenced Secret.
env:
  {{- if .Values.secrets.oauthClientSecret.name }}
  - name: SCARAB_OAUTH_CLIENT_SECRET
    valueFrom:
      secretKeyRef:
        name: {{ .Values.secrets.oauthClientSecret.name | quote }}
        key: {{ .Values.secrets.oauthClientSecret.key | quote }}
  {{- end }}
  {{- range .Values.scarab.oauth.providers }}
  - name: {{ include "scarab.providerSecretEnv" .id }}
    valueFrom:
      secretKeyRef:
        name: {{ .clientSecret.name | quote }}
        key: {{ default "client-secret" .clientSecret.key | quote }}
  {{- end }}
{{- end }}
{{- end -}}

{{- define "scarab.serverVolumeMounts" -}}
# Writable scratch for the local object-store fallback + any temp
# files, since the root filesystem is read-only. Unused when S3 is set.
- name: scratch
  mountPath: /home/scarab/.scarab
# Writable /tmp: with readOnlyRootFilesystem the executor's post-step
# settle (tar the step's /workspace out, unpack into a tempdir before
# CAS ingest) would hit EROFS on the default TMPDIR and dead-letter
# the run. A dedicated emptyDir keeps /tmp writable.
- name: tmp
  mountPath: /tmp
{{- if .Values.secrets.githubAppPemSecret.name }}
# GitHub App private key projected from a Secret you manage
# out-of-band (enh 245a99c) — SCARAB_GITHUB_APP_PEM_FILE points at
# the file inside. Read at boot; a bad path fails the boot loudly.
- name: github-app-pem
  mountPath: {{ include "scarab.githubAppPemDir" . | quote }}
  readOnly: true
{{- end }}
{{- if include "scarab.cloudIdentityConfigured" . }}
# The cloud identity signing keys (ADR-0090), from a Secret you
# manage. Read at boot; a missing file or a bad key fails the boot.
- name: cloud-identity-keys
  mountPath: {{ include "scarab.cloudIdentityDir" . | quote }}
  readOnly: true
{{- end }}
{{- if include "scarab.connectionsSet" . }}
# The declarative connections block (ADR-0060 part D) —
# SCARAB_CONNECTIONS_FILE points at the file inside. Read at boot; a
# bad path or an invalid entry fails the boot loudly.
- name: connections
  mountPath: {{ include "scarab.connectionsDir" . | quote }}
  readOnly: true
{{- end }}
{{- if include "scarab.orgSettingsSet" . }}
# The Environments and Policies this chart owns (ADR-0101) —
# SCARAB_ORG_SETTINGS_FILE points at the file inside. An invalid
# entry, or one that clashes with the UI, refuses the start.
- name: org-settings
  mountPath: {{ include "scarab.orgSettingsDir" . | quote }}
  readOnly: true
{{- end }}
{{- if .Values.scarab.placement }}
# Operator placement config (ADR-0055) —
# SCARAB_PLACEMENT_CONFIG_FILE points at the file inside.
- name: placement
  mountPath: {{ include "scarab.placementDir" . | quote }}
  readOnly: true
{{- end }}
{{- with .Values.extraVolumeMounts }}
{{- toYaml . | nindent 0 }}
{{- end }}
{{- end -}}

{{- define "scarab.serverVolumes" -}}
- name: scratch
  emptyDir: {}
- name: tmp
  emptyDir: {}
{{- if .Values.secrets.githubAppPemSecret.name }}
- name: github-app-pem
  secret:
    secretName: {{ .Values.secrets.githubAppPemSecret.name | quote }}
    items:
      - key: {{ .Values.secrets.githubAppPemSecret.key | quote }}
        path: {{ .Values.secrets.githubAppPemSecret.key | quote }}
    # Group-readable only: Secret files are owned root:fsGroup, and the
    # container runs as the unprivileged podSecurityContext.fsGroup.
    defaultMode: 0440
{{- end }}
{{- if include "scarab.cloudIdentityConfigured" . }}
- name: cloud-identity-keys
  secret:
    secretName: {{ .Values.scarab.cloudIdentity.keysSecret | quote }}
    items:
      - key: token-key.pem
        path: token-key.pem
      - key: ca.pem
        path: ca.pem
      - key: ca-key.pem
        path: ca-key.pem
    # Group-readable only, as the GitHub App key above.
    defaultMode: 0440
{{- end }}
{{- if include "scarab.connectionsSet" . }}
- name: connections
  configMap:
    name: {{ include "scarab.connectionsConfigMapName" . }}
{{- end }}
{{- if include "scarab.orgSettingsSet" . }}
- name: org-settings
  configMap:
    name: {{ include "scarab.orgSettingsConfigMapName" . }}
{{- end }}
{{- if .Values.scarab.placement }}
- name: placement
  configMap:
    name: {{ include "scarab.placementConfigMapName" . }}
{{- end }}
{{- with .Values.extraVolumes }}
{{- toYaml . | nindent 0 }}
{{- end }}
{{- end -}}

{{/* The Pod of a `scarab-server depot` command, as a template of its own because
     the Job's name is made from it. Takes root, job (the last part of the
     names), args (after `depot`) and values (podAnnotations, resources). */}}
{{- define "scarab.depotJobPod" -}}
{{- $root := .root -}}
metadata:
  {{- with .values.podAnnotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  labels:
    app.kubernetes.io/name: {{ include "scarab.name" $root | trunc 42 | trimSuffix "-" }}-{{ .job }}
    app.kubernetes.io/instance: {{ $root.Release.Name }}
spec:
  restartPolicy: Never
  # The server's account, for a bucket that is reached through a cloud role.
  # The command does not talk to Kubernetes.
  serviceAccountName: {{ include "scarab.serviceAccountName" $root }}
  automountServiceAccountToken: false
  {{- with $root.Values.imagePullSecrets }}
  imagePullSecrets:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  securityContext:
    {{- toYaml $root.Values.podSecurityContext | nindent 4 }}
  containers:
    - name: {{ .job }}
      image: "{{ $root.Values.image.repository }}:{{ $root.Values.image.tag | default $root.Chart.AppVersion }}"
      imagePullPolicy: {{ $root.Values.image.pullPolicy }}
      {{- with $root.Values.command }}
      command:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      args:
        {{- /* The server's own flags are part of its configuration. */}}
        {{- with $root.Values.args }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
        - depot
        {{- toYaml .args | nindent 8 }}
      securityContext:
        {{- toYaml $root.Values.securityContext | nindent 8 }}
      terminationMessagePolicy: FallbackToLogsOnError
      {{- include "scarab.serverEnv" $root | nindent 6 }}
      {{- with .values.resources }}
      resources:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      volumeMounts:
        {{- include "scarab.serverVolumeMounts" $root | nindent 8 }}
  volumes:
    {{- include "scarab.serverVolumes" $root | nindent 4 }}
  {{- with $root.Values.nodeSelector }}
  nodeSelector:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- /* Not podAntiAffinity: it keeps servers apart, and this is none. */}}
  {{- with omit ($root.Values.affinity | default dict) "podAntiAffinity" }}
  affinity:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $root.Values.tolerations }}
  tolerations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
{{- end -}}

{{/* The Pod of the check of the Data Depot. */}}
{{- define "scarab.depotVerifyPod" -}}
{{- $verify := .Values.depotVerify -}}
{{- $args := list "verify" -}}
{{- with $verify.maxMbps -}}
{{- $args = append $args (printf "--max-mbps=%d" (int64 .)) -}}
{{- end -}}
{{- /* 0 is a limit: the check then says only how much there is to read. */ -}}
{{- if not (has (toString $verify.limit) (list "" "<nil>")) -}}
{{- $args = append $args (printf "--limit=%d" (int64 $verify.limit)) -}}
{{- end -}}
{{- with $verify.after -}}
{{- $args = append $args (printf "--after=%s" .) -}}
{{- end -}}
{{- include "scarab.depotJobPod" (dict "root" . "job" "depot-verify" "args" $args "values" $verify) -}}
{{- end -}}

{{/* depotRepairRecords.mode as written; empty when it is off. YAML reads an unquoted
     `off` as a boolean. `--reuse-values` from a chart without
     depotRepairRecords leaves it nil. */}}
{{- define "scarab.depotRepairRecordsMode" -}}
{{- $mode := (.Values.depotRepairRecords | default dict).mode -}}
{{- if kindIs "bool" $mode -}}
{{- $mode = ternary "on" "off" $mode -}}
{{- end -}}
{{- if not (has (toString $mode) (list "" "<nil>" "off" "trim-report" "trim" "exact-report" "exact")) -}}
{{- fail (printf "depotRepairRecords.mode is %q: it takes off, trim-report, trim, exact-report or exact" (toString $mode)) -}}
{{- end -}}
{{- if not (has (toString $mode) (list "" "<nil>" "off")) -}}
{{- $mode -}}
{{- end -}}
{{- end -}}

{{/* A number of megabytes in depotRepairRecords, as digits; empty when it is not set.
     Dict: repair (.Values.depotRepairRecords), key. Not `int64` alone: it reads
     "3GB" as 0. A number in a values file reaches this as a float. */}}
{{- define "scarab.depotRepairRecordsMb" -}}
{{- $value := get .repair .key -}}
{{- if not (has (toString $value) (list "" "<nil>")) -}}
{{- $digits := toString $value -}}
{{- if and (kindIs "float64" $value) (eq (floor $value) $value) -}}
{{- $digits = printf "%.0f" $value -}}
{{- end -}}
{{- if not (regexMatch "^[1-9][0-9]{0,8}$" $digits) -}}
{{- fail (printf "depotRepairRecords.%s is %q: it takes a whole number of megabytes, such as 3000, without a unit" .key (toString $value)) -}}
{{- end -}}
{{- $digits -}}
{{- end -}}
{{- end -}}

{{/* The Pod that repairs the Data Depot's records. */}}
{{- define "scarab.depotRepairRecordsPod" -}}
{{- $repair := .Values.depotRepairRecords -}}
{{- $mode := include "scarab.depotRepairRecordsMode" . -}}
{{- $args := list "repair-records" (printf "--mode=%s" $mode) -}}
{{- with include "scarab.depotRepairRecordsMb" (dict "repair" $repair "key" "maxWalMb") -}}
{{- $args = append $args (printf "--max-wal-mb=%s" .) -}}
{{- end -}}
{{- $free := include "scarab.depotRepairRecordsMb" (dict "repair" $repair "key" "freeDiskMb") -}}
{{- if hasPrefix "exact" $mode -}}
{{- with include "scarab.depotRepairRecordsMb" (dict "repair" $repair "key" "maxMbps") -}}
{{- $args = append $args (printf "--max-mbps=%s" .) -}}
{{- end -}}
{{- end -}}
{{- if and (eq $mode "exact") (not (has (include "scarab.depotExpiry" .) (list "report" "off"))) -}}
{{- fail "depotRepairRecords.mode is exact: set retention.depotExpiry to report. Otherwise old outputs are deleted as soon as it is done, before you have checked the result and saved the rows for the way back" -}}
{{- end -}}
{{- if has $mode (list "trim" "exact") -}}
{{- $version := .Values.image.tag | default .Chart.AppVersion | toString -}}
{{- $for := $repair.forVersion | default "" | toString -}}
{{- if ne $for $version -}}
{{- fail (printf "depotRepairRecords.mode is %s for the version %q (depotRepairRecords.forVersion), and this chart runs %q. If it is done, set depotRepairRecords.mode to off. If you want it now, look at the free disk and at the connected servers again, and set depotRepairRecords.forVersion to %q" $mode $for $version $version) -}}
{{- end -}}
{{- if not $free -}}
{{- fail (printf "depotRepairRecords.mode is %s: set depotRepairRecords.freeDiskMb to the megabytes that are free on the database's volume with pg_wal. Postgres does not tell, and the command does not guess" $mode) -}}
{{- end -}}
{{- $args = append $args (printf "--free-disk-mb=%s" $free) -}}
{{- if $repair.serversChecked -}}
{{- $args = append $args "--servers-checked" -}}
{{- end -}}
{{- end -}}
{{- include "scarab.depotJobPod" (dict "root" . "job" "depot-repair-records" "args" $args "values" $repair) -}}
{{- end -}}
