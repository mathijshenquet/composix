#!/usr/bin/env bash
# Runnable proof for CIP-115 §3.4 (make refused SocketBindDeny= binds visible in the journal).
# Builds and runs a hardened throwaway fexit/__cgroup_bpf_run_filter_sock_addr watcher,
# exercises allowed, EACCES, and refused IPv4/IPv6 TCP/UDP (including UDP port 0) binds
# in throwaway transient units (host netns and PrivateNetwork=yes), asserts `journalctl -u`
# output for each unit, and removes everything it started or created.
# Usage: bash .dev/probes/bind-refusals.sh    (needs sudo -n and /sys/kernel/btf/vmlinux)
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
TAG="cix-bindprobe-$$"
DIR="/run/$TAG"
WATCHER="$TAG-watcher.service"
TARGET_HOST="$TAG-host.service"
TARGET_NETNS="$TAG-netns.service"
FAIL=0

cleanup() {
  # Stop each transient unit individually so an already-unloaded unit does not skip the rest.
  for u in "$TARGET_HOST" "$TARGET_NETNS" "$WATCHER"; do
    sudo -n systemctl stop "$u" 2>/dev/null || true
    sudo -n systemctl reset-failed "$u" 2>/dev/null || true
  done
  sudo -n rm -rf "/run/${TAG:?}"
}
trap cleanup EXIT

if [ ! -r /sys/kernel/btf/vmlinux ]; then
  echo "ERROR: /sys/kernel/btf/vmlinux is required for fexit CO-RE" >&2
  exit 1
fi

# Resolve toolchain from the repository's pinned flake input.
eval "$(nix eval --impure --raw --expr "
  let f = builtins.getFlake \"git+file://$REPO\";
      p = f.inputs.nixpkgs.legacyPackages.\${builtins.currentSystem};
  in ''
    BPFTOOLS=\${p.bpftools}
    LIBBPF=\${p.libbpf}
    CLANG_UNWRAPPED=\${p.llvmPackages.clang-unwrapped}
    GCC_PKG=\${p.gcc}
    PYTHON_PKG=\${p.python3}
  ''
")"
nix build --no-link --impure --expr "
  let f = builtins.getFlake \"git+file://$REPO\";
      p = f.inputs.nixpkgs.legacyPackages.\${builtins.currentSystem};
  in [ p.bpftools p.libbpf p.llvmPackages.clang-unwrapped p.gcc p.python3 ]
" >/dev/null

BPFTOOL="$BPFTOOLS/bin/bpftool"
CLANG="$CLANG_UNWRAPPED/bin/clang"
GCC="$GCC_PKG/bin/gcc"
PYTHON="$PYTHON_PKG/bin/python3"

sudo -n mkdir -p "$DIR"
sudo -n chown "$(id -u):$(id -g)" "$DIR"

case "$(uname -m)" in
  x86_64)  BPF_ARCH=x86 ;;
  aarch64) BPF_ARCH=arm64 ;;
  *) echo "ERROR: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

# Generate vmlinux.h for this running kernel and build the BPF object + loader.
sudo -n "$BPFTOOL" btf dump file /sys/kernel/btf/vmlinux format c > "$DIR/vmlinux.h"
"$CLANG" -O2 -g -target bpf -D"__TARGET_ARCH_${BPF_ARCH}" \
  -I"$DIR" -I"$LIBBPF/include" \
  -c "$HERE/bind-refusals.bpf.c" -o "$DIR/bind-refusals.bpf.o"
"$GCC" -O2 -Wall -Wextra \
  -I"$LIBBPF/include" "$HERE/bind-refusals.c" \
  -L"$LIBBPF/lib" -Wl,-rpath,"$LIBBPF/lib" -lbpf \
  -o "$DIR/bind-refusals"
chmod 755 "$DIR/bind-refusals"
chmod 644 "$DIR/bind-refusals.bpf.o"

# Run the watcher as UID 0 (required for journalctl -u to trust OBJECT_SYSTEMD_UNIT=)
# with only CAP_BPF + CAP_PERFMON and a read-only filesystem.
sudo -n systemd-run --unit="$WATCHER" \
  --property=User=root \
  --property="CapabilityBoundingSet=CAP_BPF CAP_PERFMON" \
  --property=ProtectSystem=strict \
  --property=ProtectHome=yes \
  --property=PrivateTmp=yes \
  --property=NoNewPrivileges=yes \
  "$DIR/bind-refusals" "$DIR/bind-refusals.bpf.o" --unit-prefix "$TAG-"

for _ in $(seq 1 50); do
  journalctl -u "$WATCHER" --no-pager -o cat 2>/dev/null | grep -qx "READY" && break
  sleep 0.1
