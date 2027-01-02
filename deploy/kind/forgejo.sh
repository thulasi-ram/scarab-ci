#!/usr/bin/env bash
# Seed the in-cluster Forgejo (deploy/kind/forgejo.yaml) for the Forgejo cases
# of `just test e2e` (git-bug 3863d5e). deploy/kind/up.sh runs it in every mode,
# after Forgejo is rolled out:
#   - an admin user + an API access token
#   - enough repos to force `list_accessible_repos` onto a second page
#   - the working repos with a `.scarab/ci.yaml` on `main`
#   - an org repo reached by a team member and a collaborator (ADR-0069 s7)
#   - the empty repo the Cache probe of `just test chaos` writes its pipeline to
#   - with FORGEJO_HTTPS_URL set (e2e mode): the private repos of the
#     forge_token cases, one with a submodule at that URL
#   - `<owner>/scarab-libs` for each org the stack installs libraries or
#     plugins into (the admin `scarab-admin`, SCARAB_DEV_ORG and
#     PLUGIN_VERIFY_ORG): the pinned copies of Scarab's clone and build
#     libraries (scripts/pin_libraries.sh), the notify library, and the Argo
#     CD plugin's manifest. deploy/kind/libs.sh installs from it through a
#     connection, so no install reads github.com. An org reads only its own repositories through its
#     connection, so each org has its own copy, owned by a Forgejo user of
#     the org's name (only the admin's own copy counts toward the repo total
#     the pagination case expects).
#
# Writes deploy/kind/.state/forgejo.env (mode 600): the SCARAB_TEST_FORGEJO_*
# contract the tests read, minus the two host-side values the e2e recipe adds
# (its own port-forward URL and the probed host address hooks reach the
# capture listener at).
#
# Idempotent. Every cluster call goes through lib.sh's kc.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"   # forward, stop_forwards
state="$here/.state"
trap 'stop_forwards' EXIT

need curl; need python3; need git

owner=scarab-admin
admin_email=scarab-admin@verify.invalid
# Random per stack, kept in .state.
password="$(cat "$state/forgejo-admin-password")"
webhook_secret="$(cat "$state/forgejo-webhook-secret")"
# MUST exceed the adapter's page size (50), so `list_accessible_repos` is forced
# onto a second page: an unpaginated implementation passes a one-page test and
# then truncates a real pick-list.
pad_repos=55
hook_repo="verify-hook"
onboard_repo="verify-onboard"
# ADR-0076 live case: a Pipeline that invokes an installed library, and one
# that reads event.branch (a branch named with `;` must refuse only that one).
library_repo="verify-library"
private_repo="verify-private"
sub_repo="verify-sub"
https_url="${FORGEJO_HTTPS_URL:-}"
server_base="http://scarab-forgejo.$ns.svc.cluster.local:3000"

forward scarab-forgejo 3000
base="http://127.0.0.1:$fwd_port"

echo "==> waiting for the Forgejo API"
# Any answer below 500 means Forgejo is serving.
forgejo_up() {
  local code
  code="$(curl -s -o /dev/null -w '%{http_code}' "$base/api/v1/version" 2>/dev/null || true)"
  [ -n "$code" ] && [ "$code" != 000 ] && [ "$code" -lt 500 ]
}
for _ in $(seq 1 90); do
  if forgejo_up; then break; fi
  sleep 1
done
forgejo_up || { kc logs -n "$ns" deploy/scarab-forgejo --tail 50 >&2 || true; die "Forgejo did not come up"; }

# The `forgejo` CLI inside the container, as the `git` user (it refuses root).
fj() {
  kc exec -n "$ns" deploy/scarab-forgejo -c forgejo -- \
    su-exec git forgejo --config /data/gitea/conf/app.ini "$@"
}

echo "==> ensuring admin user '$owner'"
if ! fj admin user create --admin --username "$owner" --password "$password" \
      --email "$admin_email" --must-change-password=false >/dev/null 2>&1; then
  # It exists. Set the password anyway: .state may have been recreated.
  fj admin user change-password --username "$owner" --password "$password" \
    --must-change-password=false >/dev/null
fi

