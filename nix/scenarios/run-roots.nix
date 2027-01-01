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
  dotted = item "dotted" {
    inherit env;
    dirs.state = [ "/var/lib/dotted" ];
    start = sh "id -un; exec sleep infinity";
  };
  bare = item "bare" { start = [ "${pkgs.coreutils}/bin/sleep" "infinity" ]; };
in
scenario.node ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  for name, path in [("worker", "${worker}"), ("tick", "${tick}"), ("idle", "${idle}"), ("bare", "${bare}"), ("dotted", "${dotted}")]:
      machine.succeed(env + f"cix tag $(nix store add-path {path}) scenario-{name}:v1")

  # An app is "activating" for as long as it runs.
  def units():
      return machine.succeed("systemctl list-units --plain --no-legend --state=active,activating 'cix-run-*.service' | cut -d' ' -f1").split()

  def show(unit, name):
      return machine.succeed(f"systemctl show -P {name} {unit}").strip()

  # To the sweep a root counts as left only after a minute.
  def age_roots():
      machine.succeed("touch -d '5 minutes ago' /run/cix/closed-roots/cix-run-*")

  def start(name):
      return machine.succeed(env + f"cix run --detach scenario-{name}:v1").strip().splitlines()[-1]

  with subtest("two runs of one app have a root each, and keep it when another run sweeps"):
      for run in ["one", "two"]:
          machine.succeed(env + f"cix run scenario-worker:v1 > /tmp/run-{run}.log 2>&1 < /dev/null & true")
      machine.wait_until_succeeds("grep -x WORKER-UP /tmp/run-one.log && grep -x WORKER-UP /tmp/run-two.log", timeout=30)
      workers = units()
      roots = {show(unit, "RootDirectory") for unit in workers}
      assert len(workers) == 2 and len(roots) == 2, (workers, roots)
      machine.succeed("mkdir -p /run/cix/closed-roots/cix-run-left-behind.service")
      age_roots()
      first = start("idle")
      machine.fail("test -e /run/cix/closed-roots/cix-run-left-behind.service")
      machine.sleep(2)
      assert set(workers) <= set(units())
      machine.fail("grep -x WORKER-BLIND /tmp/run-*.log")

  with subtest("an app keeps its root when only its systemd-run ends"):
      machine.succeed(env + "cix run scenario-worker:v1 > /tmp/run-three.log 2>&1 < /dev/null & true")
      machine.wait_until_succeeds("grep -x WORKER-UP /tmp/run-three.log", timeout=30)
      third = next(unit for unit in units() if unit not in workers + [first])
      machine.succeed(f"pkill -TERM -f '[s]ystemd-run.*{third}'")
      machine.wait_until_fails("pgrep -f '[s]ystemd-run.*" + third + "'", timeout=30)
      machine.sleep(2)
      assert third in units()
      machine.succeed(f"test -e {show(third, 'RootDirectory')}/etc/hosts && systemctl stop {third}")

  with subtest("the root of an app goes with it"):
      machine.succeed("systemctl stop " + " ".join(workers))
      machine.wait_until_fails("pgrep -f '[s]cenario-worker:v1'", timeout=30)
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
      timer = machine.succeed(env + "cix run --schedule 'Mon *-*-* 12:00:00' scenario-tick:v1").strip().splitlines()[-1]
      service = timer.replace(".timer", ".service")
      for count in [1, 2]:
          machine.succeed(f"systemctl start {service}")
          machine.wait_until_succeeds(f"test $(journalctl --no-pager -o cat -u {service} | grep -cx TICK-SEES) = {count}", timeout=30)
          age_roots()
          machine.succeed("systemctl stop " + start("idle"))
      machine.succeed(f"systemctl stop {timer}")

  with subtest("a user with a dot in the name"):
      machine.succeed("useradd --system --user-group first.last && install -d -o first.last /srv/dotted")
      unit = machine.succeed(env + "cix run --detach --dir /var/lib/dotted=host:/srv/dotted --identity first.last scenario-dotted:v1").strip().splitlines()[-1]
      machine.wait_until_succeeds(f"journalctl --no-pager -o cat -u {unit} | grep -x first.last", timeout=30)

  with subtest("cix exec looks for a program where the service looks"):
      machine.succeed(env + f"cix exec {second} -- ls /proc/self/stat")
      unit = start("bare")
      said = machine.fail(env + f"cix exec {unit} -- ls 2>&1")
      assert "is not on the PATH of the service" in said, said
      said = machine.fail(env + f"cix exec {unit} 2>&1 < /dev/null")
      assert "there is no `sh` on the PATH of the service" in said, said
''
