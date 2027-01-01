# What happens after a `cix up` that fails halfway? Prints PROBE lines, asserts nothing (cips/accepted/0115-host-lifecycle.md, P4).
# nix build --impure --no-link -L -f .dev/probes/failed-activation.nix    (about 1 min, needs KVM)
let
  flake = builtins.getFlake "git+file://${toString ../..}";
  pkgs = flake.inputs.nixpkgs.legacyPackages.x86_64-linux;
  cix = flake.packages.x86_64-linux.cix;
  scenario = import "${flake}/nix/scenarios/lib.nix" { inherit pkgs cix; };
in
scenario.node ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  def run(label, command):
      status, output = machine.execute(env + command + " 2>&1")
      print("PROBE " + label + " exit=" + str(status) + " :: " + output.strip().replace("\n", " | "))
  def body(label):
      status, output = machine.execute("curl --max-time 5 --silent http://127.0.0.1:18080/")
      print("PROBE " + label + " serves :: " + output.strip())
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:track")
  machine.succeed("cp ${scenario.composeFile "probe" "127.0.0.1:18080" "scenario-api:track" "v1"} /tmp/scenario/compose.json")
  run("1-up-v1", "cix up /tmp/scenario/compose.json")
  machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18080/")
  body("1")
  machine.succeed("sed -i 's/\"MESSAGE\": \"v1\"/\"MESSAGE\": \"v2\"/' /tmp/scenario/compose.json")
  machine.succeed("mount -o remount,bind,ro /etc/systemd/system")
  run("2-up-v2-readonly", "cix up /tmp/scenario/compose.json")
  machine.succeed("mount -o remount,bind,rw /etc/systemd/system")
  body("2")
  run("3-up-v2-retry", "cix up /tmp/scenario/compose.json")
  body("3")
  run("4-diff", "cix compose diff /tmp/scenario/compose.json")
  run("5-rollback", "cix rollback probe")
  body("5")
  run("6-down", "cix down probe")
  print("PROBE enabled-at-boot :: " + machine.execute("systemctl list-dependencies multi-user.target | grep -c cix-")[1].strip())
''
