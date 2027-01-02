#!/usr/bin/env bash
# Assert what the chart renders for login, under the values a login-on
# install uses (the dogfood stack's shape: named providers, a UI URL that is
# not the public URL, no dev-insecure).
#
#   1. scarab.uiUrl reaches the ConfigMap as SCARAB_UI_URL, and nothing named
#      SCARAB_UI_URL renders when it is empty (the server then uses the
#      public URL).
#   2. Each scarab.oauth.providers entry's client secret reaches the server
#      Deployment. The Depot gets none (14).
#   3. The step namespace. Default values: `<release namespace>-steps`, a
#      Namespace kept on uninstall, the executor's Role and RoleBinding in it
#      bound to the server's ServiceAccount in the release namespace, and
#      SCARAB_NAMESPACE naming it. rbac.create=false, createNamespace=false
#      and executor=local each fall back to the release namespace with no
#      Namespace; an explicit scarab.namespace is used as given with no
#      Namespace; a derived name over 63 characters fails the render.
#   4. scarab.placement.author_overlay and allow_privileged_on_shared_nodes
#      reach the placement ConfigMap, and so does a profile's `only_for`. The
#      render fails on each mistake in a `privileged_only` profile or an
#      `only_for` the server refuses to start with.
#   5. The step Pod admission policy (git-bug 07f0de3). It renders when the
#      cluster serves admissionregistration.k8s.io/v1 ValidatingAdmissionPolicy
#      (here: --api-versions) or scarab.admissionPolicy.force is set, and not
#      otherwise, nor when disabled or with the local executor. Its binding
#      selects the step namespace in both modes (`<release namespace>-steps`
#      and scarab.namespace = the release namespace), it matches the server's
#      ServiceAccount, and its allowed ServiceAccounts and Secrets carry what
#      the placement profiles name and scarab.admissionPolicy.allow* lists.
#      `enabled: auto` (default) is off when scarab.createNamespace is false
#      (a namespace-only installer cannot create cluster-scoped objects) and
#      on when set to true. The render fails when the placement config asks
#      for a host field, when step Pods share the release namespace with a
#      server whose ServiceAccount the policy allows, and on an `enabled`
#      that is not auto, true or false.
#   6. The server's startupProbe (/livez, 30 minutes by default), so a long
#      migration before the server listens is not killed by liveness.
#   7. retention.webhookDeliveryDays reaches the ConfigMap, 30 by default,
#      and 0 renders as "0" (not dropped for the default), so the server's
#      start check refuses it. The same for retention.signInDays and
#      retention.runDays, 400 by default.
#      retention.depotExpiry reaches it as written, an unquoted on or off
#      (a boolean in YAML 1.1) as that word, and an empty one renders nothing,
#      so the server's default counts. Another word fails the render.
#      retention.runExpiry the same, and it fails the render with `on` too.
#      The events.webhook settings reach it and its key only the Secret; an
#      address without a key, and a key beside existingSecret, fail the render.
#   8. plugins.tolerations / plugins.nodeSelector reach the ConfigMap as one
#      SCARAB_PLUGIN_PLACEMENT JSON value (git-bug 1b8202c), a number kept a
#      number, and nothing renders when both are empty.
#   9. scarab.cloudIdentity (ADR-0090): the issuer and the three key file
#      paths reach the ConfigMap, and the server mounts the three files from
#      keysSecret read-only; nothing renders with neither value. Half a
#      config and an issuer that is not https:// fail the render. A value of
#      the removed per-step OIDC issuer renders nothing and the install notes
#      name it. scarab.credentialServerImage reaches the ConfigMap as
#      SCARAB_CREDENTIAL_SERVER_IMAGE, with or without scarab.cloudIdentity;
#      empty, it is the image at the chart's appVersion.
#  10. A provider's `login` (issue 308): `login: false` reaches
#      SCARAB_OAUTH_PROVIDERS as "login":false, and an entry without it
#      renders no `login` key (the server's default, true).
#  11. scarab.sidecarImage, workspace.fetcherImage and
#      scarab.credentialServerImage (git-bug 6daae1d): empty, the helper
#      images take the server image's tag (image.tag, else the chart's
#      appVersion), never a floating :edge, and without a digest image.tag
#      carries (the server's own); a set value wins.
#  12. workspace.warmMinFreeInodesPercent: 0 renders "0", and null or ""
#      render nothing (never "<nil>", which the Depot refuses).
#  13. scarab.nodeMetadata (git-bug dc03e80). By default one NetworkPolicy in
#      the step namespace selects the Pods of Runs and allows every address
#      but the listed ones, with no IPv6 `except`; `block: false` renders
#      none; allowedOrgs adds one
#      that selects the label the server puts on those orgs' Pods. The
#      ConfigMap tells the server which. The local executor renders neither.
#
#  14. The Depot Pod's environment (git-bug 9615349). With every secret and
#      server setting the chart takes, for the chart's own Secret and for
#      secrets.existingSecret, the StatefulSet reads no Secret whole, mounts
#      none, and gets only optional references to the keys listed in 14, its
#      own ConfigMap, and no SCARAB_* name outside DEPOT_SETTINGS
#      (crates/scarab-server/src/base/config/depot_settings.rs). Every
#      DEPOT_SETTINGS name can reach it. workspace.extraSecretKeys adds a key,
#      and refuses what only the server uses.
#      A setting of the server alone does not change the Pod template, so it
#      does not restart the Depot; the Depot's own secrets do.
#  15. scarab.orgSettings (ADR-0101). Without it: no hook, no file and no path,
#      so the server changes nothing. With []: no hook, and a file with an
#      empty list, which hands the last items back. The same holds for the file
#      of scarab.connections. With entries the server reads the file, a change of it alone changes
#      the server's Pod template, and the check before an upgrade renders as
#      `pre-upgrade` hooks only. The check reads the same bytes as the server,
#      from objects that are hooks themselves and come first; it carries none
#      of the labels a Service selects, no ServiceAccount and no token; it
#      gets the database settings of the Secret and nothing else, from the
#      chart's values or by optional references into secrets.existingSecret;
#      a volume that does not exist yet does not hold it up, and a claim is
#      left out. configCheck.enabled=false leaves it out.
#  16. depotVerify, the check of the Data Depot. Off by default. On, one Job
#      that runs once, with the server's image, command, flags, environment,
#      volumes, mounts and ServiceAccount, no token, its own memory limit, and
#      none of the labels a Service selects. Its options reach the command, a
#      limit of 0 too. A new option gives the Job another name (a Job cannot be
#      changed); an unrelated value and an upgrade keep the name, so a check
#      that runs goes on. The server's Pod template does not change, so it does
#      not restart.
#  17. depotRepairRecords, the Job that makes the Depot's records small again,
#      and then exact. Off by default, and with null. Each mode reaches the
#      command; `trim` and `exact` without the free disk space or for another
#      version, `exact` while expiry deletes, and any other word fail the
#      render. So does retention.depotExpiry=on beside this Job or that of 16.
#      The Job's name and its Pod's label have at most 63 characters. The
#      server's Pod template does not change.
#  18. prometheusRule. Off by default. On, every alert looks at the targets of
#      the chart's ServiceMonitor or at prometheusRule.selector, and without
#      either the render fails. The alerts about events need a webhook's
#      address, or an existing Secret that can hold one. A rule can be turned
#      off, and with the values of an older chart each is on.
#  19. metrics.port. Without it: no setting, no port and no Service of its
#      own, also with the values of an older chart. With it the server listens
#      there, one ClusterIP Service has the port and the main one does not, the
#      ServiceMonitor reads it under the same job name, and the NetworkPolicy
#      that plugins bring lets it in. Another port of the Pod fails the render.
#      With a ServiceMonitor the Depot has one too, which reads each of its
#      replicas once.
#
# Run by `just check all`. Usage: scripts/chart_render_check.sh [chart-dir]
# (needs helm, yq v4 and python3).
set -euo pipefail

chart=${1:-deploy/helm/scarab}
fail() { echo "chart_render_check: $*" >&2; exit 1; }

login=(
  --set secrets.workspaceTokenSecret=x
  --set scarab.publicUrl=https://ci.example.com
  --set scarab.uiUrl=http://localhost:8080
  --set-json 'scarab.oauth.owners=["github:alice"]'
  --set-json 'scarab.oauth.providers=[{"id":"github","name":"GitHub","clientId":"Iv1.x","authorizeUrl":"https://github.com/login/oauth/authorize","tokenUrl":"https://github.com/login/oauth/access_token","userinfoUrl":"https://api.github.com/user","forgeUrl":"https://api.github.com","clientSecret":{"name":"scarab-oauth-github","key":"client-secret"}},{"id":"my-idp","clientId":"c","authorizeUrl":"https://idp.example/a","tokenUrl":"https://idp.example/t","userinfoUrl":"https://idp.example/u","clientSecret":{"name":"idp"}}]'
)
out=$(helm template t "$chart" "${login[@]}")

# 1. The UI URL.
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_UI_URL' <<<"$out")
[ "$got" = "http://localhost:8080" ] || fail "SCARAB_UI_URL is '$got', want http://localhost:8080"
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_PUBLIC_URL' <<<"$out")
[ "$got" = "https://ci.example.com" ] || fail "SCARAB_PUBLIC_URL is '$got', want https://ci.example.com"
plain=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x)
[ "$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data | has("SCARAB_UI_URL")' <<<"$plain")" = false ] \
  || fail "SCARAB_UI_URL renders with scarab.uiUrl empty"

# 1b. What signing in lets a person read: nothing without a role by default, also
#     when a values file empties the key, and any word but the two fails the
#     render and names both.
reads() {
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_SIGN_IN_READS' \
    <<<"$(helm template t "$chart" "${login[@]}" "$@")"
}
[ "$(reads)" = roles ] || fail "SCARAB_SIGN_IN_READS is '$(reads)' by default, want roles"
got=$(reads --set "scarab.oauth.signInReads=null")
[ "$got" = roles ] || fail "scarab.oauth.signInReads=null renders '$got', want roles"
for value in everyone roles; do
  got=$(reads --set "scarab.oauth.signInReads=$value")
  [ "$got" = "$value" ] || fail "scarab.oauth.signInReads=$value renders '$got'"
done
for bad in role Everyone false; do
  if said=$(helm template t "$chart" "${login[@]}" --set "scarab.oauth.signInReads=$bad" 2>&1); then
    fail "scarab.oauth.signInReads=$bad rendered; want a failure"
  fi
  for want in everyone roles; do
    grep -q "\`$want\`" <<<"$said" || fail "scarab.oauth.signInReads=$bad does not name $want: $said"
  done
done

# 1c. How long new tokens and sessions last at most: a default for each, none when
#     a values file empties the key (the server has the same default), and a
#     number out of range or no number fails the render and names the key.
limit() { # <env> <helm args...>
  local env=$1
  shift
  yq "select(.kind == \"ConfigMap\" and .metadata.name == \"t-scarab\") | .data.$env" \
    <<<"$(helm template t "$chart" --set secrets.workspaceTokenSecret=x "$@")"
}
while read -r key env max; do
  [ "$(limit "$env")" = "$max" ] || fail "$env is '$(limit "$env")' by default, want $max"
  [ "$(limit "$env" --set "$key=null")" = null ] || fail "$key=null renders $env"
  [ "$(limit "$env" --set "$key=7")" = 7 ] || fail "$key=7 does not render 7"
  for bad in 0 $((max + 1)) -1 1.5 7d; do
    if said=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set "$key=$bad" 2>&1); then
      fail "$key=$bad rendered; want a failure"
    fi
    grep -q "$key" <<<"$said" || fail "$key=$bad does not name the key: $said"
  done
