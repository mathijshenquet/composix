#!/usr/bin/env bash
# What does the sandbox of cix cost a service per message? The same UDP echo runs as a bare unit, twice, as a cix service
# and as a cix service in a closed root. Needs sudo, cix and cc; starts throwaway units and removes them. About 40 s.
# usage: sandbox-latency.sh [ADDRESS of this host, not loopback] [ROUNDS]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); address=${1:-$(ip -4 -o route get 1.1.1.1 | grep -oP 'src \K\S+')}; rounds=${2:-20000}
work=$(mktemp -d); name=cixlatency$$; units=()
cleanup() {
  for unit in "${units[@]}"; do sudo -n systemctl stop "$unit" || true; done
  rm -rf "${work:?}"
}
trap cleanup EXIT
mkdir -p "$work/item/bin"
cc -O2 -o "$work/item/bin/echo-probe" "$here/sandbox-latency.c"
item() {
  cat >"$work/item/cix-manifest.json" <<JSON
{"cixManifest":0,"start":["bin/echo-probe","serve","$1"],"claims":["egress"],"env":{"PORT":{"default":"$1"}},"ports":{"echo":{"env":"PORT","protocol":"udp"}}}
JSON
  nix --extra-experimental-features nix-command store add-path --name "echo-probe-$1" "$work/item"
}
store=$(item 7103); closed=$(item 7104)
for port in 7101 7102; do
  sudo -n systemd-run --quiet --unit="$name-$port" -p DynamicUser=yes "$store/bin/echo-probe" serve "$port"; units+=("$name-$port.service")
done
for run in "$store" "--closed-root $closed"; do
  before=$(sudo -n systemctl list-units --plain --no-legend 'cix-run-*echo-probe*' | cut -d' ' -f1)
  # shellcheck disable=SC2086
  sudo -n cix run --detach $run >"$work/log" 2>&1 || { cat "$work/log"; exit 1; }
  after=$(sudo -n systemctl list-units --plain --no-legend 'cix-run-*echo-probe*' | cut -d' ' -f1)
  while read -r unit; do units+=("$unit"); done < <(comm -13 <(sort <<<"$before") <(sort <<<"$after") | grep .)
done
sleep 1
echo "load: $(cut -d' ' -f1-3 /proc/loadavg) on $(nproc) cores, $(systemctl --version | head -1), $rounds round trips each, microseconds"
"$store/bin/echo-probe" ask "$rounds" "$address" 7101 7102 7103 7104 | while read -r port median p90 p99; do
  case $port in 7101) label="bare unit" ;; 7102) label="bare unit again" ;; 7103) label="cix" ;; 7104) label="cix closed root" ;; esac
  printf '%-16s median %7.2f us   p90 %7.2f us   p99 %7.2f us\n' "$label" "$median" "$p90" "$p99"
done
