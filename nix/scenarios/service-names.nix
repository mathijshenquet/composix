{ pkgs, cix }:

# The names of services that systemd escapes: each keeps its own directories.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  program = pkgs.writeShellScript "scenario-names" ''
    set -eu
    for directory in /var/lib/data /var/cache/data; do
      ${pkgs.coreutils}/bin/cat "$directory/name" 2>/dev/null || true
      echo "$1" >> "$directory/name"
    done
    echo "count $(${pkgs.coreutils}/bin/wc -l < /var/lib/data/name)"
    exec ${pkgs.coreutils}/bin/sleep infinity
  '';
  item = name: pkgs.runCommand "scenario-name-${name}" { } ''
    mkdir -p "$out"
    cat > "$out/cix-manifest.json" <<'JSON'
    ${builtins.toJSON {
      cixManifest = 0;
      start = [ "${program}" name ];
      dirs = { state = [ "/var/lib/data" ]; cache = [ "/var/cache/data" ]; };
    }}
    JSON
  '';
  service = name: { item = "scenario-name-${name}:v1"; };
  compose = pkgs.writeText "scenario-names.json" (builtins.toJSON {
    cixCompose = 1;
    name = "names";
    children = {
      my-api = service "hyphen";
      my.children.api = service "nested";
      my_api = service "underscore";
    };
  });
in
scenario.node ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  for name, path in [("hyphen", "${item "hyphen"}"), ("nested", "${item "nested"}"), ("underscore", "${item "underscore"}")]:
      machine.succeed(env + f"cix tag $(nix store add-path {path}) scenario-name-{name}:v1")
  machine.succeed("cp ${compose} /tmp/scenario/names.json")
  units = {"hyphen": "'cix-names-my\\x2dapi.service'", "nested": "cix-names-my-api.service", "underscore": "cix-names-my_api.service"}

  def check(count):
      for name, unit in units.items():
          machine.succeed(f"systemctl is-active {unit}")
          machine.wait_until_succeeds(f"journalctl --no-pager -o cat -u {unit} | grep -Fx 'count {count}'", timeout=30)

  with subtest("each service has its own state, and finds it again"):
      machine.succeed(env + "cix up /tmp/scenario/names.json")
      check(1)
      for unit in units.values():
          machine.succeed(f"systemctl restart {unit}")
      check(2)

  with subtest("also in a closed root"):
      machine.succeed(env + "cix up --closed-root /tmp/scenario/names.json")
      check(3)

  with subtest("the state stays after down"):
      machine.succeed(env + "cix down names")
      machine.succeed("test $(cat /var/lib/private/cix-names-*/var/lib/data/name | wc -l) = 9")

  with subtest("state under the name that an older cix used stops the up"):
      machine.succeed("""jq 'del(.children.my)' ${compose} > /tmp/scenario/alone.json""")
      machine.succeed("rm -r /var/lib/private/cix-names-my-api; mv /var/lib/private/cix-names-my+api /var/lib/private/cix-names-my-api")
      output = machine.fail(env + "cix up /tmp/scenario/alone.json 2>&1")
      move = "mv '/var/lib/private/cix-names-my-api' '/var/lib/private/cix-names-my+api'"
      assert move in output, output
      machine.succeed(move)
      machine.succeed(env + "cix up /tmp/scenario/alone.json")
      machine.wait_until_succeeds(f"journalctl --no-pager -o cat -u {units['hyphen']} | grep -Fx 'count 4'", timeout=30)

  with subtest("a composite does not get the unit, the user and the data of another"):
      machine.succeed("""jq '.name = "names-my" | .children = {api: .children.my.children.api}' ${compose} > /tmp/scenario/clash.json""")
      output = machine.fail(env + "cix up /tmp/scenario/clash.json 2>&1")
      assert "which composite names uses" in output, output
      machine.succeed(env + "cix down names --purge --yes; cix prune names --keep 0")

      # A composite that this cix cannot read gives a warning, and does not stop the others.
      machine.succeed("mkdir -p /tmp/odd /var/lib/cix-compose/odd; echo '{}' > /tmp/odd/manifest.json")
      machine.succeed("nix store add-path --name cix-compose-odd-generation /tmp/odd > /var/lib/cix-compose/odd/generations")
      output = machine.succeed(env + "cix up /tmp/scenario/clash.json 2>&1")
      assert "not comparing names with composite odd" in output, output
      machine.wait_until_succeeds("grep -cx nested /var/lib/private/cix-names-my-api/var/lib/data/name | grep -Fx 1", timeout=30)
''
