# The passes of `just test e2e`, in the order e2e.sh runs them. Sourced by
# e2e.sh and e2e-build.sh.
#
# One row a pass: its name, the part or parts it is in, and the packages and
# tests cargo is asked for. A whole run (`just test e2e`) takes every row once in
# one cluster; `just test e2e part=<a|b|c>` takes the rows with that letter. CI
# runs the three parts on a pull request, each in a cluster of its own, and its
# last job fails unless they add up to this table (scripts/e2e_parts.py). Every
# pass is in one part. The depot-authz gates are in each: they check what the
# passes of their own cluster read.
#
# The parts take about as long as one another: a 7.7 minutes, b 8.0, c 7.4
# (January 2027). What a pass does is in e2e.sh.
#
# The last column is used twice, to run the pass and to build it before the
# cluster is up. cargo works out a dependency's features from the packages it is
# asked for, so a build with other packages would be done again by the pass.
# shellcheck shell=bash

e2e_parts="abc"
e2e_passes=(
  "depot-authz-before   abc  -p scarab-e2e --test depot_authz"
  "e2e                  b    -p scarab-e2e"
  "file-inputs          b    -p scarab-e2e --test file_inputs"
  "forgejo-adapter      b    -p scarab-forge-forgejo --test live"
  "forgejo-onboarding   b    -p scarab-e2e --test forgejo_onboarding"
  "forgejo-https        b    -p scarab-e2e --test forgejo_https"
  "cluster              a    -p scarab-executor-k8s -p scarab-plugin-k8s --test cluster"
  "plugin-argocd        a"
  "web-ui               b"
  "depot-authz-reads    abc  -p scarab-e2e --test depot_authz"
  "restore              b    -p scarab-e2e --test restore"
  "crash_resume         c    -p scarab-e2e --test crash_resume"
  "depot-authz-control  abc  -p scarab-e2e --test depot_authz"
  "signed-in            c    -p scarab-e2e --test mcp_file_reuse"
)

# passes_of PART: the rows of part a, b or c, or every row for `all`. Fails when
# a name is there twice, or a row is in no part or in one that does not exist, or
# a pass other than a gate is in two, and for any other PART.
passes_of() {
  local row name parts seen=" "
  case "${1:-}" in
    all|["$e2e_parts"]) ;;
    *) echo "error: no part '${1:-}': it is one of a, b and c, or all" >&2; return 1 ;;
  esac
  for row in "${e2e_passes[@]}"; do
    read -r name parts _ <<<"$row"
    case "$seen" in *" $name "*) echo "error: the pass $name is twice in e2e-passes.sh" >&2; return 1 ;; esac
    seen="$seen$name "
    case "$name:$parts" in
      depot-authz-*:"$e2e_parts") ;;
      depot-authz-*) echo "error: the gate $name must be in every part ($e2e_parts), not in '$parts'" >&2; return 1 ;;
      *:["$e2e_parts"]) ;;
      *) echo "error: the pass $name must be in one of the parts $e2e_parts, not in '$parts'" >&2; return 1 ;;
    esac
    case "$1:$parts" in all:*) echo "$row" ;; *) case "$parts" in *"$1"*) echo "$row" ;; esac ;; esac
  done
}

# build_tests PART: compile the CLI and the test binaries the part's passes run,
# and run nothing. `nice`: in e2e.sh the cluster comes up beside it.
build_tests() {
  local rows sel
  rows="$(passes_of "$1")" || return 1
  nice cargo build -p scarab-cli </dev/null || return 1
  while read -r _ _ sel; do
    [ -n "$sel" ] || continue
    # shellcheck disable=SC2086 # the selection is several words
    nice cargo nextest run --no-run $sel </dev/null || return 1
  done <<<"$(awk '{ k = $0; sub(/^[^ ]+ +[^ ]+ */, "", k) } !seen[k]++' <<<"$rows")"
}