done
if ! journalctl -u "$WATCHER" --no-pager -o cat | grep -qx "READY"; then
  echo "WRONG watcher did not become ready" >&2
  journalctl -u "$WATCHER" --no-pager >&2
  exit 1
fi

# Target 1: host network namespace — allowed bind, EACCES, and four SocketBindDeny refusals.
sudo -n systemd-run --wait --unit="$TARGET_HOST" \
  --property=DynamicUser=yes \
  --property=SocketBindAllow=tcp:18080 \
  --property=SocketBindAllow=tcp:81 \
  --property=SocketBindDeny=any \
  "$PYTHON" -c '
import socket
cases = [
    (socket.AF_INET,  socket.SOCK_STREAM, ("127.0.0.1", 18080)),  # allowed
    (socket.AF_INET,  socket.SOCK_STREAM, ("127.0.0.1", 81)),     # EACCES (not SocketBindDeny)
    (socket.AF_INET,  socket.SOCK_STREAM, ("127.0.0.1", 18081)),  # refused tcp ipv4
    (socket.AF_INET,  socket.SOCK_DGRAM,  ("0.0.0.0", 0)),        # refused udp ipv4 port 0
    (socket.AF_INET,  socket.SOCK_DGRAM,  ("127.0.0.1", 18082)),  # refused udp ipv4
    (socket.AF_INET6, socket.SOCK_STREAM, ("::1", 18083)),        # refused tcp ipv6
]
for fam, typ, addr in cases:
    s = socket.socket(fam, typ)
    try:
        s.bind(addr)
    except OSError:
        pass
    finally:
        s.close()
'

# Target 2: isolated network namespace (PrivateNetwork=yes) — two SocketBindDeny refusals.
sudo -n systemd-run --wait --unit="$TARGET_NETNS" \
  --property=DynamicUser=yes \
  --property=PrivateNetwork=yes \
  --property=SocketBindDeny=any \
  "$PYTHON" -c '
import socket
for fam, typ, addr in [
    (socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", 19001)),
    (socket.AF_INET, socket.SOCK_DGRAM,  ("0.0.0.0", 0)),
]:
    s = socket.socket(fam, typ)
    try:
        s.bind(addr)
    except OSError:
        pass
    finally:
        s.close()
'

sleep 0.4

HOST_LOG=$(journalctl -u "$TARGET_HOST" --no-pager -o cat)
NETNS_LOG=$(journalctl -u "$TARGET_NETNS" --no-pager -o cat)

expect_present() {
  local label="$1" log="$2" needle="$3"
  if printf '%s\n' "$log" | grep -Fq "$needle"; then
    echo "ok    $label"
  else
    echo "WRONG $label (missing: $needle)"
    FAIL=1
  fi
}

expect_absent() {
  local label="$1" log="$2" needle="$3"
  if printf '%s\n' "$log" | grep -Fq "$needle"; then
    echo "WRONG $label (unexpected: $needle)"
    FAIL=1
  else
    echo "ok    $label"
  fi
}

expect_present "host refused tcp4 18081" "$HOST_LOG" "refused bind: tcp ipv4 port 18081 (EPERM from SocketBindDeny) in $TARGET_HOST"
expect_present "host refused udp4 0"     "$HOST_LOG" "refused bind: udp ipv4 port 0 (EPERM from SocketBindDeny) in $TARGET_HOST"
expect_present "host refused udp4 18082" "$HOST_LOG" "refused bind: udp ipv4 port 18082 (EPERM from SocketBindDeny) in $TARGET_HOST"
expect_present "host refused tcp6 18083" "$HOST_LOG" "refused bind: tcp ipv6 port 18083 (EPERM from SocketBindDeny) in $TARGET_HOST"
expect_absent  "host allowed tcp4 18080" "$HOST_LOG" "port 18080"
expect_absent  "host EACCES tcp4 81"     "$HOST_LOG" "port 81"
expect_present "netns refused tcp4 19001" "$NETNS_LOG" "refused bind: tcp ipv4 port 19001 (EPERM from SocketBindDeny) in $TARGET_NETNS"
expect_present "netns refused udp4 0"     "$NETNS_LOG" "refused bind: udp ipv4 port 0 (EPERM from SocketBindDeny) in $TARGET_NETNS"

# Stop watcher explicitly now and verify nothing outlives the probe.
sudo -n systemctl stop "$WATCHER"
sudo -n systemctl reset-failed "$WATCHER" 2>/dev/null || true
if sudo -n "$BPFTOOL" prog list | grep -q "name on_sock_addr"; then
  echo "WRONG BPF program on_sock_addr still loaded after watcher stop"
  FAIL=1
else
  echo "ok    BPF program unloaded cleanly on watcher stop"
fi

exit "$FAIL"
