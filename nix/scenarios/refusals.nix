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

  mkCompose = name: svc: extra: pkgs.writeText "scenario-refusals-${name}.json" ''
    {
      "cixCompose": 1,
      "name": "${name}"${extra},
      "children": {
        "${svc}": { "item": "scenario-refprobe:v1" }
      }
    }
  '';

  composeDash = mkCompose "sb" "web-api" "";
  composeNs = mkCompose "sd" "plain" '', "logNamespace": true'';

  bindOne = pkgs.writeText "bind-one.py" ''
    import socket
    import sys

    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("127.0.0.1", int(sys.argv[1])))
    except PermissionError:
        pass
    finally:
        s.close()
  '';

  # Finding 3 reproduction: delegated service creates `cix-victim.service/d/d/...` (31 levels)
  # plus an escape-sequence inner cgroup; outermost unit must win on both.
  nestedProbe = pkgs.writeText "nested-probe.py" ''
    import os
    import sys

    root = "/sys/fs/cgroup" + open("/proc/self/cgroup").read().strip().split("::")[1]
    cases = [
        (b"cix-victim.service" + b"/d" * 31, "22031"),
        (b"\x1b[2J\x1b]0;owned\x07cix-x.service", "22032"),
    ]
    for rel, port in cases:
        p = os.path.join(root.encode(), rel)
        os.makedirs(p, exist_ok=True)
        pid = os.fork()
        if pid == 0:
            with open(p + b"/cgroup.procs", "w") as f:
                f.write(str(os.getpid()))
            os.execv(sys.executable, [sys.executable, "${bindOne}", port])
        os.waitpid(pid, 0)
  '';

  flood = pkgs.runCommandCC "refusals-flood" { } ''
    mkdir -p "$out/bin"
    cat > flood.c <<'C'
    #include <arpa/inet.h>
    #include <errno.h>
    #include <stdio.h>
    #include <stdlib.h>
    #include <sys/wait.h>
    #include <time.h>
    #include <unistd.h>

    int main(int argc, char **argv) {
        int procs = atoi(argv[1]), secs = atoi(argv[2]);
        int first = atoi(argv[3]), ports = atoi(argv[4]);
        for (int p = 0; p < procs; p++) {
            if (fork() == 0) {
                int s = socket(AF_INET, SOCK_STREAM, 0);
                unsigned long n = 0;
                time_t end = time(0) + secs;
                while (time(0) < end) {
                    for (int k = 0; k < 256; k++, n++) {
                        struct sockaddr_in a = {
                            .sin_family = AF_INET,
                            .sin_port = htons((unsigned short)(first + (n + p * 7919) % ports)),
                            .sin_addr.s_addr = htonl(0x7f000001),
                        };
                        (void)bind(s, (struct sockaddr *)&a, sizeof(a));
                    }
                }
                _exit(0);
            }
        }
        while (wait(0) > 0) {}
        return 0;
    }
    C
    cc -O2 -Wall -Wextra flood.c -o "$out/bin/flood"
  '';
