#!/usr/bin/env bash
# Runs the host tests of cix-compose (crates/cix-compose/src/host_tests.rs) as root in a
# throwaway user and mount namespace: /run, /var/lib and /tmp are empty, /nix/store takes
# writes in an overlay, and the fake tools of nix/host-tests come first in PATH.
# Usage: scripts/host-tests.sh [test name filter]    (inside devenv: needs cargo, jq, bwrap, python3)
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
binary=$(cd "$repo" && cargo test -q -p cix-compose --lib --no-run --message-format=json \
  | jq -r 'select(.executable != null and .target.kind == ["lib"]) | .executable')
exec bwrap --unshare-user --uid 0 --gid 0 \
  --ro-bind / / --dev /dev --proc /proc \
  --tmpfs /tmp --tmpfs /var/lib --tmpfs /run \
  --ro-bind /run/current-system /run/current-system \
  --overlay-src /nix/store --tmp-overlay /nix/store \
  --setenv PATH "$repo/nix/host-tests:$PATH" \
  "$binary" --ignored --test-threads=1 "host_tests::${1:-}"
