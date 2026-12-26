#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# The lint command lines of CI (MIK-11443 LINT.1): ONE source for the required
# Format and Clippy jobs of ci.yml and for the dispatch-only lint proof
# (.github/workflows/lint-proof.yml).
#
#   bash scripts/ci/lint.sh format      run from the repository root
#   bash scripts/ci/lint.sh clippy
#
# The script owns what the commands need: warnings are errors (RUSTFLAGS), and
# Clippy runs with the vendored crates' lint cap. It stops at the first command
# that fails, and an unknown or missing mode is an error that runs nothing.
set -euo pipefail

usage() {
  echo "usage: lint.sh format|clippy" >&2
  exit 2
}

[ "$#" -eq 1 ] || usage
export RUSTFLAGS=-Dwarnings
# Print each command before it runs, as a workflow step does, so the job log
# shows the exact command lines (cargo fmt prints nothing when it passes).
set -x

case "$1" in
  format)
    cargo fmt --all --check
    ruby scripts/release/update-nab-formula_test.rb
    # Tests gated on a Cargo feature that no CI row enables would never run
    # (MIK-11443): the checker's own self-test first, then the checker.
    python3 scripts/ci/check_feature_tests_test.py
    python3 scripts/ci/check_feature_tests.py
    ;;
  clippy)
    # The installer prints the path of the wrapper it built. What it exports to
    # GITHUB_ENV reaches later steps only, so this script sets the wrapper itself.
    wrapper="$(bash scripts/install-vendor-lint-cap.sh)"
    if [ -z "${wrapper}" ] || [ ! -x "${wrapper}" ]; then
      echo "lint.sh: the vendor lint cap installer printed no executable: '${wrapper}'" >&2
      exit 1
    fi
    export RUSTC_WRAPPER="${wrapper}"
    cargo clippy --locked --all-targets -- -D warnings
    # --all-targets leaves out the bench target, which needs its feature.
    cargo clippy --locked --features bench-offline --test bench_hermetic -- -D warnings
    # One line per opt-in feature set that CI builds and tests.
    cargo clippy --locked --all-targets --features browser,task -- -D warnings
    cargo clippy --locked --all-targets --features pdf -- -D warnings
    cargo clippy --locked --all-targets --features wasm-providers -- -D warnings
    ;;
  *)
    usage
    ;;
esac