# The token endpoints take basic auth only. The credentials go to curl on
# stdin (a config file), not argv.
basic() { # curl args...: as the admin user, with basic auth
  printf 'user = "%s:%s"\n' "$owner" "$password" | curl -s -K - "$@"
}
echo "==> revoking earlier scarab-kind-* tokens"
# One is minted per run; without this they pile up, each with every scope.
for _ in $(seq 1 20); do   # a page at a time, until none is left
  old_tokens="$(basic "$base/api/v1/users/$owner/tokens?limit=50" | python3 -I -c '
import json, sys
try:
    rows = json.load(sys.stdin)
except ValueError:
    rows = []
for t in rows if isinstance(rows, list) else []:
    if t.get("name", "").startswith("scarab-kind-"):
        print(t["name"])
')"
  [ -n "$old_tokens" ] || break
  for t in $old_tokens; do
    basic -o /dev/null -X DELETE "$base/api/v1/users/$owner/tokens/$t"
  done
done

echo "==> minting an API access token"
# Token names must be unique per user, so name each run's token for the run.
token="$(fj admin user generate-access-token --username "$owner" \
           --token-name "scarab-kind-$(date +%s)-$$" --scopes all --raw | tr -d '[:space:]')"
[ -n "$token" ] || die "could not mint a Forgejo access token"

if [ -n "$https_url" ]; then
  # Through its own certificate, under the name in it, as the server and the
  # step Pods reach it.
  echo "==> checking Forgejo at $https_url"
  https_host="${https_url#https://}"
  forward scarab-forgejo-tls 443
  curl -sS -o /dev/null -f --retry 5 --retry-delay 1 --retry-all-errors --max-time 10 \
    --cacert "$state/forgejo-tls/ca.crt" --connect-to "$https_host:443:127.0.0.1:$fwd_port" \
    -H "authorization: token $token" "$https_url/api/v1/version" \
    || { kc logs -n "$ns" deploy/scarab-forgejo-tls --tail 20 >&2 || true
         die "Forgejo does not answer at $https_url with the stack's certificate"; }
fi

api() { curl -s -H "authorization: token $token" -H "content-type: application/json" "$@"; }

# Create a repo unless it already exists. $2=auto_init, $3=private (default false).
ensure_repo() {
  local name="$1" auto_init="$2" private="${3:-false}" o="${REPO_OWNER:-$owner}" code url
  code="$(api -o /dev/null -w '%{http_code}' "$base/api/v1/repos/$o/$name")"
  [ "$code" = "200" ] && return 0
  url="$base/api/v1/user/repos"
  [ "$o" = "$owner" ] || url="$base/api/v1/admin/users/$o/repos"
  api -o /dev/null -X POST \
    -d "{\"name\":\"$name\",\"auto_init\":$auto_init,\"default_branch\":\"main\",\"private\":$private}" \
    "$url"
}
# Create the file on main, or update it when its content differs (so a seed
# edited here reaches an existing cluster).
put_file() {
  local repo="$1" path="$2" content="$3" o="${REPO_OWNER:-$owner}" b64 sha
  b64="$(printf '%s' "$content" | python3 -I -c 'import base64,sys;sys.stdout.write(base64.b64encode(sys.stdin.buffer.read()).decode())')"
  # The current file's sha when it exists, "same" when it already holds this
  # content, empty when there is none.
  sha="$(api "$base/api/v1/repos/$o/$repo/contents/$path?ref=main" | V_WANT="$b64" python3 -I -c '
import base64, json, os, sys
try:
    f = json.load(sys.stdin)
except ValueError:
    sys.exit(0)
if not isinstance(f, dict) or "sha" not in f:
    sys.exit(0)
have = base64.b64decode(f.get("content") or "")
print("same" if have == base64.b64decode(os.environ["V_WANT"]) else f["sha"])
')"
  case "$sha" in
    same) ;;
    '') api -o /dev/null -X POST -d "{\"content\":\"$b64\",\"message\":\"seed $path\",\"branch\":\"main\"}" \
          "$base/api/v1/repos/$o/$repo/contents/$path" ;;
    *) echo "    updating $repo/$path"
       api -o /dev/null -X PUT -d "{\"content\":\"$b64\",\"sha\":\"$sha\",\"message\":\"seed $path\",\"branch\":\"main\"}" \
          "$base/api/v1/repos/$o/$repo/contents/$path" ;;
  esac
}

