#!/usr/bin/env bash
# The signed-in pass of `just test e2e` (deploy/kind/e2e.sh runs it, last): the
# cases that need a person. The e2e release runs dev-insecure: it has no login
# and no token store, so no passkey is asked for and a plugin's endpoint answers
# 404. This pass turns login on for a few minutes and then puts the release back
# on its e2e values:
#
#   1. still dev-insecure, where no call needs a passkey: enable
#      <org>/verify-ui on a fresh connection, and install the published MCP
#      plugin (plugins/mcp.env, by digest) twice. The second installation's
#      manifest does not give its `trigger_run` operation `run.read`
#      (forgejo.sh seeds both manifests);
#   2. helm upgrade: people sign in through the in-cluster Forgejo, over its
#      https address, and the OAuth authorization server is on. The UI's origin
#      is http://localhost:<port>, a port-forward to the server's Service:
#      browsers give passkeys to localhost, not to an IP address;
#   3. ui/scarab-web-ui/e2e-live/passkey.spec.ts and no-role.spec.ts, then
#      crates/scarab-e2e/tests/mcp_file_reuse.rs;
#   4. however the pass ends: helm upgrade back to the saved e2e values, and
#      the two installations stopped through the API.
#
# Both upgrades roll the server; the Depot keeps its configuration. The people
# are new Forgejo users each time: a passkey enrolled by an earlier run's
# browser is gone with that browser, and a person who holds a passkey can add
# another only by confirming with it. Reading needs a role (the chart's
# default), so each has what their case needs: two are owners in
# scarab.oauth.owners, and the newcomer has nothing until one of them gives it.
#
# What a run leaves: three Forgejo users, one OAuth application (reused), the
# Secret scarab-oauth-forgejo (reused), two stopped plugin installations, and
# the rows of the e2e database.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"
# shellcheck source=deploy/kind/plugins/mcp.env
. "$here/plugins/mcp.env"
state="$here/.state"
chart="$repo_root/deploy/helm/scarab"
ui="$repo_root/ui/scarab-web-ui"

