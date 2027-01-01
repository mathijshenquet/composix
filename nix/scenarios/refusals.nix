{ pkgs, cix }:

let
  scenario = import ./lib.nix { inherit pkgs cix; };
  bindProbe = pkgs.runCommand "scenario-refusals-probe" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/bind-probe" <<'PY'
    #!${pkgs.python3}/bin/python3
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
in
scenario.nodeWith
  {
    environment.systemPackages = [ pkgs.bpftools ];
  }
  ''
    # 1. Error paths: non-root, missing BTF, and BTF missing the target kernel symbol.
    rc, out = machine.execute("su -s /bin/sh nobody -c 'cix refusals' 2>&1")
    assert rc != 0 and "requires root" in out, f"expected root error, got rc={rc}: {out}"

    rc, out = machine.execute("cix refusals --btf /nonexistent/btf/vmlinux 2>&1")
    assert rc != 0 and "kernel BTF is unavailable" in out, f"expected missing BTF error, got rc={rc}: {out}"

    machine.succeed("${pkgs.python3}/bin/python3 -c 'import struct; open(\"/tmp/empty.btf\", \"wb\").write(struct.pack(\"<HBBIIIII\", 0xeb9f, 1, 0, 24, 0, 0, 0, 0))'")
    rc, out = machine.execute("cix refusals --btf /tmp/empty.btf 2>&1")
    assert rc != 0 and "__cgroup_bpf_run_filter_sock_addr" in out, f"expected missing symbol error, got rc={rc}: {out}"

    item = machine.succeed("nix-store --add ${bindProbe}").strip()

    # 2. Live unfiltered watch against a real `cix run` service (prebuilt BPF, no compiler in VM).
    machine.succeed("rm -f /tmp/refusals.out /tmp/refusals.err /tmp/refusals.pid")
    machine.succeed("sh -c 'cix refusals > /tmp/refusals.out 2> /tmp/refusals.err & echo $! > /tmp/refusals.pid'")
    machine.wait_until_succeeds("grep -F 'watching refused binds' /tmp/refusals.err")

    unit = machine.succeed("cix run " + item + " --detach").strip()
    machine.wait_until_succeeds("journalctl --no-pager -u " + unit + " | grep -F bind-probe-done")
    machine.wait_until_succeeds("grep -F '" + unit + " tcp 18083' /tmp/refusals.out")

    out = machine.succeed("cat /tmp/refusals.out")
    assert f"{unit} tcp 18081 (ipv4," in out, f"missing tcp4 18081 in:\n{out}"
    assert f"{unit} udp 0 (ipv4," in out, f"missing udp4 0 in:\n{out}"
    assert f"{unit} udp 18082 (ipv4," in out, f"missing udp4 18082 in:\n{out}"
    assert f"{unit} tcp 18083 (ipv6," in out, f"missing tcp6 18083 in:\n{out}"
    assert " 18080 " not in out, f"allowed bind 18080 unexpectedly logged:\n{out}"

    machine.succeed("kill -INT $(cat /tmp/refusals.pid)")
    machine.wait_until_succeeds("! kill -0 $(cat /tmp/refusals.pid) 2>/dev/null")
    machine.succeed("! bpftool prog list | grep -F cix_refusals")
    machine.succeed("systemctl stop " + unit)

    # 3. Live unit-filtered watch suppresses refusals from unrelated units.
    machine.succeed("rm -f /tmp/filtered.out /tmp/filtered.err /tmp/filtered.pid")
    machine.succeed("sh -c 'cix refusals cix-refusals-target.service > /tmp/filtered.out 2> /tmp/filtered.err & echo $! > /tmp/filtered.pid'")
    machine.wait_until_succeeds("grep -F 'watching refused binds for cix-refusals-target.service' /tmp/filtered.err")

    machine.succeed("systemd-run --wait --unit=cix-refusals-other.service --property=DynamicUser=yes --property=SocketBindDeny=any ${pkgs.python3}/bin/python3 -c 'import socket\ns=socket.socket()\ntry: s.bind((\"127.0.0.1\", 19099))\nexcept OSError: pass'")
    machine.succeed("systemd-run --wait --unit=cix-refusals-target.service --property=DynamicUser=yes --property=SocketBindDeny=any ${pkgs.python3}/bin/python3 -c 'import socket\ns=socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\ntry: s.bind((\"0.0.0.0\", 0))\nexcept OSError: pass'")
    machine.wait_until_succeeds("grep -F 'cix-refusals-target.service udp 0' /tmp/filtered.out")

    filtered = machine.succeed("cat /tmp/filtered.out")
    assert "cix-refusals-target.service udp 0 (ipv4," in filtered, f"missing target refusal:\n{filtered}"
    assert "cix-refusals-other.service" not in filtered, f"other unit leaked into filtered output:\n{filtered}"

    machine.succeed("kill -INT $(cat /tmp/filtered.pid)")
    machine.wait_until_succeeds("! kill -0 $(cat /tmp/filtered.pid) 2>/dev/null")
    machine.succeed("! bpftool prog list | grep -F cix_refusals")
  ''