echo "==> seeding the working repos"
ensure_repo "$hook_repo" true
ensure_repo "$onboard_repo" true
# The pipeline the onboarding case's push must trigger. One step, no clone:
# the assertion is that a Run is CREATED from a real delivery.
ci_yaml=$(cat <<'YAML'
on:
  push: {}
steps:
  - id: verify
    image: busybox:latest
    security:
      run_as_root: true
    command: ["sh", "-c", "echo forgejo verification run"]
YAML
)
for r in "$hook_repo" "$onboard_repo"; do
  put_file "$r" ".scarab/ci.yaml" "$ci_yaml"
done
ensure_repo "$library_repo" true
put_file "$library_repo" ".scarab/ci.yaml" "$(cat <<'YAML'
on:
  push: {}
steps:
  - id: say
    invoke: lib:thulasi-ram/notify
    with: { channel: verify }
YAML
)"
put_file "$library_repo" ".scarab/branch.yaml" "$(cat <<'YAML'
on:
  push: {}
steps:
  - id: show
    image: busybox:latest
    security:
      run_as_root: true
    env:
      - [BRANCH, "${{ event.branch }}"]
    command: ["sh", "-c", "echo \"branch=$BRANCH\""]
YAML
)"

echo "==> seeding $pad_repos filler repos (forces a second /user/repos page)"
for i in $(seq -f '%03g' 1 "$pad_repos"); do
  ensure_repo "verify-pad-$i" false
done
total=$((pad_repos + 3))

# ADR-0069 s7: an ORG repo reached three ways (the org's owner, a write TEAM
# member, a read COLLABORATOR), so the live tier can check that
# `list_collaborators` assembles everyone with access, keyed by the numeric id
# `/api/v1/user` reports at sign-in.
team_org="verify-org"
team_repo="team-repo"
team_member="tess"
collaborator="colin"
echo "==> seeding $team_org/$team_repo (owner + team member + collaborator)"
for u in "$team_member" "$collaborator"; do
  # A user that exists gets the password anyway, as the admin does above.
  fj admin user create --username "$u" --password "$password" \
    --email "$u@verify.invalid" --must-change-password=false >/dev/null 2>&1 ||
    fj admin user change-password --username "$u" --password "$password" \
      --must-change-password=false >/dev/null
done
api -o /dev/null -X POST -d "{\"username\":\"$team_org\"}" "$base/api/v1/orgs"
api -o /dev/null -X POST -d "{\"name\":\"$team_repo\",\"auto_init\":false,\"private\":true}" \
  "$base/api/v1/orgs/$team_org/repos"
# The admin owns the org, so /user/repos lists this repo too.
total=$((total + 1))
team_id="$(api "$base/api/v1/orgs/$team_org/teams" | python3 -I -c '
import json,sys
print(next((t["id"] for t in json.load(sys.stdin) if t["name"]=="devs"), ""))')"
if [ -z "$team_id" ]; then
  team_id="$(api -X POST -d '{"name":"devs","permission":"write","units":["repo.code"],"includes_all_repositories":false}' \
    "$base/api/v1/orgs/$team_org/teams" | python3 -I -c 'import json,sys;print(json.load(sys.stdin)["id"])')"
fi
api -o /dev/null -X PUT "$base/api/v1/teams/$team_id/members/$team_member"
api -o /dev/null -X PUT "$base/api/v1/teams/$team_id/repos/$team_org/$team_repo"
api -o /dev/null -X PUT -d '{"permission":"read"}' \
  "$base/api/v1/repos/$team_org/$team_repo/collaborators/$collaborator"
# The Pipeline of the AGit cases (git-bug 14a694f): `colin`, who may only read
# this repo, opens a pull request on it with a push to refs/for/main. The Step
# says whether it got the secret it declares. The test creates the Environment.
REPO_OWNER="$team_org" put_file "$team_repo" ".scarab/agit.yaml" "$(cat <<'YAML'
on:
  pull_request: {}
