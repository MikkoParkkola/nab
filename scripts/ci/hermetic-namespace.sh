#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Runs every test executable with loopback only (MIK-11477).
#
#   bash scripts/ci/hermetic-namespace.sh        (no arguments, no flags)
#
# A hermetic test fetches a logical origin through a local proxy. If a route
# ignores the proxy, the request must fail here instead of leaving the machine.
# Needs `sudo unshare -n`, `ip`, `curl`, `jq` and `runuser`. Run from the
# repository root, as the user that built it.
#
# What it does, in order:
#   1. builds the test executables with `--features bench-offline` (one cargo
#      run, outside the namespace) and lists those of the test profile from the
#      JSON; it fails when the list is empty or lacks `bench_hermetic`;
#   2. enters a new network namespace, brings `lo` up, gives the one lib test
#      that needs a non-loopback address its address and route (verified on
#      Spark, 2026-12-18);
#   3. canary: the only interface is `lo`, and a connect to 198.51.100.1
#      (TEST-NET-2, never assigned) fails at once with curl exit 7. On a runner
#      that was silently given a network that connect would time out (28) or
#      succeed (0), and the job fails either way, so the canary fails closed and
#      no packet goes to a real host;
#   4. runs each executable as the invoking user, NAB_NET_TESTS=0, and prints
#      one line per executable (name, rc); then the doctests, offline.
# Cargo is not run inside the namespace except for the doctests.
set -euo pipefail

self="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"

if [ "${NAB_NS_INNER:-}" != "1" ]; then
  root="$(pwd)"
  work="$(mktemp -d)"
  trap 'rm -rf "${work}"' EXIT
  cargo test --locked --features bench-offline --no-run --message-format=json >"${work}/build.json"
  jq -r 'select(.executable != null and .profile.test == true) | .executable' \
    "${work}/build.json" | sort -u >"${work}/list"
  if [ ! -s "${work}/list" ]; then
    echo "::error::no test executable in the build output"
    exit 1
  fi
  if ! grep -q -e '/bench_hermetic-' "${work}/list"; then
    echo "::error::bench_hermetic is not in the list of test executables"
    exit 1
  fi
  sudo env NAB_NS_INNER=1 NAB_NS_LIST="${work}/list" NAB_NS_USER="$(id -un)" \
    NAB_NS_ROOT="${root}" NAB_NS_PATH="${PATH}" NAB_NS_HOME="${HOME}" \
    NAB_NS_RUSTFLAGS="${RUSTFLAGS:-}" NAB_NS_REQUIRE_PYTHON="${NAB_REQUIRE_PYTHON:-}" \
    NAB_NS_RUSTC_WRAPPER="${RUSTC_WRAPPER:-}" \
    unshare -n bash "${self}"
  exit $?
fi

# Inside the namespace, as root.
ip link set lo up
ip addr add 10.77.0.1/32 dev lo
ip route add 192.0.2.1/32 dev lo src 10.77.0.1

links="$(ip -o link | wc -l | tr -d ' ')"
if [ "${links}" != "1" ] || ! ip -o link | grep -q -e ': lo:'; then
  echo "::error::the namespace has more than loopback: $(ip -o link)"
  exit 1
fi
set +e
curl -q --noproxy '*' --max-time 5 -sS -o /dev/null http://198.51.100.1/ 2>/dev/null
canary=$?
set -e
if [ "${canary}" != "7" ]; then
  echo "::error::canary: a connect to 198.51.100.1 exited ${canary}, expected 7"
  exit 1
fi
echo "canary ok: only lo, connect exit 7"

total=0
failed=0
expected="$(wc -l <"${NAB_NS_LIST}" | tr -d ' ')"
# Logs in a new root-owned directory (never a predictable path); kept on failure.
logs="$(mktemp -d)"
# The failure printer is copied into that root-owned directory before any test
# runs: the tests run as the invoking user and can write to the checkout, and
# root must not execute a file from it afterwards.
cp "$(dirname "${self}")/show_failure.sh" "${logs}/show_failure.sh"
# One hanging test must not stall the job without a line naming the binary:
# each executable gets this many seconds (the slowest took well under half),
# then 30 more after SIGTERM before it is killed.
limit=1200
run_as_user() {
  # NAB_REQUIRE_PYTHON counts as set when it is empty, so it is passed only
  # when the caller had it set to something (the unquoted expansion below
  # yields one word, or none). RUSTC_WRAPPER is the vendored-crate lint cap that
  # scripts/install-vendor-lint-cap.sh exports in CI: without it the doctest
  # build compiles the path-patched rust-mcp crates under -Dwarnings and fails.
  runuser -u "${NAB_NS_USER}" -- env PATH="${NAB_NS_PATH}" HOME="${NAB_NS_HOME}" \
    NAB_NET_TESTS=0 CARGO_MANIFEST_DIR="${NAB_NS_ROOT}" RUSTFLAGS="${NAB_NS_RUSTFLAGS}" \
    ${NAB_NS_REQUIRE_PYTHON:+"NAB_REQUIRE_PYTHON=${NAB_NS_REQUIRE_PYTHON}"} \
    ${NAB_NS_RUSTC_WRAPPER:+"RUSTC_WRAPPER=${NAB_NS_RUSTC_WRAPPER}"} "$@"
}
cd "${NAB_NS_ROOT}"
# Each run reads stdin from /dev/null: a test that read the inherited stdin
# would otherwise eat the rest of the list and skip binaries.
while IFS= read -r bin; do
  total=$((total + 1))
  name="$(basename "${bin}")"
  echo "running ${name}"
  set +e
  run_as_user timeout --kill-after=30 "${limit}" "${bin}" </dev/null >"${logs}/${name}.log" 2>&1
  rc=$?
  set -e
  if [ "${rc}" = "124" ]; then
    echo "${name} rc=124 (timed out after ${limit}s)"
  else
    echo "${name} rc=${rc}"
  fi
  if [ "${rc}" != "0" ]; then
    failed=$((failed + 1))
    bash "${logs}/show_failure.sh" "${logs}/${name}.log" | sed 's/^/    /' || true
  fi
done <"${NAB_NS_LIST}"
if [ "${total}" != "${expected}" ]; then
  echo "::error::ran ${total} executables, the list has ${expected}"
  failed=$((failed + 1))
fi

total=$((total + 1))
set +e
run_as_user timeout --kill-after=30 "${limit}" cargo test --doc --locked --offline \
  --features bench-offline </dev/null >"${logs}/doctests.log" 2>&1
rc=$?
set -e
if [ "${rc}" = "124" ]; then
  echo "doctests rc=124 (timed out after ${limit}s)"
else
  echo "doctests rc=${rc}"
fi
if [ "${rc}" != "0" ]; then
  failed=$((failed + 1))
  bash "${logs}/show_failure.sh" "${logs}/doctests.log" | sed 's/^/    /' || true
fi

echo "${total} runs, ${failed} failed"
if [ "${failed}" = "0" ]; then
  rm -rf "${logs}"
else
  echo "logs kept in ${logs}"
  exit 1
fi