done <<'LIMITS'
scarab.tokens.maxDays SCARAB_MAX_TOKEN_DAYS 365
scarab.sessions.maxHours SCARAB_MAX_SESSION_HOURS 24
LIMITS

# 2. Each provider's secret, in the server: "<env>=<secret>/<key>".
want="SCARAB_OAUTH_SECRET_GITHUB=scarab-oauth-github/client-secret
SCARAB_OAUTH_SECRET_MY_IDP=idp/client-secret"
got=$(yq 'select(.kind == "Deployment") | .spec.template.spec.containers[0].env[]
  | select(.name | test("^SCARAB_OAUTH_SECRET_"))
  | .name + "=" + .valueFrom.secretKeyRef.name + "/" + .valueFrom.secretKeyRef.key' <<<"$out")
[ "$got" = "$want" ] || fail "the server's provider secrets are
$got
want
$want"

# 3. The step namespace. `ns_objects` prints "<kind> <name> <namespace>" for
# each Namespace, Role and RoleBinding the chart renders, sorted.
base=(--namespace ci --set secrets.workspaceTokenSecret=x)
ns_objects() {
  yq -N 'select(.kind == "Namespace" or .kind == "Role" or .kind == "RoleBinding")
    | .kind + " " + .metadata.name + " " + (.metadata.namespace // "")' <<<"$1" | sort
}
exec_ns() {
  yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_NAMESPACE' <<<"$1"
}
check_ns() { # <case> <want SCARAB_NAMESPACE> <want objects> <helm args...>
  local case=$1 want_ns=$2 want_objs=$3; shift 3
  local out got
  out=$(helm template t "$chart" "${base[@]}" "$@")
  got=$(exec_ns "$out")
  [ "$got" = "$want_ns" ] || fail "$case: SCARAB_NAMESPACE is '$got', want '$want_ns'"
  got=$(ns_objects "$out")
  [ "$got" = "$want_objs" ] || fail "$case: Namespace/Role/RoleBinding are
$got
want
$want_objs"
}

out=$(helm template t "$chart" "${base[@]}")
check_ns default ci-steps "Namespace ci-steps 
Role t-scarab-executor ci-steps
RoleBinding t-scarab-executor ci-steps"
got=$(yq -N 'select(.kind == "Namespace") | .metadata.annotations["helm.sh/resource-policy"]' <<<"$out")
[ "$got" = keep ] || fail "default: the step Namespace's resource-policy is '$got', want keep"
got=$(yq -N 'select(.kind == "RoleBinding") | .subjects[0].kind + " " + .subjects[0].name + " " + .subjects[0].namespace' <<<"$out")
[ "$got" = "ServiceAccount t-scarab ci" ] || fail "default: the executor RoleBinding's subject is '$got', want 'ServiceAccount t-scarab ci'"

check_ns "rbac.create=false" ci "" --set rbac.create=false
check_ns "scarab.createNamespace=false" ci "Role t-scarab-executor ci
RoleBinding t-scarab-executor ci" --set scarab.createNamespace=false
check_ns "scarab.namespace=builds" builds "Role t-scarab-executor builds
RoleBinding t-scarab-executor builds" --set scarab.namespace=builds
check_ns "scarab.executor=local" ci "Role t-scarab-executor ci
RoleBinding t-scarab-executor ci" --set scarab.executor=local

long=$(printf 'n%.0s' $(seq 1 60))
if err=$(helm template t "$chart" --namespace "$long" --set secrets.workspaceTokenSecret=x 2>&1); then
  fail "a 60-character release namespace rendered; want a failure naming the 66-character step namespace"
fi
grep -q "longer than 63 characters" <<<"$err" || fail "a 60-character release namespace failed with: $err"
helm template t "$chart" --namespace "$long" --set secrets.workspaceTokenSecret=x \
  --set scarab.namespace=builds >/dev/null \
  || fail "a 60-character release namespace with scarab.namespace set failed to render"

# 4. The author overlay lists reach the server's placement config.
out=$(helm template t "$chart" "${base[@]}" \
  --set-json 'scarab.placement.author_overlay={"label_keys":["team"],"annotation_keys":["karpenter.sh/do-not-disrupt"],"toleration_keys":["nvidia.com/gpu"]}')
got=$(yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-placement") | .data["placement.yaml"]' <<<"$out" \
  | yq -o=json -I=0 '.author_overlay')
want='{"annotation_keys":["karpenter.sh/do-not-disrupt"],"label_keys":["team"],"toleration_keys":["nvidia.com/gpu"]}'
[ "$got" = "$want" ] || fail "the placement ConfigMap's author_overlay is '$got', want '$want'"
got=$(helm template t "$chart" "${base[@]}" --set scarab.placement.allow_privileged_on_shared_nodes=true \
  | yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-placement") | .data["placement.yaml"]' \
  | yq '.allow_privileged_on_shared_nodes')
[ "$got" = true ] || fail "the placement ConfigMap's allow_privileged_on_shared_nodes is '$got', want true"

# 5. The step Pod admission policy. `vap_objects` prints "<kind> <name>" for
# the policy and its binding, sorted.
vap_api=(--api-versions admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy)
vap_objects() {
  yq -N 'select(.kind == "ValidatingAdmissionPolicy" or .kind == "ValidatingAdmissionPolicyBinding")
    | .kind + " " + .metadata.name' <<<"$1" | sort
}
vap_want="ValidatingAdmissionPolicy scarab-step-pods.ci.t-scarab
ValidatingAdmissionPolicyBinding scarab-step-pods.ci.t-scarab"
check_vap() { # <case> <want objects> <helm args...>
  local case=$1 want=$2; shift 2
  local got
  got=$(vap_objects "$(helm template t "$chart" "${base[@]}" "$@")")
  [ "$got" = "$want" ] || fail "$case: the admission policy objects are
$got
want
$want"
}
check_vap "no ValidatingAdmissionPolicy API" ""
check_vap "the API served" "$vap_want" "${vap_api[@]}"
check_vap "admissionPolicy.force" "$vap_want" --set scarab.admissionPolicy.force=true
check_vap "admissionPolicy.enabled=false" "" "${vap_api[@]}" --set scarab.admissionPolicy.force=true \
  --set scarab.admissionPolicy.enabled=false
check_vap "scarab.executor=local" "" "${vap_api[@]}" --set scarab.executor=local
check_vap "scarab.namespace=ci" "$vap_want" "${vap_api[@]}" --set scarab.namespace=ci

vap_field() { # <kind> <yq path> <rendered>
  yq -N -o=json -I=0 "select(.kind == \"$1\") | $2" <<<"$3"
}
for mode in "ci-steps" "ci --set scarab.namespace=ci"; do
  # shellcheck disable=SC2086
  set -- $mode
  want_ns=$1; shift
  out=$(helm template t "$chart" "${base[@]}" "${vap_api[@]}" "$@")
  got=$(vap_field ValidatingAdmissionPolicyBinding '.spec.matchResources.namespaceSelector.matchExpressions' "$out")
  want="[{\"key\":\"kubernetes.io/metadata.name\",\"operator\":\"In\",\"values\":[\"$want_ns\"]}]"
  [ "$got" = "$want" ] || fail "step namespace $want_ns: the binding selects '$got', want '$want'"
  got=$(vap_field ValidatingAdmissionPolicy '.spec.matchConditions[0].expression' "$out")
  want='"request.userInfo.username == '"'"'system:serviceaccount:ci:t-scarab'"'"'"'
  [ "$got" = "$want" ] || fail "step namespace $want_ns: the policy matches '$got', want '$want'"
done
out=$(helm template t "$chart" "${base[@]}" "${vap_api[@]}")
got=$(vap_field ValidatingAdmissionPolicyBinding '.spec.validationActions' "$out")
[ "$got" = '["Deny"]' ] || fail "the default validationActions are '$got', want [\"Deny\"]"
got=$(vap_field ValidatingAdmissionPolicy '.spec.failurePolicy' "$out")
[ "$got" = '"Fail"' ] || fail "the default failurePolicy is '$got', want Fail"
got=$(vap_field ValidatingAdmissionPolicy '.spec.variables[] | select(.name == "serviceAccounts") | .expression' "$out")
[ "$got" = '"[\"default\"]"' ] || fail "with no placement the allowed ServiceAccounts are $got, want [\"default\"]"
got=$(vap_field ValidatingAdmissionPolicy '.spec.variables[] | select(.name == "ownSecrets") | .expression' "$out")
[ "$got" = "\"['v-secrets', 'v-token', 'v-registry', 'v-oidc', 'v-identity', 'workspace', 'secrets', 'token', 'registry', 'oidc'].map(s, object.metadata.name + '-' + s)\"" ] \
  || fail "the per-Pod Secrets are $got"

out=$(helm template t "$chart" "${base[@]}" "${vap_api[@]}" \
  --set-json 'scarab.admissionPolicy.validationActions=["Audit"]' \
  --set-json 'scarab.placement={"baseline":{"spec":{"volumes":[{"name":"ca","secret":{"secretName":"ca-bundle"}}]}},"profiles":[{"name":"ecr-push","registry_auth_only":true,"k8s":{"spec":{"serviceAccountName":"ecr-pusher","initContainers":[{"name":"login","env":[{"name":"T","valueFrom":{"secretKeyRef":{"name":"login-token","key":"t"}}}]}]}}},{"name":"gpu","k8s":{"spec":{"serviceAccountName":"gpu-runner","volumes":[{"name":"p","projected":{"sources":[{"secret":{"name":"gpu-license"}}]}}]}}},{"name":"big"}]}')
got=$(vap_field ValidatingAdmissionPolicyBinding '.spec.validationActions' "$out")
[ "$got" = '["Audit"]' ] || fail "validationActions=[Audit] renders '$got'"
got=$(vap_field ValidatingAdmissionPolicy '.spec.variables[] | select(.name == "serviceAccounts") | .expression' "$out")
[ "$got" = '"[\"default\",\"ecr-pusher\",\"gpu-runner\"]"' ] \
  || fail "the allowed ServiceAccounts are $got, want default and the profiles' ecr-pusher and gpu-runner"
got=$(vap_field ValidatingAdmissionPolicy '.spec.variables[] | select(.name == "placementSecrets") | .expression' "$out")
[ "$got" = '"[\"ca-bundle\",\"login-token\",\"gpu-license\"]"' ] \
  || fail "the placement Secrets are $got, want ca-bundle, login-token and gpu-license"

check_vap "scarab.createNamespace=false" "" "${vap_api[@]}" --set scarab.createNamespace=false
check_vap "scarab.createNamespace=false, admissionPolicy.enabled=true" "$vap_want" "${vap_api[@]}" \
  --set scarab.createNamespace=false --set scarab.admissionPolicy.enabled=true

out=$(helm template t "$chart" "${base[@]}" "${vap_api[@]}" \
  --set-json 'scarab.admissionPolicy.allowSecrets=["ext-ca"]' \
  --set-json 'scarab.admissionPolicy.allowServiceAccounts=["ext-runner"]')
got=$(vap_field ValidatingAdmissionPolicy '.spec.variables[] | select(.name == "serviceAccounts") | .expression' "$out")
[ "$got" = '"[\"default\",\"ext-runner\"]"' ] || fail "allowServiceAccounts: the allowed ServiceAccounts are $got"
got=$(vap_field ValidatingAdmissionPolicy '.spec.variables[] | select(.name == "placementSecrets") | .expression' "$out")
[ "$got" = '"[\"ext-ca\"]"' ] || fail "allowSecrets: the allowed Secrets are $got"

refuses() { # <case> <want in the error> <helm args...>
  local case=$1 want=$2; shift 2
  local err
  if err=$(helm template t "$chart" "${base[@]}" "${vap_api[@]}" "$@" 2>&1); then
    fail "$case: rendered; want a failure naming '$want'"
  fi
  grep -qF -- "$want" <<<"$err" || fail "$case: failed with: $err"
}
host_placement='scarab.placement={"baseline":{"spec":{"volumes":[{"name":"cache","hostPath":{"path":"/c"}}]}},"profiles":[{"name":"net","k8s":{"spec":{"hostNetwork":true,"hostPID":true}}},{"name":"ipc","k8s":{"spec":{"hostIPC":true}}}]}'
refuses "a placement host field" \
  'the baseline (hostPath volume "cache"); profile "net" (hostNetwork, hostPID); profile "ipc" (hostIPC)' \
  --set-json "$host_placement"
refuses "a placement host field" "scarab.admissionPolicy.enabled=false" --set-json "$host_placement"
check_vap "a placement host field, admissionPolicy.enabled=false" "" "${vap_api[@]}" \
  --set-json "$host_placement" --set scarab.admissionPolicy.enabled=false
refuses "a shared namespace, the server on default" \
  "where the server's ServiceAccount is \"default\"" --set scarab.namespace=ci --set serviceAccount.create=false
refuses "a shared namespace, the server's ServiceAccount allowed" \
  "where the server's ServiceAccount is \"t-scarab\"" --set scarab.namespace=ci \
  --set-json 'scarab.admissionPolicy.allowServiceAccounts=["t-scarab"]'
check_vap "a shared namespace, serviceAccount.name=builder" "$vap_want" "${vap_api[@]}" \
  --set scarab.namespace=ci --set serviceAccount.create=false --set serviceAccount.name=builder
check_vap "the step namespace, the server on default" "$vap_want" "${vap_api[@]}" --set serviceAccount.create=false
refuses "admissionPolicy.enabled=maybe" "it takes auto, true or false" --set scarab.admissionPolicy.enabled=maybe

# 4, the mistakes in a profile, a `privileged_only` one above all.
shed='"name":"shed","privileged_only":true'
on_nodes='"k8s":{"spec":{"nodeSelector":{"pool":"shed"}}}'
refuses "a privileged_only profile that chooses no node" "does not say where its Pods run" \
  --set-json "scarab.placement={\"profiles\":[{$shed,\"k8s\":{\"spec\":{\"tolerations\":[{\"operator\":\"Exists\"}]}}}]}"
refuses "a privileged_only default profile" 'sets both `privileged_only` and `default`' \
  --set-json "scarab.placement={\"profiles\":[{$shed,\"default\":true,$on_nodes}]}"
refuses "a privileged_only registry_auth_only profile" 'sets both `privileged_only` and `registry_auth_only`' \
  --set-json "scarab.placement={\"profiles\":[{$shed,\"registry_auth_only\":true,$on_nodes}]}"
refuses "a privileged_only profile with another's name" "another profile has the same name" \
  --set-json "scarab.placement={\"profiles\":[{\"name\":\"shed\"},{$shed,$on_nodes}]}"
refuses "a misspelled mark" 'unknown key "privilegedOnly"' \
  --set-json "scarab.placement={\"profiles\":[{\"name\":\"shed\",\"privilegedOnly\":true,$on_nodes}]}"
refuses "a default profile kept from forks" 'sets both `default` and `allow_fork_code: false`' \
  --set-json 'scarab.placement={"profiles":[{"name":"base","default":true,"allow_fork_code":false}]}'
for mark in privileged_only registry_auth_only allow_fork_code default; do
  for value in '"yes"' 1 null; do
    refuses "$mark: $value" "\`$mark\` is $value; it takes true or false" \
      --set-json "scarab.placement={\"profiles\":[{\"name\":\"shed\",\"$mark\":$value,$on_nodes}]}"
  done
done
required='"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"dedicated","operator":"Exists"}]}]}'
for spec in \
  '"nodeSelector":{"pool":null,"dedicated":"scarab-privileged"}' \
  "\"affinity\":{\"nodeAffinity\":{$required}}"; do
  # The server reads a mark in quotes too, so the chart lets it pass.
  helm template t "$chart" "${base[@]}" "${vap_api[@]}" --set-json \
    "scarab.placement={\"profiles\":[{$shed,\"default\":\"false\",\"k8s\":{\"spec\":{$spec}}},{\"name\":\"base\",\"default\":\"true\"}]}" \
    >/dev/null || fail "a valid privileged_only profile does not render: $spec"
done
only_for() { # <what> <text of the refusal> <the JSON value of only_for>
  refuses "only_for: $1" "$2" --set-json "scarab.placement={\"profiles\":[{\"name\":\"gpu\",\"only_for\":$3}]}"
}
only_for "null" 'profile "gpu" has `only_for` as null' null
only_for "empty" 'profile "gpu" has an empty `only_for`' '{}'
only_for "an empty list" 'profile "gpu" has an empty `only_for`' '{"orgs":[]}'
only_for "a misspelled key" 'profile "gpu": unknown key "org" in `only_for`' '{"org":["acme"]}'
only_for "null for a list" '`only_for.projects` is null; it takes a list' '{"orgs":["acme"],"projects":null}'
only_for "text for a list" '`only_for.orgs` is "acme"; it takes a list' '{"orgs":"acme"}'
only_for "a number for a name" 'lists 1234 in `only_for.orgs`, which is not text' '{"orgs":["acme",1234]}'
only_for "a Project in orgs" 'lists "acme/web" in `only_for.orgs`' '{"orgs":["acme/web"]}'
for entry in web 'acme/*' acme/ acme/web/api acme/web.git 'acme/ web'; do
  only_for "$entry in projects" "lists \"$entry\" in \`only_for.projects\`" "{\"projects\":[\"acme/web\",\"$entry\"]}"
done
refuses "only_for on the default profile" 'sets both `default` and `only_for`' \
  --set-json 'scarab.placement={"profiles":[{"name":"gpu","default":true,"only_for":{"orgs":["acme"]}}]}'
refuses "only_for on one of two profiles of a name" 'another profile has the same name' \
  --set-json 'scarab.placement={"profiles":[{"name":"gpu"},{"name":"gpu","only_for":{"orgs":["acme"]}}]}'
got=$(helm template t "$chart" "${base[@]}" "${vap_api[@]}" --set-json \
  'scarab.placement={"profiles":[{"name":"gpu","only_for":{"orgs":["Acme"],"projects":["globex/web.js"]}}]}' \
  | yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-placement") | .data["placement.yaml"]' \
  | yq -o=json -I=0 '.profiles[0].only_for')
[ "$got" = '{"orgs":["Acme"],"projects":["globex/web.js"]}' ] || fail "only_for renders '$got'"

# 6. The startupProbe: /livez, and at least 30 minutes before liveness counts.
probe=$(yq 'select(.kind == "Deployment") | .spec.template.spec.containers[0].startupProbe' <<<"$plain")
[ "$(yq '.httpGet.path' <<<"$probe")" = /livez ] || fail "the server's startupProbe is
$probe"
budget=$(yq '.periodSeconds * .failureThreshold' <<<"$probe")
[ "$budget" -ge 1800 ] || fail "the server's startupProbe allows ${budget}s, want at least 1800s"

# 7. The webhook delivery, sign-in and Run periods: the default, and 0 kept as set.
retention_days() { # <env> [helm args…]
  key=$1 yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data[strenv(key)]' \
    <<<"$(helm template t "$chart" "${@:2}")"
}
for row in 'SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS webhookDeliveryDays 30' \
  'SCARAB_RETENTION_SIGN_IN_DAYS signInDays 400' 'SCARAB_RETENTION_RUN_DAYS runDays 400'; do
  read -r env value default <<<"$row"
  got=$(retention_days "$env")
  [ "$got" = "$default" ] || fail "$env is '$got' by default, want $default"
  got=$(retention_days "$env" --set "retention.$value=0")
  [ "$got" = "0" ] || fail "retention.$value=0 renders '$got', want 0 (the server refuses it)"
done
hook=(--set events.webhook.url=https://hooks.example.com/in --set events.webhook.name=siem
  --set events.webhook.startFrom=beginning --set secrets.databaseUrl=postgres://d)
got=$(helm template t "$chart" "${hook[@]}" --set secrets.eventsWebhookSecret=whsec_x \
  | yq -N 'select(.kind == "ConfigMap" or .kind == "Secret") | .kind as $k | (.data // .stringData) | to_entries
    | .[] | select((.key | test("EVENTS_WEBHOOK")) or (.value | tostring | test("whsec_"))) | $k + " " + .key + "=" + .value' | sort)
[ "$got" = 'ConfigMap SCARAB_EVENTS_WEBHOOK_NAME=siem
ConfigMap SCARAB_EVENTS_WEBHOOK_START_FROM=beginning
ConfigMap SCARAB_EVENTS_WEBHOOK_URL=https://hooks.example.com/in
Secret SCARAB_EVENTS_WEBHOOK_SECRET=whsec_x' ] || fail "events.webhook renders
$got"
! grep -q EVENTS_WEBHOOK <<<"$plain" || fail "events.webhook renders something by default"
helm template t "$chart" "${hook[@]}" --set secrets.existingSecret=s >/dev/null || fail "events.webhook.url with existingSecret"
for bad in "${hook[*]}" '--set secrets.existingSecret=s --set secrets.eventsWebhookSecret=whsec_x'; do
  # shellcheck disable=SC2086 # the row is several arguments
  if helm template t "$chart" $bad >/dev/null 2>&1; then fail "$bad rendered; want a failure"; fi
done
depot_expiry() { # <the YAML value of retention.depotExpiry>
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_DEPOT_EXPIRY' \
    <<<"$(printf 'retention: {depotExpiry: %s}\n' "$1" | helm template t "$chart" -f -)"
}
for pair in '""=null' 'null=null' 'report=report' 'on=on' 'off=off' '"off"=off'; do
  got=$(depot_expiry "${pair%=*}")
  [ "$got" = "${pair#*=}" ] || fail "retention.depotExpiry: ${pair%=*} renders '$got', want ${pair#*=}"
done
refuses "retention.depotExpiry=of" "it takes on, report or off" --set retention.depotExpiry=of
run_expiry() { # <the YAML value of retention.runExpiry>
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_RUN_EXPIRY' \
    <<<"$(printf 'retention: {runExpiry: %s}\n' "$1" | helm template t "$chart" -f -)"
}
for pair in '""=null' 'null=null' 'report=report' 'off=off' '"off"=off'; do
  got=$(run_expiry "${pair%=*}")
  [ "$got" = "${pair#*=}" ] || fail "retention.runExpiry: ${pair%=*} renders '$got', want ${pair#*=}"
done
for on in true on; do
  refuses "retention.runExpiry=$on" "cannot delete Runs" --set "retention.runExpiry=$on"
done
refuses "retention.runExpiry=of" "it takes report or off" --set retention.runExpiry=of
file_deletion() { # <the YAML value of retention.runFileDeletion>
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_RUN_FILE_DELETION' \
    <<<"$(printf 'retention: {runFileDeletion: %s}\n' "$1" | helm template t "$chart" -f -)"
}
for pair in '""=null' 'null=null' 'on=on' 'off=off' 'false=off' '"off"=off'; do
  got=$(file_deletion "${pair%=*}")
  [ "$got" = "${pair#*=}" ] || fail "retention.runFileDeletion: ${pair%=*} renders '$got', want ${pair#*=}"
done
refuses "retention.runFileDeletion=of" "it takes on or off" --set retention.runFileDeletion=of
expiry_batch() { # <the YAML value of retention.depotExpiryBatch>
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_DEPOT_EXPIRY_BATCH' \
    <<<"$(printf 'retention: {depotExpiryBatch: %s}\n' "$1" | helm template t "$chart" -f -)"
}
for pair in '""=null' 'null=null' '1=1' '1000=1000' '"10"=10'; do
  got=$(expiry_batch "${pair%=*}")
  [ "$got" = "${pair#*=}" ] || fail "retention.depotExpiryBatch: ${pair%=*} renders '$got', want ${pair#*=}"
done
for wrong in 0 1001 -1 ten; do
  refuses "retention.depotExpiryBatch=$wrong" "a whole number from 1 to 1000" --set "retention.depotExpiryBatch=$wrong"
done

# 8. The plugin placement: one JSON value, absent when empty.
plugin_placement() {
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_PLUGIN_PLACEMENT' \
    <<<"$(helm template t "$chart" --set plugins.enabled=true "$@")"
}
got=$(plugin_placement)
[ "$got" = null ] || fail "SCARAB_PLUGIN_PLACEMENT renders '$got' with no plugin placement"
got=$(plugin_placement \
  --set-json 'plugins.tolerations=[{"key":"workload-type","operator":"Equal","value":"app","effect":"NoExecute","tolerationSeconds":300}]' \
  --set-json 'plugins.nodeSelector={"kubernetes.io/arch":"arm64"}')
want='{"nodeSelector":{"kubernetes.io/arch":"arm64"},"tolerations":[{"effect":"NoExecute","key":"workload-type","operator":"Equal","tolerationSeconds":300,"value":"app"}]}'
[ "$got" = "$want" ] || fail "SCARAB_PLUGIN_PLACEMENT is
$got
want
$want"

# 9. Cloud identities: the issuer and the key files, or nothing.
cloud=(--set scarab.cloudIdentity.issuer=https://ci.example.com --set scarab.cloudIdentity.keysSecret=scarab-cloud-identity)
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x "${cloud[@]}")
cm=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data' <<<"$out")
for kv in \
  "SCARAB_CLOUD_IDENTITY_ISSUER=https://ci.example.com" \
  "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE=/etc/scarab/cloud-identity/token-key.pem" \
  "SCARAB_CLOUD_IDENTITY_CA_FILE=/etc/scarab/cloud-identity/ca.pem" \
  "SCARAB_CLOUD_IDENTITY_CA_KEY_FILE=/etc/scarab/cloud-identity/ca-key.pem"; do
  got=$(k=${kv%%=*} yq '.[env(k)]' <<<"$cm")
  [ "$got" = "${kv#*=}" ] || fail "${kv%%=*} is '$got', want '${kv#*=}'"
done
server=$(yq 'select(.kind == "Deployment") | .spec.template.spec' <<<"$out")
got=$(yq '.volumes[] | select(.name == "cloud-identity-keys") | .secret.secretName + ":" + ([.secret.items[].key] | join(","))' <<<"$server")
[ "$got" = "scarab-cloud-identity:token-key.pem,ca.pem,ca-key.pem" ] \
  || fail "the cloud identity key volume is '$got'"
got=$(yq '.containers[0].volumeMounts[] | select(.name == "cloud-identity-keys") | .mountPath + ":" + (.readOnly | tostring)' <<<"$server")
[ "$got" = "/etc/scarab/cloud-identity:true" ] || fail "the cloud identity key mount is '$got'"
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data | keys | map(select(test("CLOUD_IDENTITY|OIDC"))) | length' <<<"$plain")
[ "$got" = 0 ] || fail "a cloud identity or OIDC setting renders with no scarab.cloudIdentity"
refuses_cloud() { # <case> <want in the error> <helm args...>
  local case=$1 want=$2; shift 2
  local err
  if err=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x "$@" 2>&1); then
    fail "$case: rendered; want a failure naming '$want'"
  fi
  grep -qF -- "$want" <<<"$err" || fail "$case: failed with: $err"
}
refuses_cloud "an issuer with no keys" "needs both issuer" --set scarab.cloudIdentity.issuer=https://ci.example.com
refuses_cloud "an http issuer" "is not an https:// URL" \
  --set scarab.cloudIdentity.issuer=http://ci.example.com --set scarab.cloudIdentity.keysSecret=k
# The install notes render only through `helm install`, and helm 3's
# `--dry-run=client` still reaches for a cluster (CI pins helm 3); helm 4's
# does not. So this one case runs where helm renders notes with no cluster.
if out=$(helm install t "$chart" --dry-run=client --set secrets.workspaceTokenSecret=x \
  --set scarab.oidcIssuer=https://ci.example.com --set-json 'scarab.oidcPublicKeys=["k"]' 2>&1); then
  grep -qF "scarab.oidcIssuer, scarab.oidcPublicKeys is set and not read" <<<"$out" \
    || fail "the install notes do not name the removed OIDC issuer values"
elif grep -qF "cluster unreachable" <<<"$out"; then
  echo "chart_render_check: skipped the install-notes case: this helm needs a cluster to render notes"
else
  fail "helm install --dry-run=client failed: $out"
fi
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data | keys | map(select(test("OIDC"))) | length' \
  <<<"$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set scarab.oidcIssuer=https://ci.example.com)")
[ "$got" = 0 ] || fail "a removed OIDC issuer value renders a setting"
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_CREDENTIAL_SERVER_IMAGE' <<<"$plain")
app_version=$(yq '.appVersion' "$chart/Chart.yaml")
[ "$got" = "ghcr.io/thulasi-ram/scarab-credential-server:$app_version" ] \
  || fail "SCARAB_CREDENTIAL_SERVER_IMAGE is '$got' by default, want the chart's appVersion $app_version"
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_CREDENTIAL_SERVER_IMAGE' \
  <<<"$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set scarab.credentialServerImage=ghcr.io/x/cs:pinned)")
[ "$got" = "ghcr.io/x/cs:pinned" ] || fail "SCARAB_CREDENTIAL_SERVER_IMAGE is '$got', want the pinned value"

# 10. A link-only provider: `login` rendered when set, absent when not.
out=$(helm template t "$chart" "${login[@]}" \
  --set-json 'scarab.oauth.providers=[{"id":"github","clientId":"Iv1.x","authorizeUrl":"a","tokenUrl":"t","userinfoUrl":"u","forgeUrl":"https://api.github.com","login":false,"clientSecret":{"name":"gh"}},{"id":"my-idp","clientId":"c","authorizeUrl":"a","tokenUrl":"t","userinfoUrl":"u","clientSecret":{"name":"idp"}}]')
got=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_OAUTH_PROVIDERS' <<<"$out" \
  | yq -o=json -I=0 '[.[] | {"id": .id, "login": (with(select(has("login") | not); .login = "unset") | .login)}]')
want='[{"id":"github","login":false},{"id":"my-idp","login":"unset"}]'
[ "$got" = "$want" ] || fail "the providers' login keys are '$got', want '$want'"

# 11. The results sidecar and wsfetch images default to the chart's release.
for pair in "SCARAB_SIDECAR_IMAGE scarab-results-sidecar" "SCARAB_WSFETCH_IMAGE scarab-wsfetch"; do
  read -r key image <<<"$pair"
  got=$(yq "select(.kind == \"ConfigMap\" and .metadata.name == \"t-scarab\") | .data.$key" <<<"$plain")
  [ "$got" = "ghcr.io/thulasi-ram/$image:$app_version" ] \
    || fail "$key is '$got' by default, want ghcr.io/thulasi-ram/$image:$app_version"
done
tagged=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set image.tag=sha-abc123)
for pair in "SCARAB_SIDECAR_IMAGE scarab-results-sidecar" "SCARAB_WSFETCH_IMAGE scarab-wsfetch" \
  "SCARAB_CREDENTIAL_SERVER_IMAGE scarab-credential-server"; do
  read -r key image <<<"$pair"
  got=$(yq "select(.kind == \"ConfigMap\" and .metadata.name == \"t-scarab\") | .data.$key" <<<"$tagged")
  [ "$got" = "ghcr.io/thulasi-ram/$image:sha-abc123" ] \
    || fail "$key is '$got' with image.tag=sha-abc123, want the server's tag"
done
digested=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x \
  --set image.tag=0.23.1@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef)
for pair in "SCARAB_SIDECAR_IMAGE scarab-results-sidecar" "SCARAB_WSFETCH_IMAGE scarab-wsfetch" \
  "SCARAB_CREDENTIAL_SERVER_IMAGE scarab-credential-server"; do
  read -r key image <<<"$pair"
  got=$(yq "select(.kind == \"ConfigMap\" and .metadata.name == \"t-scarab\") | .data.$key" <<<"$digested")
  [ "$got" = "ghcr.io/thulasi-ram/$image:0.23.1" ] \
    || fail "$key is '$got' with a digest-pinned image.tag, want the tag without the server's digest"
done
pinned=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x \
  --set scarab.sidecarImage=ghcr.io/x/sidecar:pinned --set workspace.fetcherImage=ghcr.io/x/wsfetch:pinned)
for pair in "SCARAB_SIDECAR_IMAGE ghcr.io/x/sidecar:pinned" "SCARAB_WSFETCH_IMAGE ghcr.io/x/wsfetch:pinned"; do
  read -r key want <<<"$pair"
  got=$(yq "select(.kind == \"ConfigMap\" and .metadata.name == \"t-scarab\") | .data.$key" <<<"$pinned")
  [ "$got" = "$want" ] || fail "$key is '$got', want the pinned $want"
done

# 12. The inode floor: 0 renders, null and "" render nothing.
floor_env() {
  yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-workspace") | .data.SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT // ""' \
    <<<"$(helm template t "$chart" --set secrets.workspaceTokenSecret=x "$@")"
}
[ "$(floor_env --set workspace.warmMinFreeInodesPercent=0)" = "0" ] \
  || fail "warmMinFreeInodesPercent=0 does not render \"0\""
[ -z "$(floor_env --set workspace.warmMinFreeInodesPercent=null)" ] \
  || fail "warmMinFreeInodesPercent=null renders a value"
[ -z "$(floor_env --set-string workspace.warmMinFreeInodesPercent=)" ] \
  || fail "warmMinFreeInodesPercent=\"\" renders a value"

# 13. The node metadata service. An IPv6 `except` fails here: one makes older
# AWS network policy agents drop allowed addresses at random on an IPv4
# cluster. In its place the policy lists the IPv6 ranges it opens;
# ipv6_closed works out what they leave closed and writes that in their place.
ipv6_closed() {
  python3 -I -c '
import ipaddress, json, sys

for line in sys.stdin:
    head, brace, spec = line.rstrip("\n").partition("{")
    if not brace:
        print(head)
        continue
    spec = json.loads(brace + spec)
    for peers in [rule["to"] for rule in spec["egress"] if "to" in rule]:
        blocks = [p["ipBlock"] for p in peers if ":" in p.get("ipBlock", {}).get("cidr", "")]
        # That agent tells the families apart by the "::" in the text.
        for block in blocks:
            if "except" in block or "::" not in block["cidr"]:
                sys.exit("an IPv6 block with an except, or without `::`: %s" % block)
        closed = [ipaddress.ip_network("::/0")]
        for block in blocks:
            opened = ipaddress.ip_network(block["cidr"])
            around = [c for c in closed if opened.subnet_of(c)]
            if len(around) != 1:
                sys.exit("%s is listed twice or overlaps another" % opened)
            closed.remove(around[0])
            closed += around[0].address_exclude(opened)
        peers[:] = [p for p in peers if p.get("ipBlock") not in blocks]
        peers.append({"ipv6Closed": [str(c) for c in ipaddress.collapse_addresses(closed)]})
    print(head + json.dumps(spec, separators=(",", ":")))
'
}
node_metadata() { # <helm args...>: the policies, then what the server is told
  local out
  out=$(helm template t "$chart" "${base[@]}" "$@")
  yq -N 'select(.kind == "NetworkPolicy" and (.metadata.name | test("node-metadata")))
    | .metadata.name + " " + .metadata.namespace + " " + (.spec | @json)' <<<"$out" | ipv6_closed
  yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab")
    | (.data.SCARAB_NODE_METADATA // "unset") + " " + (.data.SCARAB_NODE_METADATA_ORGS // "none")' <<<"$out"
}
run_pods='"matchExpressions":[{"key":"scarab.io/run","operator":"Exists"}]'
blocked='t-scarab-node-metadata ci-steps {"podSelector":{"matchLabels":{"app.kubernetes.io/managed-by":"scarab"},'"$run_pods"'},"policyTypes":["Egress"],"egress":[{"to":[{"ipBlock":{"cidr":"0.0.0.0/0","except":["169.254.169.254/32","169.254.170.2/32","169.254.170.23/32"]}},{"namespaceSelector":{}},{"ipv6Closed":["fd00:ec2::23/128","fd00:ec2::254/128"]}]}]}'
allowed='t-scarab-node-metadata-allowed-orgs ci-steps {"podSelector":{"matchLabels":{"app.kubernetes.io/managed-by":"scarab","scarab.io/node-metadata":"allowed"},'"$run_pods"'},"policyTypes":["Egress"],"egress":[{}]}'
got=$(node_metadata)
[ "$got" = "$blocked
blocked none" ] || fail "nodeMetadata by default renders
$got"
got=$(node_metadata --set-json 'scarab.nodeMetadata.allowedOrgs=["acme","Other"]')
[ "$got" = "$blocked
$allowed
blocked acme,Other" ] || fail "nodeMetadata with two allowed orgs renders
$got"
got=$(node_metadata --set scarab.nodeMetadata.block=false)
[ "$got" = "open none" ] || fail "nodeMetadata.block=false renders
$got"
got=$(node_metadata --set scarab.executor=local)
[ "$got" = "unset none" ] || fail "nodeMetadata with the local executor renders
$got"
# The IPv6 ranges leave closed what `addresses` lists and nothing else: one
# of the two defaults (EKS Pod Identity), none, an address of another cloud
# spelled the long way or with IPv4 at its end, a range that holds another
# entry, every address.
while read -r addresses want; do
  got=$(node_metadata --set-json "scarab.nodeMetadata.addresses=$addresses" | grep -o '"ipv6Closed":.*\]}\]}\]}')
  [ "$got" = "\"ipv6Closed\":$want}]}]}" ] || fail "nodeMetadata.addresses=$addresses renders
$got"
done <<'EOF'
["169.254.169.254/32","fd00:ec2::254/128"] ["fd00:ec2::254/128"]
["169.254.169.254/32"] []
["FD20:00CE:0:0:0:0:0:254/128","fd00:ec2::254/128"] ["fd00:ec2::254/128","fd20:ce::254/128"]
["64:ff9b::169.254.169.254/128"] ["64:ff9b::a9fe:a9fe/128"]
["fd00:ec2::/32","fd00:ec2::23/128"] ["fd00:ec2::/32"]
["2001:db8:1:2:3:4:5:6/112"] ["2001:db8:1:2:3:4:5:0/112"]
["::/0"] ["::/0"]
EOF
for bad in scarab.nodeMetadata.block=off scarab.nodeMetadata.addresses= \
  'scarab.nodeMetadata.addresses={169.254.169.254}' scarab.nodeMetadata.allowedOrgs=acme \
  'scarab.nodeMetadata.addresses={fd00::g/128}' 'scarab.nodeMetadata.addresses={1::2::3/128}' \
  'scarab.nodeMetadata.addresses={fd00::1/129}' 'scarab.nodeMetadata.addresses={1:2:3/128}' \
  'scarab.nodeMetadata.addresses={2001:db8:1:2:3:4:5:6/128}' \
  'scarab.nodeMetadata.addresses={64:ff9b::169.254.169.256/128}' \
  'scarab.nodeMetadata.addresses={::ffff:169.254.169.254/128}'; do
  if helm template t "$chart" "${base[@]}" --set-string "$bad" >/dev/null 2>&1; then
    fail "$bad rendered; want a failure"
  fi
done

# 14. The Depot Pod's environment. Everything the server can be given is set;
# what must not reach the Depot says so in its value or its name.
depot_keys="AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN PGAPPNAME PGDATABASE PGHOST PGHOSTADDR PGOPTIONS PGPASSFILE PGPASSWORD PGPORT PGSSLCERT PGSSLKEY PGSSLMODE PGSSLROOTCERT PGUSER SCARAB_DATABASE_URL SCARAB_S3_ACCESS_KEY SCARAB_S3_BUCKET SCARAB_S3_ENDPOINT SCARAB_S3_REGION SCARAB_S3_SECRET_KEY SCARAB_WORKSPACE_TOKEN_SECRET"
everything=("${login[@]}"
  --set scarab.s3.bucket=b --set scarab.s3.endpoint=http://minio --set scarab.casConcurrency=8
  --set secrets.oauthClientSecret.name=not-for-the-depot
  --set scarab.oauth.clientId=c --set scarab.oauth.authorizeUrl=https://i/a
  --set scarab.oauth.tokenUrl=https://i/t --set scarab.oauth.userinfoUrl=https://i/u
  --set scarab.githubAppId=1 --set secrets.githubAppPemSecret.name=not-for-the-depot
  --set scarab.cloudIdentity.issuer=https://ci.example.com --set scarab.cloudIdentity.keysSecret=not-for-the-depot
  --set-json 'scarab.connections=[{"org":"acme","kind":"forgejo","base_url":"https://git.example.com","credential":{"env":"FORGE_TOKEN"}}]'
  --set plugins.enabled=true
  --set workspace.warmBudgetBytes=1000 --set workspace.warmMinFreeInodesPercent=5 --set workspace.blobAuthz=log
  --set-json 'scarab.extraEnv={"RUST_LOG":"info","FORGE_TOKEN":"not-for-the-depot","SCARAB_OAUTH_ALLOW_HTTP":"0","SCARAB_OBJECT_DIR":"/o","SCARAB_LOG_FORMAT":"text","HTTPS_PROXY":"http://p","PGTZ":"UTC"}')
own_secret=(--set secrets.databaseUrl=postgres://d --set secrets.s3AccessKey=a --set secrets.s3SecretKey=s
  --set events.webhook.url=https://not-for-the-depot)
for key in masterKey githubWebhookSecret forgejoWebhookSecret gateTokenSecret oauthRefreshKey eventsWebhookSecret resultsTokenSecret githubAppPem; do
  own_secret+=(--set "secrets.$key=not-for-the-depot")
done
settings=$(sed -n '/^pub const DEPOT_SETTINGS/,/^\];/s/^ *"\(SCARAB_[A-Z0-9_]*\)",$/\1/p' \
  "$(dirname "$0")/../crates/scarab-server/src/base/config/depot_settings.rs" | sort)
[ -n "$settings" ] || fail "no names read from DEPOT_SETTINGS in depot_settings.rs"
depot_pod() { yq 'select(.kind == "StatefulSet") | .spec.template' <<<"$1"; }
# Every container of the Depot's Pod, init containers included.
all='(.spec.containers[], .spec.initContainers[])'
check_depot() { # <case> <secret name> <want keys> <helm args...>
  local case=$1 secret=$2 want=$3; shift 3
  local out pod names got
  out=$(helm template t "$chart" "${everything[@]}" "$@")
  pod=$(depot_pod "$out")
  got=$(yq -o=json -I=0 "[$all | .envFrom[]] | unique" <<<"$pod")
  [ "$got" = '[{"configMapRef":{"name":"t-scarab-workspace"}}]' ] || fail "$case: the Depot's envFrom is $got"
  got=$(yq -N "$all"' | .env[] | select(.valueFrom) | .valueFrom.secretKeyRef
    | (.name + " " + (.optional | tostring))' <<<"$pod" | sort -u)
  [ "$got" = "$secret true" ] || fail "$case: the Depot's Secret references are to
$got
want only optional ones to $secret"
  got=$(yq -N "$all"' | .env[] | select(.valueFrom) | .name + "=" + .valueFrom.secretKeyRef.key' <<<"$pod" \
    | awk -F= '$1 != $2 { print "MISMATCH:" $0; next } { print $1 }' | sort | xargs)
  [ "$got" = "$want" ] || fail "$case: the Depot gets the Secret keys
$got
want
$want"
  got=$(yq -N '[.spec.volumes[] | select(.secret or .projected or .csi) | .name] | join(" ")' <<<"$pod")
  [ -z "$got" ] || fail "$case: the Depot mounts the volumes $got"
  names=$( { yq -N "$all"' | .env[].name' <<<"$pod"
    yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-workspace") | .data | keys | .[]' <<<"$out"; } | sort)
  got=$(grep '^SCARAB_' <<<"$names" | sort -u)
  [ "$got" = "$settings" ] || fail "$case: the Depot's SCARAB_* names and DEPOT_SETTINGS differ (< Pod, > DEPOT_SETTINGS):
$(diff <(echo "$got") <(echo "$settings"))"
  got=$(yq -N "$all"' | .name as $c | .env[] | $c + " " + .name' <<<"$pod" | sort | uniq -d)
  [ -z "$got" ] || fail "$case: the Depot's env names twice: $got"
  # The names that are not SCARAB_*: the listed keys and what extraEnv passes on.
  got=$(grep -v '^SCARAB_' <<<"$names" | grep -vxF "$(tr ' ' '\n' <<<"$want")" | xargs)
  [ "$got" = "HTTPS_PROXY PGTZ RUST_LOG" ] || fail "$case: the Depot's other variables are: $got"
  if { echo "$pod"; yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-workspace")' <<<"$out"; } | grep -q not-for-the-depot; then
    fail "$case: a value of the server reached the Depot"
  fi
}
check_depot "the chart's Secret" t-scarab "$depot_keys" "${own_secret[@]}"
check_depot "existingSecret" mine "$depot_keys" --set secrets.workspaceTokenSecret= --set secrets.existingSecret=mine
check_depot "extraSecretKeys" mine "$(tr ' ' '\n' <<<"$depot_keys EXTRA_KEY" | sort | xargs)" \
  --set secrets.workspaceTokenSecret= --set secrets.existingSecret=mine --set 'workspace.extraSecretKeys={EXTRA_KEY,PGPASSWORD}'
# What the Pod sets itself, a secret of the server, and a forge connection's.
for key in SCARAB_ROLE SCARAB_MASTER_KEY SCARAB_NEW_SETTING FORGE_TOKEN; do
  if helm template t "$chart" "${everything[@]}" --set "workspace.extraSecretKeys={$key}" >/dev/null 2>&1; then
    fail "workspace.extraSecretKeys={$key} rendered; want a failure"
  fi
done
helm template t "$chart" "${everything[@]}" --set 'workspace.extraSecretKeys={SCARAB_CAS_CONCURRENCY,RUST_LOG}' >/dev/null \
  || fail "workspace.extraSecretKeys refuses a setting the Depot reads"
before=$(depot_pod "$(helm template t "$chart" "${login[@]}")")
[ "$before" = "$(depot_pod "$(helm template t "$chart" "${login[@]}" --set scarab.projectRunCap=7 --set secrets.masterKey=k)")" ] \
  || fail "a setting and a secret of the server alone change the Depot's Pod template"
[ "$before" != "$(depot_pod "$(helm template t "$chart" "${login[@]}" --set secrets.databaseUrl=postgres://other)")" ] \
  || fail "a new database URL does not change the Depot's Pod template"
printf 'workspace: {warmBudgetBytes: 100000000000}\n' > "${tmpv:=$(mktemp)}"
got=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x -f "$tmpv" \
  | yq 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-workspace") | .data.SCARAB_WORKSPACE_WARM_BUDGET_BYTES')
rm -f "$tmpv"
[ "$got" = 100000000000 ] || fail "warmBudgetBytes of 100000000000 renders as '$got'"

# 15. The org settings and the check before an upgrade.
org=(
  --set secrets.workspaceTokenSecret=x
  --set secrets.masterKey=not-for-the-check
  --set secrets.databaseUrl=postgres://db/scarab
  --set scarab.githubAppId=7
  --set scarab.extraEnv.PGSSLMODE=verify-full
  --set scarab.extraEnv.FORGE_TOKEN=not-for-the-check
  --set-json 'scarab.connections=[{"id":"f","kind":"forgejo","org":"acme","base_url":"https://g","credential":{"env":"FORGE_TOKEN"}}]'
  --set-json 'scarab.orgSettings=[{"org":"acme","environments":[{"name":"on","approvers":[],"protection":{"allowed_refs":[],"wait_timer_s":2592000}}]}]'
  --set-json 'extraVolumes=[{"name":"ca","secret":{"secretName":"db-ca"}},{"name":"claim","persistentVolumeClaim":{"claimName":"c"}},{"name":"vault","csi":{"driver":"secrets-store.csi.k8s.io"}}]'
  --set-json 'extraVolumeMounts=[{"name":"ca","mountPath":"/db"},{"name":"claim","mountPath":"/claim"},{"name":"vault","mountPath":"/vault"}]'
  --set-json 'affinity={"podAntiAffinity":{"x":[]},"nodeAffinity":{"y":[]}}'
)
hooks() { yq -N 'select(.metadata.annotations["helm.sh/hook"]) | .kind + " " + .metadata.name + " " + .metadata.annotations["helm.sh/hook"] + " " + .metadata.annotations["helm.sh/hook-weight"]' <<<"$1" | sort; }
job() { yq -N 'select(.kind == "Job")' <<<"$1"; }
server_pod() { yq -N 'select(.kind == "Deployment") | .spec.template' <<<"$1"; }

[ -z "$(hooks "$plain")" ] || fail "hooks render with scarab.orgSettings empty: $(hooks "$plain")"
org_file='select(.kind == "ConfigMap" and .metadata.name == "t-scarab-org-settings") | .data["org-settings.yaml"]'
! grep -q 'SCARAB_ORG_SETTINGS_FILE\|org-settings' <<<"$plain" || fail "scarab.orgSettings renders when it is not set"
! grep -q 'SCARAB_CONNECTIONS_FILE\|connections.yaml' <<<"$plain" || fail "scarab.connections renders when it is not set"
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set-json 'scarab.connections=[]')
got=$(yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab-connections") | .data["connections.yaml"]' <<<"$out" | yq -o=json -I0 '.')
[ "$got" = '{"connections":[]}' ] || fail "with scarab.connections=[] the server's file is '$got'"
got=$(yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_CONNECTIONS_FILE' <<<"$out")
[ -n "$got" ] || fail "SCARAB_CONNECTIONS_FILE is not set with scarab.connections=[]"
grep -q 'checksum/connections' <<<"$(server_pod "$out")" || fail "scarab.connections=[] does not restart the server"
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set-json 'scarab.orgSettings=[]')
[ -z "$(hooks "$out")" ] || fail "hooks render with scarab.orgSettings=[]"
got=$(yq -N "$org_file" <<<"$out" | yq -o=json -I0 '.')
[ "$got" = '{"org_settings":[]}' ] || fail "with scarab.orgSettings=[] the server's file is '$got'"
got=$(yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_ORG_SETTINGS_FILE' <<<"$out")
[ -n "$got" ] || fail "SCARAB_ORG_SETTINGS_FILE is not set with scarab.orgSettings=[]"
grep -q 'checksum/org-settings' <<<"$(server_pod "$out")" || fail "[] does not restart the server"
out=$(helm template t "$chart" "${org[@]}")
got=$(hooks "$out")
[ "$got" = "ConfigMap t-scarab-config-check pre-upgrade -5
Job t-scarab-config-check pre-upgrade 0
Secret t-scarab-config-check pre-upgrade -5" ] || fail "the check's hooks are
$got"
dir=/etc/scarab/org-settings
got=$(yq -N 'select(.kind == "ConfigMap" and .metadata.name == "t-scarab") | .data.SCARAB_ORG_SETTINGS_FILE' <<<"$out")
[ "$got" = "$dir/org-settings.yaml" ] || fail "SCARAB_ORG_SETTINGS_FILE is '$got'"
got=$(yq -N ".spec.containers[0].volumeMounts[] | select(.mountPath == \"$dir\") | .name" <<<"$(server_pod "$out")")
[ "$got" = org-settings ] || fail "the server mounts '$got' at $dir"
file() { yq -N "select(.kind == \"ConfigMap\" and .metadata.name == \"$1\") | .data[\"$2\"]" <<<"$out"; }
for f in org-settings connections; do
  [ -n "$(file "t-scarab-$f" "$f.yaml")" ] || fail "the server's $f.yaml is empty"
  [ "$(file "t-scarab-$f" "$f.yaml")" = "$(file t-scarab-config-check "$f.yaml")" ] \
    || fail "the check and the server read another $f.yaml"
done
got=$(yq -o=json -I0 '.' <<<"$(file t-scarab-org-settings org-settings.yaml)")
[ "$got" = '{"org_settings":[{"environments":[{"approvers":[],"name":"on","protection":{"allowed_refs":[],"wait_timer_s":2592000}}],"org":"acme"}]}' ] \
  || fail "the org settings read back as $got"
got=$(yq -N 'select(.kind == "Secret" and .metadata.name == "t-scarab-config-check") | .stringData | to_entries | .[] | .key + "=" + .value' <<<"$out" | sort | xargs)
[ "$got" = "PGSSLMODE=verify-full SCARAB_DATABASE_URL=postgres://db/scarab SCARAB_GITHUB_APP_ID=7" ] \
  || fail "the check's Secret holds $got"
pod=$(yq -N '.spec.template' <<<"$(job "$out")")
got=$(yq -N '[.metadata.labels["app.kubernetes.io/name"], .spec.serviceAccountName // "none", .spec.automountServiceAccountToken, .spec.restartPolicy, (.spec.containers[0].args | join(" "))] | join(" ")' <<<"$pod")
[ "$got" = "scarab-config-check none false Never config check" ] || fail "the check's Pod is: $got"
got=$(yq -N '[.spec.volumes[] | .name + ":" + ((.secret.optional // .configMap.optional // "required") | tostring)] | join(" ")' <<<"$pod")
[ "$got" = "config-check:required ca:true" ] || fail "the check's volumes are: $got"
got=$(yq -N '[.spec.containers[0].volumeMounts[].name] | join(" ")' <<<"$pod")
[ "$got" = "config-check ca" ] || fail "the check mounts: $got"
got=$(yq -N '.spec.affinity | keys | join(" ")' <<<"$pod")
[ "$got" = nodeAffinity ] || fail "the check's affinity has: $got"
# Under `helm upgrade` a check that could not compare fails.
got=$(yq -N '.spec.template.spec.containers[0].args | join(" ")' <<<"$(job "$(helm template t "$chart" "${org[@]}" --is-upgrade)")")
[ "$got" = "config check --must-compare" ] || fail "on an upgrade the check runs: $got"
# `--reuse-values` from a chart that had no configCheck.
[ -n "$(hooks "$(helm template t "$chart" "${org[@]}" --set-json configCheck=null)")" ] || fail "no check with configCheck null"
# From a values file, whose whole numbers Helm may hold as floats.
values=$(mktemp)
printf 'scarab:\n  orgSettings:\n    - org: acme\n      environments:\n        - {name: live, protection: {wait_timer_s: 2592000}}\n' >"$values"
got=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x -f "$values" | grep -c 'wait_timer_s: 2592000$')
rm -f "$values"
[ "$got" = 2 ] || fail "a wait timer of 2592000 from a values file is not rendered whole, for the server and the check"

before=$(server_pod "$out")
[ "$before" != "$(server_pod "$(helm template t "$chart" "${org[@]}" --set 'scarab.orgSettings[0].org=globex')")" ] \
  || fail "a change of scarab.orgSettings does not change the server's Pod template"
[ -z "$(hooks "$(helm template t "$chart" "${org[@]}" --set configCheck.enabled=false)")" ] || fail "configCheck.enabled=false renders hooks"
# Neither list reads another kind of value as an empty list, which would hand
# back what the chart owns.
for key in orgSettings connections; do
  for value in '{"acme":{}}' '{}' '""' false 0; do
    if out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set-json "scarab.$key=$value" 2>&1); then
      fail "scarab.$key=$value rendered; want a failure"
    fi
    grep -q "scarab.$key is a list" <<<"$out" || fail "scarab.$key=$value fails with: $out"
  done
done

# With a Secret of your own the check refers to its database keys, each
# optional, and copies none of them.
out=$(helm template t "$chart" "${org[@]}" --set secrets.masterKey= --set secrets.databaseUrl= --set secrets.workspaceTokenSecret= --set secrets.existingSecret=mine)
got=$(yq -N '[.spec.template.spec.containers[0].env[] | select(.valueFrom) | .name + ":" + .valueFrom.secretKeyRef.name + ":" + (.valueFrom.secretKeyRef.optional | tostring)] | sort | join(" ")' <<<"$(job "$out")")
want=$(tr ' ' '\n' <<<"$depot_keys" | grep -E '^(SCARAB_DATABASE_URL|PG.*)$' | sed 's/$/:mine:true/' | sort | xargs)
[ "$got" = "$want" ] || fail "the check's references into existingSecret are
$got
want
$want"
if yq 'select(.metadata.annotations["helm.sh/hook"])' <<<"$out" | grep -q not-for-the-check; then
  fail "a value of the server reached the check"
fi

# 16. The check of the Data Depot.
[ -z "$(job "$plain")" ] || fail "a Job renders with depotVerify off"
verify=("${org[@]}" --set configCheck.enabled=false --set 'command={/x/scarab-server}' --set 'args={--flag}')
off=$(helm template t "$chart" "${verify[@]}")
on=$(helm template t "$chart" "${verify[@]}" --set depotVerify.enabled=true)
[ "$(server_pod "$off")" = "$(server_pod "$on")" ] || fail "depotVerify.enabled changes the server's Pod template"
got=$(yq -N '[.spec.backoffLimit, .spec.template.spec.restartPolicy, .spec.template.spec.automountServiceAccountToken,
  .spec.template.metadata.labels["app.kubernetes.io/name"], .spec.template.spec.containers[0].resources.limits.memory,
  (.spec.template.spec.containers[0].args | join(" "))] | join("|")' <<<"$(job "$on")")
want="0|Never|false|scarab-depot-verify|1Gi|--flag depot verify --max-mbps=50"
[ "$got" = "$want" ] || fail "the check of the Depot is
$got
want
$want"
as_server='[.serviceAccountName, .volumes, (.containers[0] | [.image, .command, .env, .envFrom, .volumeMounts, .securityContext])]'
got=$(job "$on" | yq -N -o=json ".spec.template.spec | $as_server")
want=$(server_pod "$on" | yq -N -o=json ".spec | $as_server")
[ "$got" = "$want" ] || fail "the check of the Depot does not have the server's configuration:
$(diff <(echo "$got") <(echo "$want"))"
name() { yq -N '.metadata.name' <<<"$(job "$1")"; }
out=$(helm template t "$chart" "${verify[@]}" --set depotVerify.enabled=true --set depotVerify.limit=0 --set-string depotVerify.after=0123)
got=$(yq -N '.spec.template.spec.containers[0].args | join(" ")' <<<"$(job "$out")")
[ "$got" = "--flag depot verify --max-mbps=50 --limit=0 --after=0123" ] || fail "depotVerify's options render as: $got"
[ "$(name "$out")" != "$(name "$on")" ] || fail "another depotVerify.limit keeps the Job's name"
out=$(helm template t "$chart" "${verify[@]}" --is-upgrade --set depotVerify.enabled=true --set scarab.projectRunCap=7)
[ "$(name "$out")" = "$(name "$on")" ] || fail "an unrelated upgrade gives the check of the Depot another name, which ends one that runs"
out=$(helm template t "$chart" "${verify[@]}" --set depotVerify.enabled=true --set fullnameOverride="$(printf 'n%.0s' {1..60})")
[ "$(name "$out" | tr -d '\n' | wc -c)" -le 63 ] || fail "the Job's name is too long: $(name "$out")"

# 17. The Job that repairs the Depot's records.
for off_as in '"off"' false null '""'; do
  out=$(helm template t "$chart" "${verify[@]}" --set-json "depotRepairRecords.mode=$off_as")
  [ -z "$(job "$out")" ] || fail "a Job renders with depotRepairRecords.mode=$off_as"
done
[ -z "$(job "$(helm template t "$chart" "${verify[@]}" --set-json depotRepairRecords=null)")" ] || fail "a Job renders with depotRepairRecords null"
out=$(helm template t "$chart" "${verify[@]}" --set depotRepairRecords.mode=trim-report)
[ "$(server_pod "$off")" = "$(server_pod "$out")" ] || fail "depotRepairRecords.mode changes the server's Pod template"
got=$(yq -N '[.spec.backoffLimit, .spec.template.metadata.labels["app.kubernetes.io/name"], .spec.template.spec.containers[0].resources.limits.memory,
  (.spec.template.spec.containers[0].args | join(" "))] | join("|")' <<<"$(job "$out")")
want="0|scarab-depot-repair-records|1Gi|--flag depot repair-records --mode=trim-report --max-wal-mb=512"
[ "$got" = "$want" ] || fail "depotRepairRecords.mode=trim-report renders as
$got
want
$want"
version=$(yq -r .appVersion "$chart/Chart.yaml")
  out=$(helm template t "$chart" "${verify[@]}" --set depotRepairRecords.mode=trim --set-string "depotRepairRecords.forVersion=$version" --set depotRepairRecords.freeDiskMb=3000 --set depotRepairRecords.serversChecked=true)
  got=$(yq -N '.spec.template.spec.containers[0].args | join(" ")' <<<"$(job "$out")")
  [ "$got" = "--flag depot repair-records --mode=trim --max-wal-mb=512 --free-disk-mb=3000 --servers-checked" ] || fail "depotRepairRecords.mode=trim renders as: $got"
# The docs' command, which renders this file alone from the values of a release
# (`null` when it has none), gives the Job of an upgrade.
trim_report=(--set depotRepairRecords.mode=trim-report --set secrets.workspaceTokenSecret=x)
got=$(name "$(echo null | helm template t "$chart" -f - "${trim_report[@]}" --show-only templates/depot-repair-records.yaml)")
want=$(name "$(helm template t "$chart" --is-upgrade "${trim_report[@]}" --set configCheck.enabled=false)")
[ "$got" = "$want" ] || fail "the documented command renders the Job $got; an upgrade renders $want"
# `trim` is for one version: that of the chart, or image.tag.
repair_trim=("${verify[@]}" --set depotRepairRecords.mode=trim --set depotRepairRecords.freeDiskMb=3000)
for wrong in "" --set-string=depotRepairRecords.forVersion=0.0.1 "--set-string=depotRepairRecords.forVersion=$version,image.tag=other"; do
  if out=$(helm template t "$chart" "${repair_trim[@]}" ${wrong:+"$wrong"} 2>&1); then
    fail "depotRepairRecords.mode=trim renders for another version ($wrong)"
  fi
  grep -q 'depotRepairRecords.forVersion' <<<"$out" || fail "depotRepairRecords.mode=trim for another version fails with: $out"
done
helm template t "$chart" "${repair_trim[@]}" --set-string depotRepairRecords.forVersion=other,image.tag=other >/dev/null || fail "depotRepairRecords.forVersion does not follow image.tag"
# Megabytes are whole numbers. In a values file they are floats.
repair_trim=("${verify[@]}" --set depotRepairRecords.mode=trim --set-string "depotRepairRecords.forVersion=$version")
for key in freeDiskMb maxWalMb; do
  for wrong in '"3GB"' '"3e3"' 0.5 '"-1"' 0; do
    if out=$(helm template t "$chart" "${repair_trim[@]}" --set-json depotRepairRecords.freeDiskMb=3000 --set-json "depotRepairRecords.$key=$wrong" 2>&1); then
      fail "depotRepairRecords.$key=$wrong renders"
    fi
    grep -q "depotRepairRecords.$key is" <<<"$out" || fail "depotRepairRecords.$key=$wrong fails with: $out"
  done
done
out=$(helm template t "$chart" "${repair_trim[@]}" -f <(printf 'depotRepairRecords: {freeDiskMb: 3000000, maxWalMb: 1000000}'))
got=$(yq -N '.spec.template.spec.containers[0].args | join(" ")' <<<"$(job "$out")")
[ "$got" = "--flag depot repair-records --mode=trim --max-wal-mb=1000000 --free-disk-mb=3000000" ] || fail "large numbers of depotRepairRecords render as: $got"
if out=$(helm template t "$chart" "${repair_trim[@]}" 2>&1); then
  fail "depotRepairRecords.mode=trim renders without freeDiskMb"
fi
grep -q 'depotRepairRecords.freeDiskMb' <<<"$out" || fail "depotRepairRecords.mode=trim without freeDiskMb fails with: $out"
out=$(helm template t "$chart" "${verify[@]}" --set depotRepairRecords.mode=exact-report)
got=$(yq -N '.spec.template.spec.containers[0].args | join(" ")' <<<"$(job "$out")")
[ "$got" = "--flag depot repair-records --mode=exact-report --max-wal-mb=512 --max-mbps=50" ] || fail "depotRepairRecords.mode=exact-report renders as: $got"
exact=("${verify[@]}" --set depotRepairRecords.mode=exact --set-string "depotRepairRecords.forVersion=$version" --set depotRepairRecords.freeDiskMb=3000)
out=$(helm template t "$chart" "${exact[@]}" --set retention.depotExpiry=report)
got=$(yq -N '.spec.template.spec.containers[0].args | join(" ")' <<<"$(job "$out")")
[ "$got" = "--flag depot repair-records --mode=exact --max-wal-mb=512 --max-mbps=50 --free-disk-mb=3000" ] || fail "depotRepairRecords.mode=exact renders as: $got"
refuses "depotRepairRecords.mode=exact with the default expiry" "set retention.depotExpiry to report" "${exact[@]}"
refuses "depotRepairRecords.mode=exact for another version" "depotRepairRecords.forVersion" "${exact[@]}" --set retention.depotExpiry=off --set-string depotRepairRecords.forVersion=0.0.1
refuses "depotRepairRecords.mode=exact without freeDiskMb" "depotRepairRecords.freeDiskMb" "${exact[@]}" --set retention.depotExpiry=off --set depotRepairRecords.freeDiskMb=
refuses "retention.depotExpiry=on with depotVerify" "depotVerify.enabled" "${verify[@]}" --set retention.depotExpiry=on --set depotVerify.enabled=true
out=$(helm template t "$chart" "${verify[@]}" --set retention.depotExpiry=on --set depotVerify.enabled=true --set depotVerify.withExpiryOn=true)
[ "$(name "$out")" = "$(name "$on")" ] || fail "depotVerify.withExpiryOn does not render the check of the Depot with expiry on"
refuses "depotVerify.withExpiryOn with depotRepairRecords" "depotRepairRecords.mode=trim-report" "${verify[@]}" --set retention.depotExpiry=on --set depotVerify.withExpiryOn=true --set depotRepairRecords.mode=trim-report
refuses "retention.depotExpiry=on with depotRepairRecords" "depotRepairRecords.mode=trim-report" "${verify[@]}" --set retention.depotExpiry=on --set depotRepairRecords.mode=trim-report
for wrong in '"on"' true '"report"' '"yes-please"'; do
  refuses "depotRepairRecords.mode=$wrong" "it takes off, trim-report, trim, exact-report or exact" "${verify[@]}" --set-json "depotRepairRecords.mode=$wrong"
done
# Long names: the Job's becomes a label of its Pod, and a label has 63 characters.
long=$(printf 'n%.0s' {1..60})
out=$(helm template t "$chart" "${verify[@]}" --set depotRepairRecords.mode=trim-report --set "fullnameOverride=$long" --set "nameOverride=$long")
for got in "$(name "$out")" "$(yq -N '.spec.template.metadata.labels["app.kubernetes.io/name"]' <<<"$(job "$out")")"; do
  [[ ${#got} -le 63 && $got == *-depot-repair-records* ]] || fail "a name of the Job that repairs the records is $got"
done

# 18. The alerts.
[ -z "$(yq 'select(.kind == "PrometheusRule")' <<<"$plain")" ] || fail "a PrometheusRule renders by default"
refuses "prometheusRule without a ServiceMonitor" "prometheusRule.selector" --set prometheusRule.enabled=true
alerts() { # <helm args...>: the name of each alert and its expression, one a line
  helm template t "$chart" --set secrets.workspaceTokenSecret=x --set prometheusRule.enabled=true "$@" --show-only templates/prometheusrule.yaml |
    yq '.spec.groups[].rules[] | .alert + " " + .expr'
}
monitored=(--set serviceMonitor.enabled=true)
got=$(alerts "${monitored[@]}" | cut -d' ' -f1 | xargs)
want="ScarabNotReady ScarabSchedulerStalled ScarabAuditRecordLost ScarabOutboxDeep ScarabForgeStatusDeadLettered"
[ "$got" = "$want" ] || fail "the alerts without a webhook are: $got"
webhook=(--set events.webhook.url=https://e.example --set secrets.eventsWebhookSecret=whsec_x)
got=$(alerts "${monitored[@]}" "${webhook[@]}" | cut -d' ' -f1 | xargs)
[ "$got" = "$want ScarabEventRelayBehind ScarabEventRelayStopped ScarabEventRefused" ] || fail "the alerts with a webhook are: $got"
[ "$(alerts "${monitored[@]}" --set prometheusRule.rules=null --set secrets.existingSecret=s | wc -l | tr -d ' ')" = 8 ] \
  || fail "the values of an older chart, or an existing Secret, leave alerts out"
got=$(alerts "${monitored[@]}" "${webhook[@]}" --set prometheusRule.rules.outboxDeep.above=2000000 --set prometheusRule.rules.notReady.enabled=false)
grep -q '^ScarabNotReady' <<<"$got" && fail "prometheusRule.rules.notReady.enabled=false leaves the alert in"
grep -qF '> 2000000' <<<"$got" || fail "prometheusRule.rules.outboxDeep.above does not reach the alert: $got"
# Each series in braces, and none without this install's labels.
[ "$(grep -o '{[^}]*}' <<<"$got" | sort -u)" = '{job="t-scarab", namespace="default"}' ] || fail "an alert looks at other series: $got"
grep -qE '(scarab_[a-z_]+|up)([^a-z_{]|$)' <<<"$got" && fail "an alert has a series without labels: $got"
got=$(alerts --set-string 'prometheusRule.selector=job="mine"')
[ "$(grep -o '{[^}]*}' <<<"$got" | sort -u)" = '{job="mine"}' ] || fail "prometheusRule.selector does not reach the alerts: $got"
# A release for one role. Only three roles schedule and send events, and any of
# their releases may hold the lease: it is looked for in the namespace.
for role in api webhook; do
  got=$(alerts "${monitored[@]}" "${webhook[@]}" --set scarab.role=$role)
  grep -qE 'scheduler|event_relay' <<<"$got" && fail "scarab.role=$role renders an alert about what it does not run: $got"
done
for role in scheduler executor; do
  got=$(alerts "${monitored[@]}" "${webhook[@]}" --set scarab.role=$role)
  grep -qF 'absent(scarab_scheduler_last_pass_age_seconds{namespace="default"})' <<<"$got" || fail "scarab.role=$role looks for the scheduler lease in its own release only: $got"
  grep -qF 'sum(scarab_event_relay_leader{namespace="default"})' <<<"$got" || fail "scarab.role=$role looks for who sends events in its own release only: $got"
  grep -qF 'up{job="t-scarab", namespace="default"}' <<<"$got" || fail "scarab.role=$role: ScarabNotReady looks at other releases: $got"
done

# 19. The port of /metrics: one of its own by default.
pick() { yq "select(.kind == \"$1\" and .metadata.name == \"$2\")" <<<"$out" | yq "$3" -o=json -I=0; }
for unset in '""' null; do
  out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set serviceMonitor.enabled=true --set-json "metrics.port=$unset")
  grep -qE 'SCARAB_METRICS_ADDR|t-scarab-metrics|name: metrics' <<<"$out" && fail "metrics.port=$unset renders a port for /metrics"
  [ "$(pick ServiceMonitor t-scarab '.spec.endpoints[0].port')" = '"http"' ] || fail "the ServiceMonitor does not read the API's port with metrics.port=$unset"
done
helm template t "$chart" --set metrics=null >/dev/null || fail "the values of an older chart, without metrics, do not render"
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set serviceMonitor.enabled=true --set plugins.enabled=true --set service.type=LoadBalancer --set workspace.replicaCount=2)
[ "$(pick ConfigMap t-scarab .data.SCARAB_METRICS_ADDR)" = '"0.0.0.0:9090"' ] || fail "metrics.port does not reach SCARAB_METRICS_ADDR"
[ "$(pick Deployment t-scarab '[.spec.template.spec.containers[0].ports[] | select(.name == "metrics") | .containerPort]')" = "[9090]" ] || fail "the server's Pod has no port named metrics"
[ "$(pick Service t-scarab '[.spec.ports[].name]')" = '["http"]' ] || fail "the main Service, which can be a load balancer, has the port of /metrics"
[ "$(pick Service t-scarab-metrics '[.spec.type, .spec.ports[0].port, .spec.ports[0].name]')" = '["ClusterIP",9090,"metrics"]' ] || fail "the Service of /metrics is $(pick Service t-scarab-metrics .spec)"
[ "$(pick ServiceMonitor t-scarab '.spec.endpoints[0] | [.port, .relabelings[0].targetLabel, .relabelings[0].replacement]')" = '["metrics","job","t-scarab"]' ] \
  || fail "the ServiceMonitor does not follow metrics.port: $(pick ServiceMonitor t-scarab .spec)"
[ "$(pick NetworkPolicy t-scarab-broker-ingress '[.spec.ingress[] | select(has("from") | not) | .ports[].port]')" = '["http","metrics"]' ] \
  || fail "the NetworkPolicy of the broker drops what Prometheus asks the server"
# What the Depot's ServiceMonitor selects: its Service, and none of the replicas'.
[ "$(pick ServiceMonitor t-scarab-workspace '[.spec.endpoints[0].port, .spec.selector.matchExpressions[0].operator]')" = '["http","DoesNotExist"]' ] || fail "no ServiceMonitor reads the Data Depot"
key=$(pick ServiceMonitor t-scarab-workspace '.spec.selector.matchExpressions[0].key')
got=$(yq -N "select(.kind == \"Service\" and .metadata.labels[\"app.kubernetes.io/name\"] == \"scarab-workspace\" and (.metadata.labels | has($key) | not)) | .metadata.name" <<<"$out" | xargs)
[ "$got" = t-scarab-workspace ] || fail "the Depot's ServiceMonitor selects the Services: $got"
refuses "metrics.port on the API's port" "the port of the API" --set metrics.port=8080
refuses "metrics.port on the broker's port" "plugins.brokerPort" --set metrics.port=8090 --set plugins.enabled=true
for wrong in 0 70000 9090/tcp; do
  refuses "metrics.port=$wrong" "from 1 to 65535" --set "metrics.port=$wrong"
done

# 20. The access log, on unless it is set to off. An unquoted `off` is a boolean in YAML.
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x)
[ "$(pick ConfigMap t-scarab .data.SCARAB_ACCESS_LOG)" = '"sensitive"' ] || fail "the access log is not on by default"
for unset in '""' null; do
  helm template t "$chart" --set secrets.workspaceTokenSecret=x --set-json "scarab.accessLog=$unset" | grep -q SCARAB_ACCESS_LOG && fail "scarab.accessLog=$unset renders SCARAB_ACCESS_LOG"
done
for mode in sensitive off '"off"'; do
  out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x -f <(echo "scarab: {accessLog: $mode}"))
  [ "$(pick ConfigMap t-scarab .data.SCARAB_ACCESS_LOG)" = "\"${mode//\"/}\"" ] || fail "scarab.accessLog: $mode does not reach SCARAB_ACCESS_LOG"
done
for wrong in all true; do
  refuses "scarab.accessLog=$wrong" "it takes sensitive or off" --set "scarab.accessLog=$wrong"
done

# 21. The client address, kept only when asked, and the link to a privacy notice.
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x)
grep -qE 'SCARAB_AUDIT_CLIENT_ADDRESS|SCARAB_PRIVACY_NOTICE_URL' <<<"$out" && fail "the client address is kept, or a privacy notice shown, by default"
helm template t "$chart" --set secrets.workspaceTokenSecret=x --set scarab.audit=null >/dev/null || fail "the values of an older chart, without scarab.audit, do not render"
out=$(helm template t "$chart" --set secrets.workspaceTokenSecret=x --set scarab.audit.clientAddress=true --set ingress.enabled=true --set scarab.clientIpHeader=X-Real-IP --set 'scarab.trustedProxies={192.0.2.16/28}' --set scarab.privacyNoticeUrl=https://acme.example/privacy)
[ "$(pick ConfigMap t-scarab '[.data.SCARAB_AUDIT_CLIENT_ADDRESS, .data.SCARAB_PRIVACY_NOTICE_URL]')" = '["true","https://acme.example/privacy"]' ] || fail "scarab.audit.clientAddress or scarab.privacyNoticeUrl does not reach the server"
refuses "the ingress's address recorded for every client" "Set scarab.clientIpHeader" --set scarab.audit.clientAddress=true --set ingress.enabled=true
refuses "scarab.audit.clientAddress=full" "it takes true or false" --set scarab.audit.clientAddress=full
refuses "a privacy notice over http" "it takes an https:// address" --set scarab.privacyNoticeUrl=http://acme.example

echo "chart_render_check: SCARAB_UI_URL, the provider secrets, the step namespace, the placement config, the step Pod admission policy, the server's startupProbe, the webhook delivery retention, the Depot's expiry, the plugin placement, the cloud identity keys, the credential server image, the providers' login, the helper images, the inode floor, the node metadata policies, the Depot's environment, the org settings, the check before an upgrade, the check of the Data Depot, the repair of its records, the alerts, the port of /metrics, the access log and the client address render as expected"
