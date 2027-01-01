# Does a generation of a cix from before the closed root still activate, restart, roll back and go down, and does a service
# keep its user and files when this cix updates it? Not a flake check: it builds that older cix too (CIP-84, phase 2).
# nix build --impure --no-link -L -f .dev/probes/open-root-upgrade.nix
let
  flake = builtins.getFlake "git+file://${toString ../..}";
  older = builtins.getFlake "github:mathijshenquet/composix/5245e382e4db8a15bd89a097f5a78dc9e7efa7fc";
  pkgs = flake.inputs.nixpkgs.legacyPackages.x86_64-linux;
  cix = flake.packages.x86_64-linux.cix;
  oldCix = older.packages.x86_64-linux.cix;
  scenario = import "${flake}/nix/scenarios/lib.nix" { inherit pkgs cix; };
  python = pkgs.python3;
  keeper = pkgs.runCommand "scenario-keeper" { } ''
    mkdir -p "$out/opt/keeper"
    cat > "$out/opt/keeper/keeper.py" <<'PY'
    import os, pwd, time
    path = "/var/lib/keeper/runs"
    with open(path, "a") as runs:
        runs.write("run\n")
    count = len(open(path).read().split())
    try:
        user = pwd.getpwuid(os.getuid()).pw_name
    except KeyError:
        user = "?"
    root = "open" if os.path.exists("/home") else "closed"
    print(f"keeper {os.environ['MESSAGE']} uid={os.getuid()} user={user} count={count} root={root}", flush=True)
    time.sleep(10**6)
    PY
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","opt/keeper/keeper.py"],"mounts":["/opt/keeper"],"env":{"MESSAGE":{"default":"none"}},"dirs":{"state":["/var/lib/keeper"]}}
    EOF
  '';
  low = pkgs.runCommand "scenario-low" { } ''
    mkdir -p "$out"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","-m","http.server","80","--directory","/"],"ports":{"http":{"value":80,"protocol":"tcp"}}}
    EOF
  '';
  compose = message: pkgs.writeText "oldgen-${message}.json" (builtins.toJSON {
    cixCompose = 1;
    name = "oldgen";
    children = {
      keeper = { item = "scenario-keeper:v1"; env.MESSAGE = message; };
      low = { item = "scenario-low:v1"; };
    };
  });
in
scenario.nodeWith { imports = [ scenario.moduleConfig ]; } ''
  import re
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  old = "${oldCix}/bin/cix"
  machine.succeed(env + old + " tag $(nix store add-path ${keeper}) scenario-keeper:v1")
  machine.succeed(env + old + " tag $(nix store add-path ${low}) scenario-low:v1")
  machine.succeed("cp ${compose "v1"} /tmp/scenario/v1.json; cp ${compose "v2"} /tmp/scenario/v2.json")

  def last(count, message, root):
      line = f"keeper {message} "
      machine.wait_until_succeeds(f"journalctl --no-pager -o cat -u cix-oldgen-keeper.service | grep '^keeper' | tail -1 | grep -F 'count={count} root={root}'", timeout=60)
      text = machine.succeed("journalctl --no-pager -o cat -u cix-oldgen-keeper.service | grep '^keeper' | tail -1").strip()
      print("LINE " + text)
      assert text.startswith(line), text
      machine.wait_until_succeeds("curl -fsS -o /dev/null -w '%{http_code}' http://127.0.0.1:80/ | grep -E '^(200|404)$'", timeout=30)
      return dict(re.findall(r"(\w+)=(\S+)", text))

  def has_root(unit):
      return machine.succeed(f"systemctl show -P RootDirectory {unit}").strip() != ""

  with subtest("the older cix brings up its generation"):
      machine.succeed(env + old + " up /tmp/scenario/v1.json")
      first = last(1, "v1", "open")
      assert not has_root("cix-oldgen-keeper.service")

  with subtest("this cix updates it: the user and the files stay"):
      machine.succeed(env + "cix up /tmp/scenario/v2.json")
      second = last(2, "v2", "closed")
      assert (second["uid"], second["user"]) == (first["uid"], first["user"]), (first, second)
      assert has_root("cix-oldgen-keeper.service") and has_root("cix-oldgen-low.service")

  with subtest("a rollback to the older generation"):
      machine.succeed(env + "cix rollback oldgen")
      third = last(3, "v1", "open")
      assert third["uid"] == first["uid"], third
      assert not has_root("cix-oldgen-keeper.service")

  with subtest("a restart of the older generation"):
      machine.succeed("systemctl restart cix-oldgen-keeper.service")
      last(4, "v1", "open")

  with subtest("a reboot with the older generation active"):
      machine.shutdown()
      machine.start()
      machine.wait_for_unit("multi-user.target")
      last(5, "v1", "open")

  with subtest("down from the older generation, then up and down again"):
      machine.succeed(env + "cix down oldgen")
      machine.fail("systemctl is-active cix-oldgen-keeper.service")
      machine.succeed(env + "cix up /tmp/scenario/v2.json")
      last(6, "v2", "closed")
      machine.succeed(env + "cix down oldgen")
      machine.fail("systemctl is-active cix-oldgen-keeper.service cix-oldgen-low.service")
      left = machine.succeed("ls /run/cix/closed-roots 2>/dev/null | grep oldgen || true").strip()
      assert left == "", left
  print("OLD-GENERATION-PROBE-DONE")
''
