#!/usr/bin/env bash
# Compile what `just test e2e` compiles, and start nothing: the three binaries
# the release runs, the CLI, and the test binaries of every pass.
# .github/workflows/e2e-cache.yml runs it on main to fill the Rust cache the e2e
# job reads.
#
# Each line below is the package selection of a command in e2e.sh, restore.sh or
# signed-in.sh: cargo works out a dependency's features from the packages it is
# asked for, so another selection would build, and cache, other artifacts.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/../.."

SCARAB_KIND_BUILD_ONLY=1 bash "$here/up.sh" e2e
cargo build -p scarab-cli
cargo nextest run --no-run -p scarab-e2e
cargo nextest run --no-run -p scarab-forge-forgejo --test live
cargo nextest run --no-run -p scarab-executor-k8s -p scarab-plugin-k8s --test cluster
