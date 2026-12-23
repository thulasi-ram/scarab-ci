#!/usr/bin/env bash
# Record what Forgejo says of a pull request opened by a push to
# `refs/for/main` (AGit), for the webhook tests of crates/scarab-forge-forgejo
# (git-bug 14a694f): `just test record-agit`.
#
# Against the in-cluster Forgejo of the kind stack (deploy/kind/forgejo.yaml),
# seeded by deploy/kind/forgejo.sh (`just stack up` runs it). Runs one live
# test, `an_agit_pull_request_from_a_reader_is_fork_code`, which pushes as the
# read collaborator of verify-org/team-repo, checks the answers, closes the
# pull request and deletes its hook. It keeps the webhook delivery and the
# answer of `GET /repos/{o}/{r}/pulls/{n}`; this script copies the fields
# listed below, and no other, to
#   tests/fixtures/agit_pull_request_webhook.json
#   tests/fixtures/agit_pull.json
# so no URL, email or token of the stack reaches a fixture. The logins are the
# ones forgejo.sh seeds. Review the diff before committing it.
#
# No Scarab server is involved. When the repository is bound to the release
# (after `just test e2e`), the pull request also starts a Run there.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/lib.sh
. "$here/lib.sh"
# shellcheck source=deploy/kind/test-env.sh
. "$here/test-env.sh"   # forward, probe_pod_host, stop_forwards
state="$here/.state"

need curl; need python3; need git; need cargo

[ -f "$state/forgejo.env" ] || die "no $state/forgejo.env: run \`just stack up\` first"
trap stop_forwards EXIT
set -a
# shellcheck disable=SC1091
. "$state/forgejo.env"
set +a
: "${SCARAB_TEST_FORGEJO_TOKEN:?forgejo.env has no SCARAB_TEST_FORGEJO_TOKEN}"

forward scarab-forgejo 3000
export SCARAB_TEST_FORGEJO_URL="http://127.0.0.1:$fwd_port"
# The listener that takes the delivery is on the host.
probe_pod_host
export SCARAB_TEST_FORGEJO_CALLBACK_HOST="$pod_host"

# The header from stdin: a command line shows in `ps`.
version="$(curl -sf -H @- "$SCARAB_TEST_FORGEJO_URL/api/v1/version" \
  <<<"authorization: token $SCARAB_TEST_FORGEJO_TOKEN" \
  | python3 -I -c 'import json,sys;print(json.load(sys.stdin)["version"])')"
echo "==> Forgejo $version at $SCARAB_TEST_FORGEJO_URL"

# Where the test's `capture` writes.
captured="$repo_root/target/forgejo-capture"
rm -f "$captured/agit-pull-request-webhook.json" "$captured/agit-pull.json"
(cd "$repo_root" && cargo nextest run --no-tests=fail -p scarab-forge-forgejo --test live \
  -E 'test(=an_agit_pull_request_from_a_reader_is_fork_code)')

out="$repo_root/crates/scarab-forge-forgejo/tests/fixtures"
python3 -I - "$captured" "$out" "Forgejo $version, deploy/kind/record-agit.sh, $(date -u +%Y-%m-%d)" <<'PY'
import json, sys

captured, out, source = sys.argv[1:]

REPO = {"id": 1, "name": 1, "full_name": 1, "private": 1, "owner": {"id": 1, "login": 1, "username": 1}}
SIDE = {"label": 1, "ref": 1, "sha": 1, "repo_id": 1, "repo": REPO}
USER = {"id": 1, "login": 1, "username": 1}
PULL = {
    "id": 1, "number": 1, "title": 1, "body": 1, "state": 1, "draft": 1, "merged": 1,
    "merge_base": 1, "flow": 1, "user": USER, "base": SIDE, "head": SIDE,
}
WEBHOOK = {
    "action": 1, "number": 1, "changes": 1, "pull_request": PULL, "repository": REPO,
    "sender": USER, "commit_id": 1,
}


def keep(value, allowed):
    if allowed == 1 or not isinstance(value, dict):
        return value
    return {k: keep(value[k], sub) for k, sub in allowed.items() if k in value}


for name, allowed in (("agit-pull-request-webhook", WEBHOOK), ("agit-pull", PULL)):
    with open(f"{captured}/{name}.json") as f:
        kept = {"recorded_from": source, **keep(json.load(f), allowed)}
    text = json.dumps(kept, indent=2) + "\n"
    for sign in ("://", "@"):
        if sign in text.replace(source, ""):
            sys.exit(f"error: {name} still holds {sign!r}, a URL or an address; not written")
    path = f"{out}/{name.replace('-', '_')}.json"
    with open(path, "w") as f:
        f.write(text)
    print(f"    wrote {path}")
PY
echo "==> done: review \`git diff $out\` and commit the recording"
