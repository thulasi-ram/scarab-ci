#!/usr/bin/env bash
# Compile what `just test e2e` compiles, and start nothing: the three binaries
# the release runs, the CLI, and the test binaries of every pass.
# .github/workflows/e2e-cache.yml runs it on main to fill the Rust cache the
# parts of the e2e workflow read.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deploy/kind/e2e-passes.sh
. "$here/e2e-passes.sh"
cd "$here/../.."

SCARAB_KIND_BUILD_ONLY=1 bash "$here/up.sh" e2e
build_tests all
