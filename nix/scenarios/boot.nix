{ pkgs, cix }:

# CIP-115 P1 and P2 on stock NixOS: units live in /run, a real reboot brings back
# what is active, a composite taken down stays down, and a broken one keeps no
# other down.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
in
scenario.nodeWith scenario.moduleConfig ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
  for name, port in [("keep", 18080), ("parked", 18081), ("broken", 18082)]:
      machine.succeed("mkdir -p /tmp/scenario/" + name)
  machine.succeed("cp ${scenario.composeFile "keep" "127.0.0.1:18080" "scenario-api:v1" null} /tmp/scenario/keep/compose.json")
  machine.succeed("cp ${scenario.composeFile "parked" "127.0.0.1:18081" "scenario-api:v1" null} /tmp/scenario/parked/compose.json")
  machine.succeed("cp ${scenario.composeFile "broken" "127.0.0.1:18082" "scenario-api:v1" null} /tmp/scenario/broken/compose.json")
  for name, port in [("keep", 18080), ("parked", 18081), ("broken", 18082)]:
      machine.succeed(env + "cix up /tmp/scenario/" + name + "/compose.json")
      machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:" + str(port) + "/ | grep -Fx v1:PONG")

  # P1: the units are links in /run/systemd/system, nothing is written below /etc.
  machine.succeed("test -L /run/systemd/system/cix-keep-api.service")
  machine.succeed("readlink /run/systemd/system/cix-keep-api.service | grep -F -- \"$(readlink -f /var/lib/cix-compose/keep/active)/units/\"")
  machine.succeed("test -z \"$(find /etc/systemd/system -name 'cix-keep*')\"")
  machine.succeed("test \"$(readlink -f /var/lib/cix-compose/keep/active)\" = \"$(readlink -f /nix/var/nix/profiles/cix-compose-keep)\"")

  machine.succeed(env + "cix down parked")
  machine.succeed("test ! -e /var/lib/cix-compose/parked/active")
  machine.succeed("test -e /nix/var/nix/profiles/cix-compose-parked")
  # A composite whose active generation is not its own: activation refuses it.
  machine.succeed("ln -sfn \"$(readlink -f /var/lib/cix-compose/keep/active)\" /var/lib/cix-compose/broken/active")
  keep_generation = machine.succeed("readlink -f /var/lib/cix-compose/keep/active").strip()

  machine.shutdown()
  machine.start()
  machine.wait_for_unit("multi-user.target")
  machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -Fx v1:PONG")
  machine.succeed("test -f /var/lib/cix-keep-api/var/lib/api/sentinel")
  machine.succeed("test \"$(readlink -f /var/lib/cix-compose/keep/active)\" = " + keep_generation)
  machine.succeed("test -L /run/systemd/system/cix-keep-api.service")
  machine.wait_until_succeeds("test \"$(systemctl show cix-boot.service -p Result --value)\" = exit-code")
  boot_log = machine.succeed("journalctl -b -u cix-boot.service --no-pager")
  print(boot_log)
  assert "activating broken" in boot_log
  assert "belongs to composite \"keep\"" in boot_log
  assert "activated keep from" in boot_log
  assert "parked" not in boot_log

  # A garbage collection right after the reboot takes nothing away that a restart needs.
  machine.succeed("nix-collect-garbage -d")
  machine.succeed("systemctl restart cix-keep-db.service cix-keep-api.service")
  machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -Fx v1:PONG")
  machine.succeed(env + "cix ls | grep -Fx scenario-api:v1")

  # The composite that was taken down stays down.
  machine.fail("curl --max-time 2 --silent http://127.0.0.1:18081/")
  machine.succeed("test -z \"$(find /run/systemd/system -name 'cix-parked*')\"")
  machine.succeed("test -z \"$(systemctl list-units --all --no-legend 'cix-parked*' | awk 'NF { print $1 }')\"")

  # Repairing the broken composite and starting cix-boot again touches nothing that runs.
  machine.succeed(env + "cix up /tmp/scenario/broken/compose.json")
  machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18082/ | grep -Fx v1:PONG")
  api_before = machine.succeed("systemctl show cix-keep-api.service -p ActiveEnterTimestampMonotonic --value").strip()
  machine.succeed("systemctl restart cix-boot.service")
  machine.succeed("test \"$(systemctl show cix-boot.service -p Result --value)\" = success")
  machine.succeed("test $(systemctl show cix-keep-api.service -p ActiveEnterTimestampMonotonic --value) = " + api_before)
  machine.succeed("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -Fx v1:PONG")
''