environment: agit
steps:
  - id: show
    image: busybox:latest
    security:
      run_as_user: 1000
    secrets: [AGIT_TOKEN]
    command: ["sh", "-c", "if [ -s /scarab/secrets/AGIT_TOKEN ]; then echo token=given; else echo token=withheld; fi"]
YAML
)"
api "$base/api/v1/repos/$team_org/$team_repo/contents/.scarab/agit.yaml?ref=main" | grep -q '"sha"' \
  || die "could not seed $team_org/$team_repo/.scarab/agit.yaml"

# The private repos exist in every mode, so the repo count the pagination case
# expects does not depend on the mode.
ensure_repo "$private_repo" true true
ensure_repo "$sub_repo" true true
total=$((total + 2))
# The Cache probe of `just test chaos` (crates/scarab-chaos/src/probes/cache.rs)
# writes its pipeline here. Created in every mode for the same reason: a repo
# only the chaos run created would change the count the pagination case expects.
ensure_repo chaos-cache true
total=$((total + 1))
if [ -n "$https_url" ]; then
  # The forge_token cases (crates/scarab-e2e/tests/forgejo_https.rs). `ci`
  # clones the private repo through the clone library (the case installs it
  # and trusts its source) and reads a
  # file; `own` asks for forge_token in its own Step (refused on a connection
  # with a long-lived token); `sub` clones with submodules, and its one
  # submodule is ANOTHER private repo (no credential).
  echo "==> seeding $private_repo and $sub_repo for the forge_token cases"
  put_file "$private_repo" "marker.txt" "scarab private clone ok"
  put_file "$private_repo" ".scarab/ci.yaml" "$(cat <<'YAML'
on:
  push: {}
steps:
  - id: checkout
    invoke: lib:scarab-ci::source::clone
  - id: show
    image: busybox:latest
    security:
      run_as_root: true
    needs: [checkout]
    command: ["sh", "-c", "cat /workspace/marker.txt"]
YAML
)"
  put_file "$private_repo" ".scarab/own.yaml" "$(cat <<'YAML'
on:
  push: {}
steps:
  - id: own
    image: busybox:latest
    security:
      run_as_root: true
    forge_token: read
    command: ["sh", "-c", "true"]
YAML
)"
  put_file "$private_repo" ".scarab/sub.yaml" "$(cat <<'YAML'
on:
  push: {}
steps:
  - id: checkout
    invoke: lib:scarab-ci::source::clone
    with: { submodules: true }
YAML
)"
  # The contents API cannot write a gitlink, so commit the submodule with git.
  # Its URL has the same host as the clone URL, and names another repo.
  sub_sha="$(api "$base/api/v1/repos/$owner/$sub_repo/branches/main" \
    | python3 -I -c 'import json,sys;print(json.load(sys.stdin)["commit"]["id"])')"
  gitmodules="$(printf '[submodule "sub"]\n\tpath = sub\n\turl = %s/%s/%s.git\n' "$https_url" "$owner" "$sub_repo")"
  work="$(mktemp -d "$state/forgejo-git.XXXXXX")"
  auth=(-c "http.extraHeader=Authorization: token $token")
  git "${auth[@]}" clone -q "$base/$owner/$private_repo.git" "$work/repo"
  if [ "$(cat "$work/repo/.gitmodules" 2>/dev/null || true)" != "$gitmodules" ]; then
    printf '%s\n' "$gitmodules" >"$work/repo/.gitmodules"
    git -C "$work/repo" update-index --add --cacheinfo "160000,$sub_sha,sub"
    git -C "$work/repo" add .gitmodules
    git -C "$work/repo" -c user.name=scarab-verify -c user.email=verify@verify.invalid \
      commit -qm "seed: a private submodule"
    git -C "$work/repo" "${auth[@]}" push -q origin HEAD:main
  fi
  rm -rf "$work"
fi

