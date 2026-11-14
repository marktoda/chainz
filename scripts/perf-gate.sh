#!/usr/bin/env bash
# Hot-path performance tripwire: this tree's median must be at most
# MAX_RATIO of the baseline's (the default below is the gate) for
# `exec 1 -- true` and `ls`, both against the 17-chain migration fixture.
#
#   scripts/perf-gate.sh BASE_BIN NEW_BIN [MAX_RATIO]
#
# BASE_BIN is the last release as CI builds it (the tag the `perf` job in
# .github/workflows/test.yml checks out, `cargo build --release`). NEW_BIN
# is this tree's `cargo build --release -p chainz`.
#
# Both commands take about 2 ms, and on a shared runner the ratio of two
# builds of the same code moves by about 0.03 from run to run. The limit
# sits well clear of that: it is there to catch a mistake on the hot path
# (an async runtime, a network call, a file read per chain), not to hold a
# few percent. What must never happen there is checked exactly, by the
# strace test.
#
# Every run uses scratch HOME/XDG directories and CHAINZ_DISABLE_KEYRING, so
# the caller's real config, keyring and state are never read or written.
set -euo pipefail

base=$(realpath "$1")
new=$(realpath "$2")
max_ratio=${3:-1.25}
here=$(cd "$(dirname "$0")/.." && pwd)
fixture="$here/crates/chainz-core/tests/fixtures/v1-config.json"

work=$(mktemp -d "${TMPDIR:-/tmp}/chainz-perf.XXXXXX")
trap 'rm -rf "$work"' EXIT

root="$work/sandbox"
mkdir -p "$root"/{home,config/chainz,state,cache,runtime}
chmod 700 "$root/config/chainz"
export HOME="$root/home" XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state" \
  XDG_CACHE_HOME="$root/cache" XDG_RUNTIME_DIR="$root/runtime" CHAINZ_DISABLE_KEYRING=1
unset CHAINZ_CHAIN ETH_RPC_URL CHAIN_ID
# The baseline writes the config both read: it migrates the 0.4 fixture.
cp "$fixture" "$root/config/chainz/config.json"
"$base" ls >/dev/null 2>&1
test -f "$root/config/chainz/config.toml"

# Sanity: both resolve chain 1 and run the command.
"$base" exec 1 -- true
"$new" exec 1 -- true

bench() { # label args
  local label=$1 args=$2
  hyperfine -N --warmup 10 --runs "${RUNS:-200}" --style basic \
    --export-json "$work/$label.json" \
    -n base "$base $args" -n new "$new $args" >/dev/null
  local m1 m2
  m1=$(jq '.results[] | select(.command=="base") | .median' "$work/$label.json")
  m2=$(jq '.results[] | select(.command=="new") | .median' "$work/$label.json")
  [[ $m1 =~ ^[0-9.e-]+$ && $m2 =~ ^[0-9.e-]+$ ]] || {
    echo "perf-gate: no medians in hyperfine's JSON (written for hyperfine 1.x)" >&2
    return 1
  }
  awk -v l="$label" -v a="$m1" -v b="$m2" -v max="$max_ratio" 'BEGIN {
    r = b / a
    printf "%-6s base %.2f ms  new %.2f ms  ratio %.2f (max %.2f)\n", l, a*1000, b*1000, r, max
    exit (r <= max) ? 0 : 1
  }'
}

status=0
bench exec "exec 1 -- true" || status=1
bench ls "ls" || status=1
exit $status
