{ pkgs, cix }:

# CIP-115 P4, P8 and P9: a failed `cix up` returns to what ran, a retry and a
# rollback work after it, a first `up` that fails leaves nothing, a killed `up`
# is repaired by the next one, prune keeps the active generation, and two `up`
# runs at once take turns.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  composeFiles = {
    v1 = scenario.composeFile "failedup" "127.0.0.1:18080" "scenario-api:v1" null;
    broken = scenario.composeFile "failedup" "127.0.0.1:18080" "scenario-api:broken" null;
    v2 = scenario.composeFile "failedup" "127.0.0.1:18080" "scenario-api:v2" null;
    slow = scenario.composeFile "failedup" "127.0.0.1:18080" "scenario-api:slow" null;
    fresh = scenario.composeFile "fresh" "127.0.0.1:18081" "scenario-api:broken" null;
    alpha = scenario.composeFile "alpha" "127.0.0.1:18082" "scenario-api:v1" null;
    beta = scenario.composeFile "beta" "127.0.0.1:18083" "scenario-api:v1" null;
  };
  copies = pkgs.lib.concatStringsSep "\n" (pkgs.lib.mapAttrsToList (name: file: ''
    machine.succeed("mkdir -p /tmp/scenario/${name} && cp ${file} /tmp/scenario/${name}/compose.json")
  '') composeFiles);