in
scenario.nodeWith
  {
    # `services.cix.enable` alone turns the service on.
    imports = [ scenario.moduleConfig ];
    environment.systemPackages = [ pkgs.bpftools ];
    system.switch.enable = true;
    virtualisation.cores = 4;
    virtualisation.memorySize = 2048;
  }
  ''
    import time

    deny = "systemd-run --property=DynamicUser=yes --property=SocketBindDeny=any "

    # 1. Service boots hardened (Type=exec, CAP_BPF+CAP_PERFMON, no AmbientCapabilities, no public command).
    machine.wait_for_unit("cix-refusals.service")
    machine.wait_for_unit("multi-user.target")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-refusals.service | grep -F 'watching refused binds'")
    assert "refusals" not in machine.succeed("cix --help")
    caps = machine.succeed("systemctl show cix-refusals.service --property=CapabilityBoundingSet --value").strip()
    assert set(caps.split()) == {"cap_bpf", "cap_perfmon"}, f"unexpected caps: {caps!r}"
    assert machine.succeed("systemctl show cix-refusals.service --property=AmbientCapabilities --value").strip() == ""

    # 2. Core `cix run`: TCP4, UDP4:0, UDP4, TCP6 refused + allowed port 18080 ignored.
    item = machine.succeed("nix-store --add ${bindProbe}").strip()
    unit = machine.succeed("cix run " + item + " --detach").strip()
    machine.wait_until_succeeds(f"journalctl --no-pager -u {unit} | grep -F bind-probe-done")
    machine.wait_until_succeeds(f"journalctl --no-pager -u {unit} | grep -F 'tcp port 18083'")
    ulog = machine.succeed(f"journalctl --no-pager -u {unit}")
    for want in ("tcp port 18081 (ipv4,", "udp port 0 (ipv4,", "udp port 18082 (ipv4,", "tcp port 18083 (ipv6,"):
        assert f"refused bind on {want}" in ulog and "PORT" in ulog, f"missing {want} in:\n{ulog}"
    assert "port 18080" not in ulog, f"allowed port 18080 leaked:\n{ulog}"
    machine.succeed(f"systemctl stop {unit}")

    # 3. Service with "-" in its name (`web-api` -> `cix-sb-web\x2dapi.service`) and `logNamespace: true`.
    machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix tag $(nix store add-path ${composeProbe}) scenario-refprobe:v1")
    for cfg, target, unit_name in [
        ("${composeDash}", "sb/web-api", r"cix-sb-web\x2dapi.service"),
        ("${composeNs}", "sd/plain", "cix-sd-plain.service"),
    ]:
        machine.succeed(f"cp {cfg} /tmp/scenario/compose.json")
        machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix up /tmp/scenario/compose.json")
        machine.wait_until_succeeds(f"CIX_STATE_DIR=/var/lib/cix-index cix logs {target} | grep -F 'udp port 0'")
        clogs = machine.succeed(f"CIX_STATE_DIR=/var/lib/cix-index cix logs {target}")
        assert "refused bind on tcp port 18089" in clogs and "refused bind on udp port 0" in clogs, clogs
        if target == "sb/web-api":
            jlog = machine.succeed(f"journalctl --no-pager -u '{unit_name}'")
            assert "refused bind on tcp port 18089" in jlog, f"journalctl -u missed escaped unit:\n{jlog}"
        machine.succeed(f"CIX_STATE_DIR=/var/lib/cix-index cix down {target.split('/')[0]}")

    # 4. Finding 3: 31-level deep nested `cix-victim.service` and escape-sequence cgroup attribute to `cix-outer.service`.
    machine.succeed(deny + "--wait --property=Delegate=yes --unit=cix-outer.service ${py} ${nestedProbe}")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-outer.service | grep -F 'tcp port 22032'")
    outer_log = machine.succeed("journalctl --no-pager -u cix-outer.service")
    assert "tcp port 22031" in outer_log and "tcp port 22032" in outer_log, outer_log
    assert "\x1b" not in outer_log and "\x07" not in outer_log, repr(outer_log)
    assert "refused bind on" not in machine.succeed("journalctl --no-pager -u cix-victim.service")

    # 5. Non-cix unit is ignored (0 reports).
    machine.succeed(deny + "--wait --unit=other.service ${py} ${bindOne} 22050")
    machine.sleep(1)
    assert "refused bind on" not in machine.succeed("journalctl --no-pager -u other.service")

    # 6. One-port flood (3 procs, 8 s) beside 5 quiet cix services + stop during flood.
    machine.succeed("systemctl restart cix-refusals.service")
    machine.wait_until_succeeds("bpftool prog list | grep -F on_sock_addr")
    machine.succeed(deny + "--unit=cix-flood-one.service ${flood}/bin/flood 3 8 20000 1")
    machine.sleep(1)
    for i in range(5):
        machine.succeed(deny + f"--wait --unit=cix-quiet-one-{i}.service ${py} ${bindOne} 1900{i}")
    for i in range(5):
        machine.wait_until_succeeds(f"journalctl --no-pager -u cix-quiet-one-{i}.service | grep -F 'tcp port 1900{i}'")

    # Stop during active flood must finish promptly and unload BPF cleanly.
    t0 = time.monotonic()
    machine.succeed("systemctl stop cix-refusals.service")
    stop_s = time.monotonic() - t0
    assert stop_s < 4.0, f"systemctl stop during flood took {stop_s:.2f}s"
    assert machine.succeed("systemctl show cix-refusals.service --property=Result --value").strip() == "success"
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")
    one_count = int(machine.succeed("journalctl --no-pager -u cix-flood-one.service | grep -c 'refused bind on'").strip())
    assert one_count == 1, f"expected exactly 1 report for one-port flood in <10s window, got {one_count}"
    machine.succeed("systemctl stop cix-flood-one.service || true")

    # 7. Many-port flood (3 procs, 4 s, 30,000 ports) beside 5 quiet cix services.
    machine.succeed("systemctl start cix-refusals.service")
    machine.wait_until_succeeds("bpftool prog list | grep -F on_sock_addr")
    machine.succeed(deny + "--unit=cix-flood-spread.service ${flood}/bin/flood 3 4 20000 30000")
    machine.sleep(1)
    for i in range(5):
        machine.succeed(deny + f"--wait --unit=cix-quiet-spread-{i}.service ${py} ${bindOne} 1910{i}")
    for i in range(5):
        machine.wait_until_succeeds(f"journalctl --no-pager -u cix-quiet-spread-{i}.service | grep -F 'tcp port 1910{i}'")
    machine.wait_until_succeeds("journalctl --no-pager -u cix-flood-spread.service | grep -F 'further refusals are not shown'")
    spread_count = int(machine.succeed("journalctl --no-pager -u cix-flood-spread.service | grep -c 'refused bind on'").strip())
    assert 1 <= spread_count <= 10, f"expected <= 10 reports per 10s budget, got {spread_count}"
    machine.succeed("systemctl stop cix-flood-spread.service || true")

    # 8. Clean unload on SIGKILL.
    machine.succeed("systemctl kill -s KILL cix-refusals.service")
    machine.succeed("systemctl stop cix-refusals.service")
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")

    # 9. Switch on a kernel setting that cannot do it (`ftrace_enabled=0`): switch exits 0,
    #    system stays `running`, cix-refusals is `inactive` with NRestarts=0, clear line logged.
    machine.succeed("systemctl reset-failed cix-refusals.service || true")
    machine.succeed("sysctl -w kernel.ftrace_enabled=0")
    machine.succeed("/run/current-system/bin/switch-to-configuration test")
    assert machine.succeed("systemctl is-system-running").strip() == "running"
    assert machine.succeed("systemctl show cix-refusals.service --property=ActiveState --value").strip() == "inactive"
    assert machine.succeed("systemctl show cix-refusals.service --property=Result --value").strip() == "success"
    assert machine.succeed("systemctl show cix-refusals.service --property=NRestarts --value").strip() == "0"
    machine.succeed("journalctl --no-pager -u cix-refusals.service | grep -F 'kernel.ftrace_enabled is off'")
    machine.succeed("! bpftool prog list | grep -F on_sock_addr")
    machine.succeed(deny + "--wait --unit=cix-still-denied.service ${py} -c 'import socket; s=socket.socket()\ntry: s.bind((\"127.0.0.1\", 23000)); raise SystemExit(1)\nexcept PermissionError: pass'")
    machine.succeed("sysctl -w kernel.ftrace_enabled=1")
  ''
