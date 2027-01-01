{ pkgs, cix }:

let
  scenario = import ./lib.nix { inherit pkgs cix; };
  py = "${pkgs.python3}/bin/python3";

  bindProbe = pkgs.runCommand "scenario-refusals-probe" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/bind-probe" <<'PY'
    #!${py}
    import errno
    import socket
    import time

    def try_bind(fam, typ, addr):
        s = socket.socket(fam, typ)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            s.bind(addr)
            return 0
        except OSError as err:
            return err.errno
        finally:
            s.close()

    assert try_bind(socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", 18080)) == 0
    assert try_bind(socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", 18081)) == errno.EPERM
    assert try_bind(socket.AF_INET, socket.SOCK_DGRAM, ("0.0.0.0", 0)) == errno.EPERM
    assert try_bind(socket.AF_INET, socket.SOCK_DGRAM, ("127.0.0.1", 18082)) == errno.EPERM
    assert try_bind(socket.AF_INET6, socket.SOCK_STREAM, ("::1", 18083)) == errno.EPERM
    print("bind-probe-done", flush=True)
    time.sleep(300)
    PY
    chmod 0755 "$out/bin/bind-probe"
    cat > "$out/cix-manifest.json" <<'EOF'
    {"cixManifest":0,"start":["bin/bind-probe"],"ports":{"http":{"value":18080,"protocol":"tcp"}}}
    EOF
  '';

  composeProbe = pkgs.runCommand "scenario-refusals-compose-probe" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/probe" <<'PY'
    #!${py}
    import errno
    import socket
    import time

    for fam, typ, addr in [
        (socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", 18089)),
        (socket.AF_INET, socket.SOCK_DGRAM, ("0.0.0.0", 0)),
    ]:
        s = socket.socket(fam, typ)
        try:
            s.bind(addr)
            raise SystemExit("expected EPERM")
        except PermissionError:
            pass
        finally:
            s.close()
    print("compose-probe-done", flush=True)
    time.sleep(300)
    PY
    chmod 0755 "$out/bin/probe"
    cat > "$out/cix-manifest.json" <<'EOF'
    {"cixManifest":0,"start":["bin/probe"],"ports":{"http":{"value":18080,"protocol":"tcp"}}}
    EOF
  '';

  composeJson = pkgs.writeText "scenario-refusals-compose.json" ''
    {
      "cixCompose": 1,
      "name": "refstack",
      "children": {
        "probe": { "item": "scenario-refprobe:v1" }
      }
    }
  '';

  bindSame = pkgs.writeText "bind-same.py" ''
    import socket
    import sys

    port = int(sys.argv[1])
    n = int(sys.argv[2])
    for _ in range(n):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.bind(("127.0.0.1", port))
        except PermissionError:
            pass
        finally:
            s.close()
  '';

  bindSpread = pkgs.writeText "bind-spread.py" ''
    import socket
    import sys

    n = int(sys.argv[1])
    for i in range(n):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            s.bind(("127.0.0.1", 20000 + i % 1000))
        except PermissionError:
            pass
        finally:
            s.close()
  '';

  # Findings 1 & 2: inner fake unit, escape sequence cgroup, deep nesting (>4), and >32-level unresolved.
  nestedProbe = pkgs.writeText "nested-probe.py" ''
    import os
    import sys

    root = "/sys/fs/cgroup" + open("/proc/self/cgroup").read().strip().split("::")[1]
    deep33 = b"/".join([b"d"] * 33)
    cases = [
        (b"sshd.service", "22001"),
        (b"\x1b[2J\x1b]0;owned\x07x.service", "22002"),
        (b"a/b/c/d/e", "22003"),
        (deep33, "22004"),
    ]
    for rel, port in cases:
        p = os.path.join(root.encode(), rel)
        os.makedirs(p, exist_ok=True)
        pid = os.fork()
        if pid == 0:
            with open(p + b"/cgroup.procs", "w") as f:
                f.write(str(os.getpid()))
            os.execv(sys.executable, [sys.executable, "${bindSame}", port, "1"])
        os.waitpid(pid, 0)
  '';
in
scenario.nodeWith
  {
    imports = [ ../refusals-module.nix ];
    services.cix.refusals.package = cix;
    environment.systemPackages = [ pkgs.bpftools ];
    virtualisation.cores = 2;
  }
  ''
    run_deny = "systemd-run --wait --property=DynamicUser=yes --property=SocketBindDeny=any "

    # 1. Service boots hardened by default and `cix --help` has no public `refusals` command.
    machine.wait_for_unit("cix-refusals.service")
    help_out = machine.succeed("cix --help")
    assert "refusals" not in help_out, f"unexpected public refusals command in help:\n{help_out}"
    caps = machine.succeed("systemctl show cix-refusals.service --property=CapabilityBoundingSet --value").strip()
    assert set(caps.split()) == {"cap_bpf", "cap_perfmon"}, f"unexpected capabilities: {caps!r}"

    # 2. Core promise: `journalctl -u` on a real `cix run` unit shows refusals with protocol, port, and PORT hint.
    item = machine.succeed("nix-store --add ${bindProbe}").strip()
    unit = machine.succeed("cix run " + item + " --detach").strip()
    machine.wait_until_succeeds(f"journalctl --no-pager -u {unit} | grep -F bind-probe-done")
    machine.wait_until_succeeds(f"journalctl --no-pager -u {unit} | grep -F 'tcp port 18083'")

    ulog = machine.succeed(f"journalctl --no-pager -u {unit}")
    assert "refused bind on tcp port 18081 (ipv4," in ulog and "PORT" in ulog, f"missing tcp4 18081:\n{ulog}"
    assert "refused bind on udp port 0 (ipv4," in ulog, f"missing udp4 0:\n{ulog}"
    assert "refused bind on udp port 18082 (ipv4," in ulog, f"missing udp4 18082:\n{ulog}"
    assert "refused bind on tcp port 18083 (ipv6," in ulog, f"missing tcp6 18083:\n{ulog}"
    assert "port 18080" not in ulog, f"allowed port 18080 leaked into journal:\n{ulog}"
    machine.succeed(f"systemctl stop {unit}")

    # 3. Compose service: BOTH `journalctl -u` AND `cix logs refstack/probe` show the refused binds.
    machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix tag $(nix store add-path ${composeProbe}) scenario-refprobe:v1")
    machine.succeed("cp ${composeJson} /tmp/scenario/compose.json")
    machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix up /tmp/scenario/compose.json")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-refstack-probe.service | grep -F compose-probe-done")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-refstack-probe.service | grep -F 'udp port 0'")
    cix_logs = machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix logs refstack/probe")
    assert "refused bind on tcp port 18089" in cix_logs, f"cix logs missing tcp 18089:\n{cix_logs}"
    assert "refused bind on udp port 0" in cix_logs, f"cix logs missing udp 0:\n{cix_logs}"
    machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix down refstack")

    # 4. Findings 1 & 2: escape sequences, outermost unit wins, nesting >4, >32 unresolved, >127-byte unit name.
    machine.succeed(run_deny + "--unit=outer.service --property=Delegate=yes ${py} ${nestedProbe}")
    machine.wait_until_succeeds("journalctl --no-pager -u outer.service | grep -F 'tcp port 22003'")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-refusals.service | grep -F 'unit <unknown>'")

    outer_log = machine.succeed("journalctl --no-pager -u outer.service")
    assert "\x1b" not in outer_log and "\x07" not in outer_log, f"control bytes in outer.service journal: {outer_log!r}"
    for p in ("22001", "22002", "22003"):
        assert f"tcp port {p}" in outer_log, f"missing port {p} on outer.service:\n{outer_log}"
    sshd_log = machine.succeed("journalctl --no-pager -u sshd.service")
    assert "22001" not in sshd_log, f"inner unit spoofed sshd.service:\n{sshd_log}"

    long_unit = "cix-long-" + ("a" * 140) + ".service"
    machine.succeed(run_deny + f"--unit={long_unit} ${py} ${bindSame} 22010 1")
    machine.wait_until_succeeds(f"journalctl --no-pager -u {long_unit} | grep -F 'tcp port 22010'")

    # 5. Repeat rate limiting: 200 identical refusals emit 1 refusal + 1 suppressed summary (flushed on stop).
    machine.succeed(run_deny + "--unit=repeat.service ${py} ${bindSame} 21000 200")
    machine.wait_until_succeeds("journalctl --no-pager -u repeat.service | grep -F 'tcp port 21000'")
    # Stopping cix-refusals (SIGTERM) flushes pending suppressed counts AND unloads BPF cleanly.
    machine.succeed("systemctl stop cix-refusals.service")
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")
    rep_log = machine.succeed("journalctl --no-pager -u repeat.service")
    assert rep_log.count("refused bind on tcp port 21000") == 1, f"expected 1 refusal line, got:\n{rep_log}"
    assert "suppressed 199 repeated refused bind(s) on tcp port 21000" in rep_log, f"missing suppressed count:\n{rep_log}"

    # 6. Finding 4: lost events during ring buffer overflow are reported in cix-refusals.service journal.
    machine.succeed("systemctl start cix-refusals.service")
    pid = machine.succeed("systemctl show cix-refusals.service --property=MainPID --value").strip()
    machine.succeed(f"kill -STOP {pid}")
    machine.succeed(run_deny + "--unit=flood.service ${py} ${bindSpread} 2000")
    machine.succeed(f"kill -CONT {pid}")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-refusals.service | grep -F 'refused binds were lost'")

    # 7. Clean unload on SIGKILL.
    pid = machine.succeed("systemctl show cix-refusals.service --property=MainPID --value").strip()
    machine.succeed(f"kill -KILL {pid}")
    machine.succeed("systemctl stop cix-refusals.service")
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")

    # 8. Finding 5 & unsupported kernel: ftrace_enabled=0 exits 78 and stays down with NRestarts=0;
    #    SocketBindDeny= keeps enforcing normally; missing BTF / missing symbol exit 78 with one clear line.
    machine.succeed("systemctl reset-failed cix-refusals.service || true")
    machine.succeed("sysctl -w kernel.ftrace_enabled=0")
    rc, _ = machine.execute("systemctl start cix-refusals.service")
    assert rc != 0, "expected cix-refusals.service to fail when ftrace_enabled=0"
    machine.sleep(6)
    nrestarts = machine.succeed("systemctl show cix-refusals.service --property=NRestarts --value").strip()
    status = machine.succeed("systemctl show cix-refusals.service --property=ExecMainStatus --value").strip()
    assert nrestarts == "0", f"expected no restart loop, got NRestarts={nrestarts}"
    assert status == "78", f"expected exit status 78, got {status}"
    machine.succeed("journalctl --no-pager -u cix-refusals.service | grep -F 'ftrace_enabled is off'")
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")
    # Refusals themselves still enforce while cix-refusals is down.
    machine.succeed(run_deny + "--unit=still-denied.service ${py} -c 'import socket; s=socket.socket(); \ntry: s.bind((\"127.0.0.1\", 23000)); raise SystemExit(1)\nexcept PermissionError: pass'")
    machine.succeed("sysctl -w kernel.ftrace_enabled=1")

    # Mid-watch ftrace_enabled=0 also stops the service cleanly without a restart loop.
    machine.succeed("systemctl reset-failed cix-refusals.service || true")
    machine.succeed("systemctl start cix-refusals.service")
    machine.succeed("sysctl -w kernel.ftrace_enabled=0")
    machine.wait_until_succeeds("! systemctl is-active cix-refusals.service")
    machine.succeed("sysctl -w kernel.ftrace_enabled=1")
    assert machine.succeed("systemctl show cix-refusals.service --property=ExecMainStatus --value").strip() == "78"
    assert machine.succeed("systemctl show cix-refusals.service --property=NRestarts --value").strip() == "0"
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")

    rc, out = machine.execute("cix refusals-helper --btf /nonexistent/btf/vmlinux 2>&1")
    assert rc == 78 and "kernel BTF is unavailable" in out, f"expected rc=78 missing BTF, got rc={rc}: {out}"
    machine.succeed("${py} -c 'import struct; open(\"/tmp/empty.btf\", \"wb\").write(struct.pack(\"<HBBIIIII\", 0xeb9f, 1, 0, 24, 0, 0, 0, 0))'")
    rc, out = machine.execute("cix refusals-helper --btf /tmp/empty.btf 2>&1")
    assert rc == 78 and "__cgroup_bpf_run_filter_sock_addr" in out, f"expected rc=78 missing symbol, got rc={rc}: {out}"
  ''