in
scenario.node ''
  import time
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v2"}) scenario-api:v2")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.crashingApi}) scenario-api:broken")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.slowApi}) scenario-api:slow")
  ${copies}

  def up(name):
      return machine.execute(env + "cix up /tmp/scenario/" + name + "/compose.json 2>&1")

  def serves(port, body):
      machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:" + str(port) + "/ | grep -Fx " + body)

  def consistent(name):
      active = machine.succeed("readlink -f /var/lib/cix-compose/" + name + "/active").strip()
      machine.succeed("test \"$(readlink -f /nix/var/nix/profiles/cix-compose-" + name + ")\" = " + active)
      machine.succeed("test ! -e /run/cix-compose/" + name + ".json")
      machine.succeed("for link in /run/systemd/system/cix-" + name + "[-.]*; do readlink \"$link\" | grep -qF " + active + "/units/; done")
      return active

  def start_killed_up():
      machine.succeed("(" + env + "cix up /tmp/scenario/slow/compose.json > /tmp/slow.log 2>&1 &)")
      machine.wait_until_succeeds("test \"$(systemctl show cix-failedup-api.service -p SubState --value)\" = start-post", timeout=60)
      machine.succeed("pkill -9 -f '[u]p /tmp/scenario/slow/compose.json'")
      machine.succeed("test -e /run/cix-compose/failedup.json")
      machine.succeed("readlink /run/systemd/system/cix-failedup-api.service | grep -F cix-compose-failedup-generation")
      print("jobs left by the killed up :: " + machine.succeed("systemctl list-jobs --no-legend --plain").strip().replace("\n", " | "))
      return time.monotonic()

  status, output = up("v1")
  print(output)
  assert status == 0
  serves(18080, "v1:PONG")
  generation_one = consistent("failedup")
  machine.succeed("test -z \"$(find /etc/systemd/system -name 'cix-failedup*')\"")

  # A failed up returns to the units that ran before; profile and active stay.
  status, output = up("broken")
  print(output)
  assert status != 0
  assert "returned to the units that ran before" in output
  assert "cix-failedup-api.service" in output
  serves(18080, "v1:PONG")
  assert consistent("failedup") == generation_one
  diff = machine.succeed(env + "cix compose diff /tmp/scenario/broken/compose.json")
  assert "unit changed: cix-failedup-api.service" in diff

  # The retry works, and diff compares with what is active.
  status, output = up("v2")
  print(output)
  assert status == 0
  serves(18080, "v2:PONG")
  generation_two = consistent("failedup")
  assert generation_two != generation_one
  machine.succeed(env + "cix compose diff /tmp/scenario/v2/compose.json | grep -Fx 'no changes'")

  # And so does the rollback.
  machine.succeed(env + "cix rollback failedup")
  serves(18080, "v1:PONG")
  assert consistent("failedup") == generation_one

  # A first up that fails leaves nothing behind.
  status, output = up("fresh")
  print(output)
  assert status != 0
  assert "removed what it had linked" in output
  machine.succeed("test -z \"$(find /run/systemd/system -name 'cix-fresh*')\"")
  machine.succeed("test -z \"$(systemctl list-units --all --no-legend 'cix-fresh*' | awk 'NF { print $1 }')\"")
  machine.succeed("test ! -e /nix/var/nix/profiles/cix-compose-fresh")
  machine.succeed("test ! -e /var/lib/cix-compose/fresh")
  machine.succeed("test ! -e /var/lib/cix-compose/gcroots/fresh")
  machine.succeed("test ! -e /run/cix-fresh-edge-database")
  machine.fail("curl --max-time 2 --silent http://127.0.0.1:18081/")

  # Killed halfway, the next up repairs it, without waiting for the jobs the killed one left.
  killed = start_killed_up()
  status, output = up("v2")
  print(output)
  print("repair took " + str(round(time.monotonic() - killed)) + " s")
  assert status == 0
  assert time.monotonic() - killed < 60
  assert "did not finish" in output
  serves(18080, "v2:PONG")
  assert consistent("failedup") == generation_two

  # Killed halfway, a rollback repairs it too, and goes to the version before the active one.
  killed = start_killed_up()
  machine.succeed(env + "cix rollback failedup")
  assert time.monotonic() - killed < 60
  serves(18080, "v1:PONG")
  assert consistent("failedup") == generation_one

  # A kill between the move of the profile and the move of active: active is what counts.
  print(machine.succeed("ls -l /nix/var/nix/profiles/ | grep cix-compose-failedup"))
  number = machine.succeed("for link in /nix/var/nix/profiles/cix-compose-failedup-*-link; do test \"$(readlink -f $link)\" = " + generation_two + " && echo $link; done | sed 's/.*-\\([0-9]*\\)-link$/\\1/' | sort -n | tail -1").strip()
  machine.succeed("nix-env -p /nix/var/nix/profiles/cix-compose-failedup --switch-generation " + number)
  machine.succeed("test \"$(readlink -f /nix/var/nix/profiles/cix-compose-failedup)\" = " + generation_two)
  machine.succeed(env + "cix compose diff /tmp/scenario/v1/compose.json | grep -Fx 'no changes'")
  status, output = machine.execute(env + "cix rollback failedup 2>&1")
  print(output)
  assert status != 0 and "has no generation before" in output
  status, output = up("v1")
  assert status == 0, output
  repaired = consistent("failedup")
  assert repaired == generation_one

  # Prune never drops the active generation, and the GC keeps it.
  machine.succeed(env + "cix prune failedup --keep 1")
  machine.succeed("test -d /var/lib/cix-compose/gcroots/failedup/$(basename " + repaired + ")")
  machine.succeed("test $(ls /var/lib/cix-compose/gcroots/failedup | wc -l) = 1")
  machine.succeed("nix-store --gc > /dev/null")
  machine.succeed("test -e " + repaired)
  machine.succeed("systemctl restart cix-failedup-api.service")
  machine.succeed("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -E '^v[12]:PONG$'")

  # Three up runs at once: two of one composite take turns, and all succeed.
  runs = [("alpha", "alpha-1"), ("alpha", "alpha-2"), ("beta", "beta")]
  for name, run in runs:
      machine.succeed("(" + env + "cix up /tmp/scenario/" + name + "/compose.json > /tmp/" + run + ".log 2>&1; echo $? > /tmp/" + run + ".rc) > /dev/null 2>&1 &")
  machine.wait_until_succeeds("test -e /tmp/alpha-1.rc && test -e /tmp/alpha-2.rc && test -e /tmp/beta.rc", timeout=180)
  print(machine.succeed("tail -n 3 /tmp/alpha-1.log /tmp/alpha-2.log /tmp/beta.log"))
  machine.succeed("test $(cat /tmp/alpha-1.rc) = 0 && test $(cat /tmp/alpha-2.rc) = 0 && test $(cat /tmp/beta.rc) = 0")
  machine.succeed("grep -F 'waiting for another cix operation on alpha' /tmp/alpha-1.log /tmp/alpha-2.log")
  serves(18082, "v1:PONG")
  serves(18083, "v1:PONG")

  machine.succeed(env + "cix down failedup")
  machine.succeed("test ! -e /var/lib/cix-compose/failedup/active")
  machine.succeed("test -z \"$(find /run/systemd/system -name 'cix-failedup*')\"")
''
