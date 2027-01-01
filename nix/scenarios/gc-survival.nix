{ pkgs, cix }:

let
  scenario = import ./lib.nix { inherit pkgs cix; };
in
scenario.node ''
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix tag $(nix store add-path ${scenario.api "live"}) scenario-api:track")
  machine.succeed("cp ${scenario.composeFile "gc" "127.0.0.1:18084" "scenario-api:track" null} /tmp/scenario/compose.json")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix up /tmp/scenario/compose.json")
  machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18084/ | grep -Fx live:PONG")
  active = machine.succeed("readlink -f /nix/var/nix/profiles/cix-compose-gc").strip()
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix tag $(nix store add-path ${scenario.api "new"}) scenario-api:track")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix up /tmp/scenario/compose.json")
  current_api = machine.succeed("jq -r .services.api.storePath $(readlink -f /nix/var/nix/profiles/cix-compose-gc)/manifest.json").strip()
  tagged_api = machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix inspect scenario-api:track | jq -r .storePath").strip()
  assert tagged_api != current_api
  machine.succeed("nix-store --query --roots " + current_api + " | grep -F /var/lib/cix-compose/gcroots/gc/")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix index history scenario-api > /tmp/scenario/history-before")
  machine.succeed("nix-collect-garbage")
  machine.succeed("test -e $(readlink -f /nix/var/nix/profiles/cix-compose-gc); test -e " + current_api)
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix ls | grep -Fx scenario-api:track")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix inspect scenario-api:track | grep -F " + tagged_api)
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix index history scenario-api > /tmp/scenario/history-after")
  machine.succeed("test -s /tmp/scenario/history-after")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix down gc")

  with subtest("a service restarts after the cix that made its unit was replaced"):
      machine.succeed("cp -r ${cix} /tmp/old; chmod -R u+w /tmp/old; mv /tmp/old/bin/.cix-wrapped /tmp/old/bin/cix")
      old = machine.succeed("nix store add-path --name cix-old /tmp/old").strip()
      machine.succeed(f"CIX_STATE_DIR=/var/lib/cix-index {old}/bin/cix up --closed-root /tmp/scenario/compose.json")
      machine.succeed(f"grep -rF {old}/bin/cix $(readlink -f /nix/var/nix/profiles/cix-compose-gc)/units")
      # As for a generation of a cix that did not keep them: cix activate adds the roots.
      root = machine.succeed("ls -d /var/lib/cix-compose/gcroots/gc/*/*-cix-old.root").strip()
      machine.succeed(f"rm {root}; CIX_STATE_DIR=/var/lib/cix-index cix activate gc; test -e {root}")
      # A boot does not make again the roots that are there.
      inodes = "stat -c '%n %i' /var/lib/cix-compose/gcroots/gc/*/*.root"
      before = machine.succeed(inodes)
      machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix activate gc")
      assert before == machine.succeed(inodes), before
      machine.succeed("nix-collect-garbage")
      machine.succeed("systemctl restart cix-gc-api.service")
      machine.wait_until_succeeds("curl --max-time 5 --fail --silent http://127.0.0.1:18084/ | grep PONG", timeout=60)
      machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix down gc")
''