need curl; need python3; need npm; need openssl
step() { echo "==> $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
json() { python3 -I -c "import json,sys; d=json.load(sys.stdin); print(eval(sys.argv[1], {'d': d}))" "$1"; }

[ "$(cat "$state/mode" 2>/dev/null || true)" = e2e ] \
  || die "the release is not in e2e mode; run this through \`just test e2e signed-in\`"
org="${SCARAB_E2E_UI_ORG:?run this through \`just test e2e signed-in\`}"
repo="${SCARAB_E2E_UI_REPO:?}"
forgejo_https="${SCARAB_TEST_FORGEJO_HTTPS_URL:?}"
scarab_addr
api="$base"

umask 077
work="$(mktemp -d "$state/signed-in.XXXXXX")"
switched=0
installed=""

# put_back: the release on its e2e values again, and rolled out.
put_back() {
  hc upgrade "$release" "$chart" -n "$ns" -f "$work/e2e-values.json" --force-conflicts >/dev/null \
    && kc rollout status -n "$ns" deploy/"$release" --timeout=180s \
    && kc rollout status -n "$ns" statefulset/"$release-workspace" --timeout=180s
}
stop_plugin() { # $1 the installation's name; dev-insecure only
  curl -sf -o /dev/null -X POST "$api/v1/orgs/$org/plugins/$1/kill" -H 'content-type: application/json' -d '{}'
}
# The cluster calls run in subshells: kc exits when the cluster is gone, and
# that must not skip the rest or replace the exit code.
cleanup() {
  local code=$? name
  stop_forwards
  if [ "$code" -ne 0 ]; then
    echo "---- tail of the server log ----" >&2
    ( kc logs -n "$ns" deploy/"$release" --tail=100 >&2 ) || true
  fi
  if [ "$switched" = 1 ]; then
    step "putting the release back on its e2e values"
    if ! ( put_back ); then
      echo "FAIL: the release still has login on; \`just test e2e\` or \`just stack up\` puts it back" >&2
      [ "$code" -ne 0 ] || code=1
    fi
  fi
  for name in $installed; do
    ( for _ in $(seq 1 30); do stop_plugin "$name" && exit 0; sleep 1; done; exit 1 ) \
      || echo "warning: could not stop the plugin $org/$name" >&2
  done
  rm -rf "$work"
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- 1. what needs no person --------------------------------------------------
conn="$(bash "$here/libs.sh" connection "$org")" || fail "making $org's Forgejo connection"
curl -sf -o /dev/null -X POST "$api/v1/connections/$conn/repos" -H 'content-type: application/json' \
  -d "{\"owner\":\"$org\",\"name\":\"$repo\"}" || fail "enabling $org/$repo"

# A run that was killed left its installations running.
for old in $(curl -sf "$api/v1/orgs/$org/plugins" | python3 -I -c '
import json, re, sys
d = json.load(sys.stdin)
rows = d if isinstance(d, list) else next(v for v in d.values() if isinstance(v, list))
print("\n".join(r["name"] for r in rows if r["state"] == "enabled" and re.fullmatch(r"mcp-(full|narrow)-\d+", r["name"])))
'); do
  step "stopping $old, which an earlier run left enabled"
  stop_plugin "$old" || fail "could not stop $old"
done

libs_commit="$(cat "$state/libs/$org.commit" 2>/dev/null || true)"
[ -n "$libs_commit" ] || fail "forgejo.sh seeded no $org/scarab-libs"
stamp="$(date +%s)"
install_mcp() { # $1 the installation's name, $2 the manifest's directory; sets mcp_id
  local source fetched sha out
  source="scarab-forgejo.$ns.svc.cluster.local/$org/scarab-libs//$2/manifest.json@$libs_commit"
  step "installing $source as $org/$1"
  fetched="$(curl -sf -X POST "$api/v1/orgs/$org/plugin-fetch" -H 'content-type: application/json' \
    -d "{\"source\":\"$source\",\"connection\":\"$conn\"}")" || fail "fetching $source refused"
  sha="$(echo "$fetched" | json 'd["manifest_sha256"]')"
  out="$(curl -sS -X POST "$api/v1/orgs/$org/plugins" -H 'content-type: application/json' \
    -d "{\"name\":\"$1\",\"image\":\"$PLUGIN_MCP_IMAGE\",\"source\":\"$source\",\"connection\":\"$conn\",\"manifest_sha256\":\"$sha\"}")"
  mcp_id="$(echo "$out" | json 'd["id"]' 2>/dev/null)" || fail "installing $1 refused: $out"
  installed="$installed $1"
}
wait_running() { # $1 the installation's name
  local st status probed i
  for i in $(seq 1 150); do
    st="$(curl -sf "$api/v1/orgs/$org/plugins/$1")" || fail "reading $1"
    status="$(echo "$st" | json 'd["runtime_status"]')"
    probed="$(echo "$st" | json 'd["probe_passed_at"] is not None')"
    [ "$status" = running ] && [ "$probed" = True ] && return 0
    case "$status" in probe_failed|error)
      fail "$1: runtime_status=$status: $(echo "$st" | json 'd["runtime_message"]')" ;;
    esac
    sleep 2
  done
  fail "$1 never ran with a passed probe (runtime_status=$status, probe passed: $probed)"
}
install_mcp "mcp-full-$stamp" mcp; full_id="$mcp_id"
install_mcp "mcp-narrow-$stamp" mcp-without-run-read; narrow_id="$mcp_id"
wait_running "mcp-full-$stamp"
wait_running "mcp-narrow-$stamp"

# --- 2. login on ----------------------------------------------------------------
forward scarab-forgejo 3000
forgejo="http://127.0.0.1:$fwd_port"
printf 'authorization: token %s\n' "${SCARAB_TEST_FORGEJO_TOKEN:?}" > "$work/forgejo-auth"
fj() { # $1 method, $2 path, the JSON body on stdin
  curl -sS -f -X "$1" -H "@$work/forgejo-auth" -H 'content-type: application/json' --data @- "$forgejo/api/v1$2"
}
person="person-$stamp"; giver="giver-$stamp"; newcomer="newcomer-$stamp"
person_password="$(openssl rand -hex 16)"
step "Forgejo users to sign in as: $person, $giver, $newcomer"
for who in "$person" "$giver" "$newcomer"; do
  printf '{"username":"%s","password":"%s","email":"%s@verify.invalid","must_change_password":false}' \
    "$who" "$person_password" "$who" | fj POST /admin/users >/dev/null || fail "creating $who"
done

port="$(free_port)"
app_name=scarab-e2e-login
app="{\"name\":\"$app_name\",\"redirect_uris\":[\"http://localhost:$port/v1/auth/callback\"],\"confidential_client\":true}"
app_id="$(curl -sS -f -H "@$work/forgejo-auth" "$forgejo/api/v1/user/applications/oauth2?limit=50" \
  | json 'next((a["id"] for a in d if a["name"] == "'"$app_name"'"), "")')"
# An update gives the application a new secret, as making it does.
if [ -n "$app_id" ]; then
  printf '%s' "$app" | fj PATCH "/user/applications/oauth2/$app_id" > "$work/app.json"
else
  printf '%s' "$app" | fj POST /user/applications/oauth2 > "$work/app.json"
fi
client_id="$(json 'd["client_id"]' < "$work/app.json")"
json 'd["client_secret"]' < "$work/app.json" | tr -d '\n' > "$work/client-secret"
[ -s "$work/client-secret" ] || fail "Forgejo gave no client secret"
kc create secret generic scarab-oauth-forgejo -n "$ns" --from-file="client-secret=$work/client-secret" \
  --dry-run=client -o yaml | kc apply -f - >/dev/null

hc get values "$release" -n "$ns" -o json > "$work/e2e-values.json"
[ "$(json 'd["scarab"]["devInsecure"]' < "$work/e2e-values.json")" = True ] \
  || fail "the release is not on its e2e values (an earlier signed-in pass was killed?); run \`just test e2e signed-in\`"
openssl rand -hex 32 | tr -d '\n' > "$work/refresh-key"
V_CLIENT_ID="$client_id" V_OWNERS="$person $giver" V_PORT="$port" V_FORGEJO="$forgejo_https" \
python3 -I - "$work/refresh-key" > "$work/login-values.json" <<'PY'
import json, os, sys
e = os.environ
forgejo = e["V_FORGEJO"].rstrip("/")
json.dump({
    "scarab": {
        "devInsecure": False,
        "uiUrl": "http://localhost:" + e["V_PORT"],
        "oauth": {
            "owners": ["forgejo:" + who for who in e["V_OWNERS"].split()],
            "providers": [{
                "id": "forgejo",
                "name": "Forgejo",
                "clientId": e["V_CLIENT_ID"],
                "authorizeUrl": forgejo + "/login/oauth/authorize",
                "tokenUrl": forgejo + "/login/oauth/access_token",
                "userinfoUrl": forgejo + "/api/v1/user",
                "scopes": "read:user",
                "clientSecret": {"name": "scarab-oauth-forgejo", "key": "client-secret"},
            }],
        },
    },
    "oauthServer": {"enabled": True},
    "secrets": {"oauthRefreshKey": open(sys.argv[1]).read()},
}, sys.stdout)
PY
step "helm upgrade: login through the in-cluster Forgejo"
switched=1
hc upgrade "$release" "$chart" -n "$ns" -f "$work/e2e-values.json" -f "$work/login-values.json" \
  --force-conflicts >/dev/null
kc rollout status -n "$ns" deploy/"$release" --timeout=180s

# The UI's address. A forward can still reach the old Pod while it ends, so
# this waits for a server that offers the login.
site="http://localhost:$port"
log="$state/forward-signed-in.log"
: > "$log"
fwd_pid=""
signed_in_server() {
  curl -sf -m 5 "$site/v1/auth/providers" 2>/dev/null | grep -q '"id":"forgejo"'
}
for i in $(seq 1 30); do
  fwd_port="$port"
  if [ -z "$fwd_pid" ] || ! kill -0 "$fwd_pid" 2>/dev/null; then
    forward_open "$release" 80 "$log" || true
  fi
  signed_in_server && break
  [ "$i" = 30 ] && { cat "$log" >&2; fail "no server with login answers at $site"; }
  kill "$fwd_pid" 2>/dev/null || true
  wait "$fwd_pid" 2>/dev/null || true
  sleep 2
done
echo "    $site offers the Forgejo login"

# --- 3. the cases ----------------------------------------------------------------
rc=0
forward scarab-forgejo-tls 443; tls_port="$fwd_port"
step "a passkey enrolled and asked for, and a first role given, in the browser"
[ -d "$ui/node_modules" ] || npm --prefix "$ui" ci
( cd "$ui" && npx playwright install chromium )
SCARAB_E2E_URL="$site" \
SCARAB_E2E_FORGEJO_TLS_PORT="$tls_port" \
SCARAB_E2E_PERSON="$person" \
SCARAB_E2E_PERSON_PASSWORD="$person_password" \
SCARAB_E2E_GIVER="$giver" \
SCARAB_E2E_NEWCOMER="$newcomer" \
  npm --prefix "$ui" run test:e2e-live -- passkey.spec.ts no-role.spec.ts \
  || { rc=1; echo "==> FAILED: passkey and no-role"; }

# A forward of this script's own: crash_resume, before this pass, restarts the
# node's containerd, which can end e2e.sh's.
forward scarab-postgres 5432
step "trigger_run with run:<id> through the MCP plugin"
public_url="$(kc get configmap "$release" -n "$ns" -o jsonpath='{.data.SCARAB_PUBLIC_URL}')"
SCARAB_E2E_URL="$site" \
SCARAB_E2E_DATABASE_URL="postgres://scarab:scarab@127.0.0.1:$fwd_port/scarab_e2e" \
SCARAB_E2E_PUBLIC_URL="$public_url" \
SCARAB_E2E_MCP_INSTALLATION="$full_id" \
SCARAB_E2E_MCP_INSTALLATION_WITHOUT_RUN_READ="$narrow_id" \
  cargo nextest run --no-tests=fail -p scarab-e2e --test mcp_file_reuse --run-ignored all \
  || { rc=1; echo "==> FAILED: mcp-file-reuse"; }
exit "$rc"
