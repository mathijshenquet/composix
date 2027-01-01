{ pkgs, cix }:

# CIP-115 §3.5: compose `limits` map one to one onto systemd, and bad values
# are refused at check time with an error that teaches.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  # After SIGUSR1 it touches 8M more memory every 100ms, far past its 64M limit.
  # It waits, because `cix up` rightly fails when a service dies while it looks.
  hog = pkgs.runCommand "scenario-limits-hog" { } ''
    mkdir -p "$out/opt/limits"
    cat > "$out/opt/limits/hog.py" <<'PY'
    import signal
    import time
    signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR1])
    print("limits-hog ready", flush=True)
    signal.sigwait([signal.SIGUSR1])
    chunks = []
    for step in range(1, 64):
        chunks.append(bytearray(8 * 1024 * 1024))
        print("limits-hog holds " + str(8 * step) + "M", flush=True)
        time.sleep(0.1)
    print("limits-hog survived", flush=True)
    time.sleep(3600)
    PY
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/limits/hog.py"],"mounts":["/opt/limits"]}
    EOF
  '';
  idle = pkgs.runCommand "scenario-limits-idle" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/idle" <<'SH'
    #!${pkgs.runtimeShell}
    exec ${pkgs.coreutils}/bin/sleep infinity
    SH
    chmod 0755 "$out/bin/idle"
    cat > "$out/cix-manifest.json" <<'EOF'
    {"cixManifest":0,"start":["bin/idle"]}
    EOF
  '';
  compose = limits: pkgs.writeText "scenario-limits.json" ''
    {
      "cixCompose": 1,
      "name": "limits",
      "children": {
        "hog": {
          "item": "scenario-limits-hog:v1",
          "restart": false,
          "limits": { "memory": "64m" }
        },
        "idle": {
          "item": "scenario-limits-idle:v1",
          "limits": ${limits}
        }
      }
    }
  '';
  # memoryHigh sits on the idle service: without swap it throttles the hog so hard
  # that it never reaches its memory limit.
  good = compose ''{ "memoryHigh": "48MiB", "cpu": "50%", "cpus": "0,2-3", "nice": 5, "files": 2048 }'';
  bad = compose ''{ "memory": "48M", "memoryHigh": "64M" }'';
in
scenario.nodeWith {
  virtualisation.cores = 4;
  # The test VM panics on every OOM kill, also one inside a cgroup.
  boot.kernel.sysctl."vm.panic_on_oom" = pkgs.lib.mkForce 0;
} ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.succeed(env + "cix tag $(nix store add-path ${hog}) scenario-limits-hog:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${idle}) scenario-limits-idle:v1")

  with subtest("a bad value is refused at check time and the error teaches"):
      machine.succeed("cp ${bad} /tmp/scenario/compose.json")
      status, output = machine.execute(env + "cix compose check /tmp/scenario/compose.json 2>&1")
      print(output)
      assert status != 0, output
      assert "children.idle.limits.memoryHigh" in output and "must be lower" in output, output

  machine.succeed("cp ${good} /tmp/scenario/compose.json")
  machine.succeed(env + "cix up /tmp/scenario/compose.json")

  with subtest("exceeding memory kills the service"):
      machine.wait_until_succeeds("journalctl -u cix-limits-hog.service --no-pager -o cat | grep -Fx 'limits-hog ready'", timeout=60)
      machine.succeed("systemctl kill --signal USR1 --kill-whom main cix-limits-hog.service")
      machine.wait_until_succeeds("systemctl show cix-limits-hog.service --property=Result --value | grep -qx oom-kill", timeout=60)
      journal = machine.succeed("journalctl -u cix-limits-hog.service --no-pager -o cat")
      assert "limits-hog holds 8M" in journal, journal
      assert "limits-hog survived" not in journal, journal
      assert "limits-hog holds 80M" not in journal, journal

  with subtest("systemd applies every limit that check accepts"):
      # Spellings such as 64m used to reach the unit as written, and systemd ignored them.
      assert machine.succeed("systemctl show cix-limits-hog.service --property=MemoryMax --value").strip() == str(64 * 1024 * 1024)
      machine.fail("journalctl -b --no-pager -o cat | grep -i 'ignoring' | grep -q 'cix-limits'")

  with subtest("memoryHigh, cpu, cpus, nice and files reach the running process"):
      unit = "cix-limits-idle.service"
      machine.wait_until_succeeds(f"systemctl is-active --quiet {unit}")
      pid = machine.succeed(f"systemctl show {unit} --property=MainPID --value").strip()
      assert machine.succeed(f"ps -o ni= -p {pid}").strip() == "5"
      machine.succeed(f"grep -E '^Max open files +2048 +2048 ' /proc/{pid}/limits")
      machine.succeed(f"grep -E '^Cpus_allowed_list:\\s+0,2-3$' /proc/{pid}/status")
      cgroup = machine.succeed(f"systemctl show {unit} --property=ControlGroup --value").strip()
      assert machine.succeed(f"cat /sys/fs/cgroup{cgroup}/cpu.max").split()[0] == "50000", "cpu.max"
      assert machine.succeed(f"cat /sys/fs/cgroup{cgroup}/memory.high").strip() == str(48 * 1024 * 1024), "memory.high"

  machine.succeed(env + "cix down limits")
''