# The libraries and the plugin manifest the stack installs (deploy/kind/libs.sh).
libs_repo=scarab-libs
dev_org="${SCARAB_DEV_ORG:-thulasi-ram}"
verify_org="${PLUGIN_VERIFY_ORG:-acme}"
# The pinned copy of the clone library, as published: it runs the clone
# image it pins by digest, which the kind node pulls from ghcr.io.
clone_lib="$(cat "$libraries_dir/clone.yaml")"
mkdir -p "$state/libs"
# The Argo CD plugin's manifest at the commit deploy/kind/plugins/argocd.env
# pins (scripts/pin_plugin_argocd.sh). It names the published image
# repository, which plugin-verify.sh installs by digest.
argocd_manifest="$(cat "$repo_root/deploy/kind/plugins/argocd-manifest.json")"
# The MCP plugin's manifest, pinned the same way (deploy/kind/plugins/mcp.env),
# and a copy whose `trigger_run` may not read Runs: signed-in.sh installs both.
mcp_manifest="$(cat "$repo_root/deploy/kind/plugins/mcp-manifest.json")"
mcp_manifest_without_run_read="$(printf '%s' "$mcp_manifest" | python3 -I -c '
import json, sys
m = json.load(sys.stdin)
for e in m["extensions"]:
    if e.get("path") == "mcp":
        e["operations"]["trigger_run"]["may"].remove("run.read")
json.dump(m, sys.stdout, indent=2)')"
seeded_owners=""
for o in "$owner" "$dev_org" "$verify_org"; do
  case " $seeded_owners " in *" $o "*) continue ;; esac
  seeded_owners="$seeded_owners $o"
  echo "==> seeding $o/$libs_repo (clone, build, notify, the Argo CD manifest)"
  if [ "$o" != "$owner" ]; then
    fj admin user create --username "$o" --password "$password" \
      --email "$o@verify.invalid" --must-change-password=false >/dev/null 2>&1 || true
  fi
  REPO_OWNER="$o" ensure_repo "$libs_repo" true
  REPO_OWNER="$o" put_file "$libs_repo" "clone.yaml" "$clone_lib"
  REPO_OWNER="$o" put_file "$libs_repo" "build.yaml" "$(cat "$libraries_dir/build.yaml")"
  REPO_OWNER="$o" put_file "$libs_repo" "notify.yaml" "$(cat "$repo_root/.scarab/lib/notify.yaml")"
  REPO_OWNER="$o" put_file "$libs_repo" "argocd/manifest.json" "$argocd_manifest"
  if [ "$o" = "$verify_org" ]; then
    REPO_OWNER="$o" put_file "$libs_repo" "mcp/manifest.json" "$mcp_manifest"
    REPO_OWNER="$o" put_file "$libs_repo" "mcp-without-run-read/manifest.json" "$mcp_manifest_without_run_read"
  fi
  commit="$(api "$base/api/v1/repos/$o/$libs_repo/branches/main" \
    | python3 -I -c 'import json,sys;print(json.load(sys.stdin)["commit"]["id"])')"
  [ -n "$commit" ] || die "could not read the commit of $o/$libs_repo"
  printf '%s\n' "$commit" > "$state/libs/$o.commit"
done
# Only the admin's own copy is in /user/repos.
total=$((total + 1))

# The repo of the browser cases (ui/scarab-web-ui/e2e-live). It belongs to
# $verify_org, not to the admin, so it is not in the admin's /user/repos.
# `deploy` runs in an Environment, takes an input and declares a secret; the
# Step prints the input, a digest of the secret (the log masks its value), and
# an id that differs for every Pod. `gate` waits for a decision. `notes` takes a
# file (deploy/kind/signed-in.sh). `report` leaves one of everything a Run can
# (`just test api`).
ui_repo=verify-ui
echo "==> seeding $verify_org/$ui_repo (the browser cases)"
REPO_OWNER="$verify_org" ensure_repo "$ui_repo" true
REPO_OWNER="$verify_org" put_file "$ui_repo" ".scarab/deploy.yaml" "$(cat <<'YAML'
on:
  manual: {}
environment: verify-ui
interface:
  inputs:
    - { name: greeting, type: string }
steps:
  - id: show
    image: busybox:latest
    security:
      run_as_user: 1000
    secrets: [UI_TOKEN]
    command:
      - sh
      - -c
      - 'echo "greeting=$SCARAB_PARAM_GREETING token=$(sha256sum < /scarab/secrets/UI_TOKEN | cut -c1-16) pod=$(cat /proc/sys/kernel/random/uuid)"'
