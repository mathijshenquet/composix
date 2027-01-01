{ pkgs, cix }:

# CIP-115 §3.7: a NixOS switch beside a running composite, first with mutable
# users and then to a configuration with `users.mutableUsers = false`, where the
# groups cix created with systemd-sysusers are not part of the declared users.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
in
scenario.nodeWith {
  imports = [ scenario.moduleConfig ];
  specialisation.touched.configuration.environment.etc."cix-switch-marker".text = "touched\n";
  specialisation.immutable.configuration = {
    environment.etc."cix-switch-marker".text = "immutable\n";
    users.mutableUsers = false;
  };
} ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  base = machine.succeed("readlink -f /run/current-system").strip()
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
  machine.succeed("mkdir -p /tmp/scenario/switch && cp ${scenario.composeFile "switch" "127.0.0.1:18080" "scenario-api:v1" null} /tmp/scenario/switch/compose.json")
  machine.succeed("mkdir -p /tmp/scenario/later && cp ${scenario.composeFile "later" "127.0.0.1:18081" "scenario-api:v1" null} /tmp/scenario/later/compose.json")
  machine.succeed(env + "cix up /tmp/scenario/switch/compose.json")
  machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -Fx v1:PONG")
  groups = machine.succeed("awk '$1 == \"g\" { print $2 }' /var/lib/cix-compose/switch/active/sysusers.d/cix-switch.conf").split()
  print("REPORT sysusers groups: " + " ".join(groups))
  assert groups

  def since():
      return machine.succeed("systemctl show -p ActiveEnterTimestampMonotonic --value cix-switch-api.service cix-switch-db.service").split()

  def report(label):
      present = [group for group in groups if machine.execute("getent group " + group)[0] == 0]
      print("REPORT " + label + ": groups present " + str(present) + " of " + str(groups))
      print("REPORT " + label + ": " + machine.execute("systemctl is-active cix-switch.target cix-switch-api.service cix-switch-db.service 2>&1")[1].replace("\n", " "))
      return present

  started = since()
  machine.succeed(base + "/specialisation/touched/bin/switch-to-configuration test")
  machine.succeed("grep -Fx touched /etc/cix-switch-marker")
  report("after a switch with mutable users")
  assert since() == started
  machine.succeed("test -L /run/systemd/system/cix-switch-api.service")
  machine.succeed("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -Fx v1:PONG")

  status, output = machine.execute(base + "/specialisation/immutable/bin/switch-to-configuration test 2>&1")
  print("REPORT switch to mutableUsers = false: exit " + str(status))
  machine.succeed("grep -Fx immutable /etc/cix-switch-marker")
  present = report("after the switch to mutableUsers = false")
  assert since() == started
  machine.succeed("curl --max-time 5 --fail --silent http://127.0.0.1:18080/ | grep -Fx v1:PONG")

  # FRONTIER (CIP-115 §3.7, mutableUsers = false): the switch drops the groups
  # that systemd-sysusers created from /etc/group but leaves them in /etc/gshadow.
  # What runs keeps running; a restart fails at step GROUP, and cix cannot create
  # the groups again, because systemd-sysusers refuses the stale gshadow entry.
  # Until cix keeps its groups in /run/userdb, cix up and activate refuse with
  # what they found, and an up on such a host warns.
  assert present == []
  status, output = machine.execute("systemctl restart cix-switch-api.service cix-switch-db.service 2>&1")
  print("REPORT restart without the groups: exit " + str(status) + " :: " + output.strip())
  assert status != 0
  report("after restarting the services")
  journal = machine.succeed("journalctl -u cix-switch-api.service -n 5 --no-pager")
  print("REPORT api journal :: " + journal.replace("\n", " | "))
  assert "Failed at step GROUP" in journal
  for group in groups:
      machine.succeed("grep -q '^" + group + ":' /etc/gshadow")
  status, output = machine.execute("systemctl restart cix-boot.service 2>&1")
  boot_log = machine.succeed("journalctl -u cix-boot.service -n 30 --no-pager")
  print("REPORT cix-boot.service again: exit " + str(status) + " :: " + boot_log.replace("\n", " | "))
  assert status != 0 and "missing from this host and could not be created" in boot_log
  report("after cix-boot.service ran again")
  status, output = machine.execute(env + "cix up /tmp/scenario/switch/compose.json 2>&1")
  print("REPORT up without the groups: exit " + str(status) + " :: " + output.strip().replace("\n", " | "))
  assert status != 0 and "missing from this host and could not be created" in output
  output = machine.succeed(env + "cix up /tmp/scenario/later/compose.json 2>&1")
  print("REPORT up of another composite :: " + output.strip().replace("\n", " | "))
  assert "users.mutableUsers = false: the next NixOS switch removes the groups" in output
''
