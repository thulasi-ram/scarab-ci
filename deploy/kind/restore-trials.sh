# Two more trials on the copy deploy/kind/restore.sh made, for what the docs page
# get-started/backup-and-restore says and the pass does not check. By hand, not
# in CI: they record an answer and do not judge it. restore.sh sources this file,
# and runs `trials` last, when SCARAB_RESTORE_TRIALS names an older published
# version of Scarab:
#
#   SCARAB_RESTORE_TRIALS=0.37.0 just test e2e restore
#
# It uses the names, the functions and the clean-up of restore.sh.
# shellcheck shell=bash

trials() {
  trial_missing_objects
  trial_older_dump
}

# Claim 11: a bucket older than the dump. The finished Run's pack is gone
# already; its log and its artifact go now, and the Depot's volume, which may
# have a copy of the pack.
trial_missing_objects() {
  local keys run="/v1/runs/$finished" path code
  step "trial: what a read says when the bucket has lost the object"
  keys="$(sql scarab_restore "SELECT object_key FROM log_chunks WHERE run_id = '$finished'
    UNION SELECT object_key FROM artifacts WHERE run_id = '$finished'")"
  [ -n "$keys" ] || die "the finished Run has no objects"
  ! printf '%s\n' "$keys" | grep -qvE '^[A-Za-z0-9._/:=%-]+$' || die "an object key has a character this does not expect"
  mc_pod "$(printf '%s\n' "$keys" | sed "s|.*|mc rm 'local/scarab-restore/&'|")" >/dev/null
  kc delete statefulset "$copy-workspace" -n "$copy" --wait=true >/dev/null
  kc delete pvc -n "$copy" -l app.kubernetes.io/component=workspace --wait=true >/dev/null
  V_ROLE=converged V_LOGIN=0 start
  for path in "$run/steps/make/logs/raw" "$run/artifacts/report.txt" "$run/steps/make/workspace/file?path=out.txt"; do
    code="$(curl -s -m 30 -o "$work/answer" -w '%{http_code}' "$copy_url$path" || true)"
    echo "TRIAL 11: GET ${path#"$run"} -> $code $(head -c 300 "$work/answer" | tr '\n' ' ')"
  done
  # The failed fetch may be tried again for some minutes.
  curl -s -m 30 -o /dev/null -w 'TRIAL 11: rerun of `use` -> %{http_code}\n' -X POST "$copy_url$run/steps/use/rerun"
  for _ in $(seq 1 150); do
    curl -sf -m 10 "$copy_url$run" > "$work/answer" || { sleep 2; continue; }
    python3 -I - "$work/answer" <<'PY' && return 0
import json, sys
run = json.load(open(sys.argv[1]))
last = next(s for s in run["steps"] if s["id"] == "use")["attempt_list"][-1]
# a2 is the Rerun of the pass; the Run is `succeeded` until this one moves it.
if last["id"] == "a2" or run["status"] not in ("succeeded", "failed", "cancelled", "dead_lettered"):
    sys.exit(1)
print("TRIAL 11: the Rerun ended:", run["status"], last["id"], last.get("failure"), last.get("failure_detail"))
PY
    sleep 2
  done
  echo "TRIAL 11: the Rerun had not ended after 5 minutes"
}

# Claim 13: a dump of an older version, started on this one. The older server
# makes an empty database and takes one Run, which stays queued in role api.
trial_older_dump() {
  local old="$SCARAB_RESTORE_TRIALS" before after run
  local migrations="SELECT count(*) FROM _sqlx_migrations"
  step "trial: a dump of $old, started on this version"
  fresh_copy
  V_ROLE=api V_LOGIN=0 values "$work/values.json"
  python3 -I - "$work/values.json" "$old" <<'PY'
import json, sys
v = json.load(open(sys.argv[1]))
v["image"] = {"repository": "ghcr.io/thulasi-ram/scarab-server", "tag": sys.argv[2], "pullPolicy": "IfNotPresent"}
for of in (v, v["workspace"]):
    for key in ("command", "extraVolumes", "extraVolumeMounts"):
        of.pop(key, None)
json.dump(v, open(sys.argv[1], "w"))
PY
  install_values
  before="$(sql scarab_restore "$migrations")"
  run="$(curl -sf -m 30 -X POST "$copy_url/v1/runs" -H 'content-type: application/json' \
    -d '{"pipeline":{"ir_version":1,"steps":[{"id":"hello","image":"busybox:1.36","command":["true"]}]}}' \
    | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["id"])')"
  hc uninstall "$copy" -n "$copy" --wait --timeout 120s >/dev/null
  pg sh -c "umask 077; pg_dump -U scarab -Fc -f $dump scarab_restore"
  fresh_copy
  pg pg_restore -U scarab --exit-on-error --no-owner -d scarab_restore "$dump"
  V_ROLE=api V_LOGIN=0 start
  after="$(sql scarab_restore "$migrations")"
  curl -sf -m 30 -o /dev/null "$copy_url/v1/runs/$run" || die "the older version's Run is not there"
  echo "TRIAL 13: a dump of $old ($before migrations) starts on this version ($after migrations), and its Run is there"
}

# An empty database, and no release on it.
fresh_copy() {
  if hc status "$copy" -n "$copy" >/dev/null 2>&1; then
    hc uninstall "$copy" -n "$copy" --wait --timeout 120s >/dev/null
  fi
  pg dropdb -U scarab --force scarab_restore
  pg createdb -U scarab scarab_restore
}
