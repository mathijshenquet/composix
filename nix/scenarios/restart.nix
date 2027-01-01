{ pkgs, cix }:

# CIP-115 §3.3: every SERVICE restarts after a crash and by default never
# gives up, with a growing delay; an exit with status 0 stays down; compose
# tunes the delay, opts into giving up with a burst, or disables the restart;
# LIVENESS only detects a hang.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  # SIGUSR1 makes it exit with status 0; SIGKILL is the crash.
  worker = pkgs.runCommand "scenario-restart-worker" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/worker" <<'SH'
    #!${pkgs.runtimeShell}
    trap 'echo restart-worker clean exit; exit 0' USR1
    echo restart-worker started
    while true; do ${pkgs.coreutils}/bin/sleep 1 & wait $!; done
    SH
    chmod 0755 "$out/bin/worker"
    cat > "$out/cix-manifest.json" <<'EOF'
    {"cixManifest":0,"start":["bin/worker"]}
    EOF
  '';
  # Never sends WATCHDOG=1, so systemd kills it for a hang after three intervals.
  hang = pkgs.runCommand "scenario-restart-hang" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/hang" <<'SH'
    #!${pkgs.runtimeShell}
    exec ${pkgs.coreutils}/bin/sleep infinity
    SH
    chmod 0755 "$out/bin/hang"
    cat > "$out/cix-manifest.json" <<'EOF'
    {"cixManifest":0,"start":["bin/hang"],"liveness":{"type":"notify","interval":"2s"}}
    EOF
  '';
  compose = pkgs.writeText "scenario-restart.json" ''
    {
      "cixCompose": 1,
      "name": "restart",
      "children": {
        "default": { "item": "scenario-restart-worker:v1" },
        "tuned": {
          "item": "scenario-restart-worker:v1",
          "restart": { "delay": "2s", "burst": 3, "window": "2min" }
        },
        "off": { "item": "scenario-restart-worker:v1", "restart": false },
        "hang": { "item": "scenario-restart-hang:v1", "restart": false }
      }
    }
  '';
in
scenario.node ''
  import time

  env = "CIX_STATE_DIR=/var/lib/cix-index "

  def prop(unit, name):
      return machine.succeed(f"systemctl show {unit} --property={name} --value").strip()

  def crash(unit):
      pid = prop(unit, "MainPID")
      assert pid != "0", f"{unit} has no main process"
      machine.succeed(f"kill -9 {pid}")
      return pid

  def wait_restarted(unit, old_pid, restarts):
      machine.wait_until_succeeds(
          f"test \"$(systemctl show {unit} --property=NRestarts --value)\" = {restarts}"
          f" && systemctl is-active --quiet {unit}"
          f" && test \"$(systemctl show {unit} --property=MainPID --value)\" != {old_pid}",
          timeout=90,
      )

  machine.succeed(env + "cix tag $(nix store add-path ${worker}) scenario-restart-worker:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${hang}) scenario-restart-hang:v1")
  machine.succeed("cp ${compose} /tmp/scenario/compose.json")
  machine.succeed(env + "cix up /tmp/scenario/compose.json")
  for unit in ["default", "tuned", "off"]:
      machine.wait_until_succeeds(f"systemctl is-active --quiet cix-restart-{unit}.service", timeout=30)

  with subtest("kill -9 restarts a service that declares no probe, and it never gives up"):
      unit = "cix-restart-default.service"
      assert prop(unit, "StartLimitIntervalUSec") == "0", prop(unit, "StartLimitIntervalUSec")
      for restarts in range(1, 6):
          old = crash(unit)
          wait_restarted(unit, old, restarts)
      machine.succeed(f"journalctl -u {unit} --no-pager | grep -c 'restart-worker started' | grep -qx 6")
      assert prop(unit, "RestartUSec") == "1s", prop(unit, "RestartUSec")
      next_delay = prop(unit, "RestartUSecNext")
      print("delay before the next restart: " + next_delay)
      assert next_delay not in ("1s", "0", ""), "the restart delay did not grow: " + next_delay

  with subtest("an exit with status 0 stays down"):
      machine.succeed("systemctl kill --signal=SIGUSR1 cix-restart-default.service")
      machine.wait_until_succeeds("systemctl show cix-restart-default.service --property=ActiveState --value | grep -qx inactive", timeout=30)
      time.sleep(3)
      assert prop("cix-restart-default.service", "ActiveState") == "inactive"
      assert prop("cix-restart-default.service", "Result") == "success"
      assert prop("cix-restart-default.service", "NRestarts") == "5"

  with subtest("compose tunes the delay, and a burst opts into giving up"):
      unit = "cix-restart-tuned.service"
      assert prop(unit, "RestartUSec") == "2s", prop(unit, "RestartUSec")
      old = crash(unit)
      before = time.monotonic()
      wait_restarted(unit, old, 1)
      assert time.monotonic() - before >= 2, "restarted before the 2s delay"
      old = crash(unit)
      wait_restarted(unit, old, 2)
      crash(unit)
      machine.wait_until_succeeds(f"systemctl show {unit} --property=Result --value | grep -qx start-limit-hit", timeout=30)
      assert prop(unit, "ActiveState") == "failed"

  with subtest("restart false leaves a crashed service down"):
      unit = "cix-restart-off.service"
      crash(unit)
      machine.wait_until_succeeds(f"systemctl show {unit} --property=ActiveState --value | grep -qx failed", timeout=30)
      time.sleep(3)
      assert prop(unit, "ActiveState") == "failed"
      assert prop(unit, "NRestarts") == "0"

  with subtest("LIVENESS detects a hang but does not itself restart"):
      unit = "cix-restart-hang.service"
      machine.wait_until_succeeds(f"systemctl show {unit} --property=Result --value | grep -qx watchdog", timeout=30)
      time.sleep(3)
      assert prop(unit, "ActiveState") == "failed"
      assert prop(unit, "NRestarts") == "0"

  machine.succeed(env + "cix down restart")

  with subtest("cix run --detach restarts after kill -9 too"):
      item = machine.succeed("nix-store --add ${worker}").strip()
      unit = machine.succeed(f"cix run {item} --detach").strip()
      machine.wait_until_succeeds(f"systemctl is-active --quiet {unit}", timeout=30)
      old = crash(unit)
      wait_restarted(unit, old, 1)
      machine.succeed(f"systemctl stop {unit}")
''
