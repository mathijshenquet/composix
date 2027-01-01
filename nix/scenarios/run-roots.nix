{ pkgs, cix }:

# Every `cix run` has a root and a user of its own, and no other run takes them away.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  item = name: manifest: pkgs.runCommand "scenario-${name}" { } ''
    mkdir -p "$out"
    cp ${pkgs.writeText "${name}.json" (builtins.toJSON ({ cixManifest = 0; } // manifest))} "$out/cix-manifest.json"
  '';
  sh = script: [ "${pkgs.bash}/bin/sh" "-c" script ];
  env.PATH.default = "${pkgs.coreutils}/bin";
  # It looks until the host says stop, and the exit status tells what it saw.
  worker = item "worker" {
    kind = "app";
    inherit env;
    start = sh "echo WORKER-UP; while read -r word < /etc/hosts && test -e ${pkgs.coreutils}/bin/ls && test -r /proc/self/stat; do sleep 0.2; done; echo WORKER-BLIND; exit 7";
  };
  tick = item "tick" {
    kind = "app";
    inherit env;
    start = sh "ls /proc/self/stat && echo TICK-SEES";
  };
  idle = item "idle" {
    inherit env;
    start = sh "ls -d /run/cix/gcroots; echo IDLE-UP; exec sleep infinity";
  };
  bare = item "bare" { start = [ "${pkgs.coreutils}/bin/sleep" "infinity" ]; };
in
scenario.node ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  for name, path in [("worker", "${worker}"), ("tick", "${tick}"), ("idle", "${idle}"), ("bare", "${bare}")]:
      machine.succeed(env + f"cix tag $(nix store add-path {path}) scenario-{name}:v1")

  def units(pattern):
      return machine.succeed(f"systemctl list-units --plain --no-legend --state=active '{pattern}' | cut -d' ' -f1").split()

  def show(unit, name):
      return machine.succeed(f"systemctl show -P {name} {unit}").strip()

  # To the sweep a root counts as left only after a minute.
  def age_roots():
      machine.succeed("touch -d '5 minutes ago' /run/cix/closed-roots/cix-run-*")

  def start(name):
      return machine.succeed(env + f"cix run --detach scenario-{name}:v1").strip().splitlines()[-1]

  with subtest("two runs of one app have a root each, and keep it when another run sweeps"):
      for run in ["one", "two"]:
          machine.succeed(f"systemd-run --unit=run-{run} --setenv=PATH=$PATH --setenv=CIX_STATE_DIR=/var/lib/cix-index ${cix}/bin/cix run scenario-worker:v1")
      machine.wait_until_succeeds("test $(journalctl --no-pager -o cat -u 'cix-run-scenario-worker-*' | grep -cx WORKER-UP) = 2", timeout=60)
      workers = units("cix-run-scenario-worker-*.service")
      roots = {show(unit, "RootDirectory") for unit in workers}
      assert len(workers) == 2 and len(roots) == 2, (workers, roots)
      machine.succeed("mkdir -p /run/cix/closed-roots/cix-run-left-behind.service")
      age_roots()
      first = start("idle")
      machine.fail("test -e /run/cix/closed-roots/cix-run-left-behind.service")
      machine.sleep(2)
      assert units("cix-run-scenario-worker-*.service") == workers
      machine.fail("journalctl --no-pager -o cat -u 'cix-run-scenario-worker-*' | grep -x WORKER-BLIND")

  with subtest("the root of an app goes with it"):
      machine.succeed("systemctl stop " + " ".join(workers))
      machine.wait_until_succeeds("! systemctl is-active run-one.service run-two.service", timeout=30)
      for root in roots:
          machine.fail(f"test -e {root}")

  with subtest("two services have a user each, and do not see the GC roots"):
      second = start("idle")
      machine.wait_until_succeeds(f"journalctl --no-pager -o cat -u {second} | grep -x IDLE-UP", timeout=30)
      for name in ["User", "UID", "RuntimeDirectory"]:
          assert show(first, name) != show(second, name), (name, show(first, name))
      machine.fail(f"journalctl --no-pager -o cat -u {second} | grep -x /run/cix/gcroots")

  with subtest("the second run of an item needs no new probe"):
      before = machine.succeed("ls /run/cix/probes")
      machine.succeed("systemctl stop " + start("idle"))
      assert machine.succeed("ls /run/cix/probes") == before, before

  with subtest("a scheduled app still has its root after a sweep"):
      timer = machine.succeed(env + "cix run --schedule '*:*:0/2' scenario-tick:v1").strip().splitlines()[-1]
      service = timer.replace(".timer", ".service")
      seen = f"test $(journalctl --no-pager -o cat -u {service} | grep -cx TICK-SEES) -ge "
      machine.wait_until_succeeds(seen + "1", timeout=60)
      age_roots()
      machine.succeed("systemctl stop " + start("idle"))
      count = int(machine.succeed(f"journalctl --no-pager -o cat -u {service} | grep -cx TICK-SEES"))
      machine.wait_until_succeeds(seen + str(count + 2), timeout=60)
      assert show(service, "Result") == "success"
      machine.succeed(f"systemctl stop {timer}")

  with subtest("cix exec looks for a program where the service looks"):
      machine.succeed(env + f"cix exec {second} -- ls /proc/self/stat")
      unit = start("bare")
      said = machine.fail(env + f"cix exec {unit} -- ls 2>&1")
      assert "is not on the PATH of the service" in said, said
      said = machine.fail(env + f"cix exec {unit} 2>&1 < /dev/null")
      assert "there is no `sh` on the PATH of the service" in said, said
''