YAML
)"
REPO_OWNER="$verify_org" put_file "$ui_repo" ".scarab/gate.yaml" "$(cat <<'YAML'
on:
  manual: {}
steps:
  - id: approve
    gate: manual
  - id: after
    image: busybox:latest
    needs: [approve]
    security:
      run_as_user: 1000
    command: ["sh", "-c", "true"]
YAML
)"
REPO_OWNER="$verify_org" put_file "$ui_repo" ".scarab/notes.yaml" "$(cat <<'YAML'
on:
  manual: {}
interface:
  inputs:
    - { name: notes, type: file, path: notes/release.md }
steps:
  - id: read
    image: busybox:latest
    security:
      run_as_user: 1000
    command: ["sh", "-c", "test -s notes/release.md"]
YAML
)"
REPO_OWNER="$verify_org" put_file "$ui_repo" ".scarab/report.yaml" "$(cat <<'YAML'
on:
  manual: {}
steps:
  - id: make
    image: busybox:1.36
    security:
      run_as_user: 65532
    command:
      - sh
      - -ec
      - |
        echo "a line of the log"
        echo "a file of the workspace" > /workspace/out.txt
        printf '"1.2.3"' > /scarab/results/version.json
        mkdir -p /scarab/artifacts
        echo "an artifact" > /scarab/artifacts/report.txt
    artifacts: ["*.txt"]
YAML
)"
libs_commit="$(cat "$state/libs/$owner.commit")"
server_host="scarab-forgejo.$ns.svc.cluster.local"

out="$state/forgejo.env"
echo "==> writing $out"
( umask 077; cat > "$out" <<EOF
# GENERATED by deploy/kind/forgejo.sh. Holds a live API token; never commit.
SCARAB_TEST_FORGEJO=1
# The connection's base URL, as the server Pod reaches it.
SCARAB_TEST_FORGEJO_SERVER_URL=$server_base
SCARAB_TEST_FORGEJO_TOKEN=$token
SCARAB_TEST_FORGEJO_OWNER=$owner
SCARAB_TEST_FORGEJO_HOOK_REPO=$hook_repo
SCARAB_TEST_FORGEJO_ONBOARD_REPO=$onboard_repo
SCARAB_TEST_FORGEJO_LIBRARY_REPO=$library_repo
SCARAB_TEST_FORGEJO_REPO_TOTAL=$total
SCARAB_TEST_FORGEJO_TEAM_ORG=$team_org
SCARAB_TEST_FORGEJO_TEAM_REPO=$team_repo
SCARAB_TEST_FORGEJO_TEAM_MEMBER=$team_member
SCARAB_TEST_FORGEJO_COLLABORATOR=$collaborator
SCARAB_TEST_FORGEJO_WEBHOOK_SECRET=$webhook_secret
# The shared-contract run (crates/scarab-forge-forgejo/tests/contract_live.rs)
# reads owner/name from one variable.
SCARAB_TEST_FORGEJO_REPO=$owner/$hook_repo
SCARAB_TEST_FORGEJO_PRIVATE_REPO=$private_repo
SCARAB_TEST_FORGEJO_ADMIN_PASSWORD=$password
# The org and repo of the browser cases (ui/scarab-web-ui/e2e-live).
SCARAB_E2E_UI_ORG=$verify_org
SCARAB_E2E_UI_REPO=$ui_repo
# The admin's copy of the libraries (deploy/kind/libs.sh): the repo, its
# commit, and the clone library the forge_token cases find installed.
SCARAB_TEST_FORGEJO_LIBS_REPO=$libs_repo
SCARAB_TEST_FORGEJO_LIBS_COMMIT=$libs_commit
SCARAB_TEST_CLONE_SOURCE=$server_host/$owner/$libs_repo//clone.yaml@$libs_commit
SCARAB_TEST_CLONE_HASH=$(printf '%s' "$clone_lib" | shasum -a 256 | awk '{print $1}')
EOF
)
if [ -n "$https_url" ]; then
  cat >> "$out" <<EOF
# The https URL a connection uses for the forge_token cases.
SCARAB_TEST_FORGEJO_HTTPS_URL=$https_url
EOF
fi
echo "==> Forgejo seeded (admin: $owner, $total repos)"
