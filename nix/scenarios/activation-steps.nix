{ pkgs, cix }:

# CIP-115 §3.2: whatever step of an activation is killed or fails, the next
# undisturbed `up` leaves the host at `active`. A `systemctl` in front of the
# real one counts the calls that change the host, and kills cix right after
# call n, or fails call n. Each lane tries every n of one kind of run:
# - up-kill, up-fail: an `up` from v1 to v2;
# - repair-kill, repair-fail: the `up` v1 that repairs an `up` v2 killed at its
#   last call;
# - broken-kill, broken-fail: an `up` whose new service crashes, so that the
#   steps of the repair in the same run are tried too.
# The composite has a unit that changes (api), one that never changes and must
# never restart (db), one that v2 removes (old), one that v2 adds and that is
# slow to start (new), and one that the operator stopped (parked).
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  # Serves after 3 s; its readiness probe passes then. The declared port lets
  # the probe reach loopback.
  slow = pkgs.runCommand "scenario-api-slow-start" { } ''
    mkdir -p "$out"
    cp -r ${scenario.api "new"}/opt "$out/opt"
    chmod -R u+w "$out/opt"
    sed -i '1i import time; time.sleep(3)' "$out/opt/scenario/api.py"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/scenario/api.py"],"mounts":["/opt/scenario"],"env":{"MESSAGE":{"default":"new"}},"ports":{"aux":{"value":29003,"protocol":"tcp"}},"listeners":{"http":{"type":"stream"}},"dirs":{"state":["/var/lib/api"],"run":["/run/api"]},"readiness":{"type":"http","target":"http://127.0.0.1:19003/","timeout":"60s"}}
    EOF
  '';
  compose = file: children: pkgs.writeText "steps-${file}.json" (builtins.toJSON {
    cixCompose = 1;
    name = "s";
    children = { db.item = "scenario-db:v1"; } // children;
    edges.database = {
      producer = { child = "db"; path = "/run/db"; };
      consumers = pkgs.lib.mapAttrs (_: _: { }) children;
    };
  });
  child = item: port: { inherit item; bind.http = "127.0.0.1:${port}"; };
  parked = child "scenario-api:v1" "19004";
  files = {
    v1 = compose "v1" { api = child "scenario-api:v1" "19001"; old = child "scenario-api:v1" "19002"; inherit parked; };
    v2 = compose "v2" { api = child "scenario-api:v2" "19001"; new = child "slow:v1" "19003"; inherit parked; };
    broken = compose "broken" { api = child "scenario-api:v2" "19001"; new = child "slow:v1" "19003"; crash = child "scenario-api:broken" "19005"; inherit parked; };
  };
  fake = pkgs.writeShellScriptBin "systemctl" ''
    real=/run/current-system/sw/bin/systemctl
    case "$1" in
      daemon-reload|start|restart|stop|reset-failed|cancel)
        n=$(( $(cat /tmp/steps-n 2>/dev/null || echo 0) + 1 )); echo $n > /tmp/steps-n
        if [ "$n" = "$NTH" ]; then
          if [ "$ACT" = kill ]; then "$real" "$@"; kill -9 $PPID; exit 0; fi
          if [ "$ACT" = fail ]; then echo "injected failure at call $n" >&2; exit 1; fi
        fi
        ;;
    esac
    exec "$real" "$@"
  '';
  check = pkgs.writeText "steps-check.py" ''
    import json, os, re, subprocess, sys

    name, db_pid, stopped = sys.argv[1], sys.argv[2], set(sys.argv[3].split(","))

    def systemctl(*arguments):
        return subprocess.run(["systemctl", *arguments], capture_output=True, text=True).stdout

    problems = []
    active = os.path.realpath(f"/var/lib/cix-compose/{name}/active")
    if os.path.exists(f"/run/cix-compose/{name}.json"):
        problems.append("the journal is left")
    units = json.load(open(f"{active}/manifest.json"))["units"]
    linked = set()
    for file in os.listdir("/run/systemd/system"):
        if file.startswith(f"cix-{name}-") or file.startswith(f"cix-{name}."):
            linked.add(file)
            target = os.readlink(f"/run/systemd/system/{file}")
            if not target.startswith(f"{active}/units/"):
                problems.append(f"{file} links {target}")
    if linked != set(units):
        problems.append(f"linked and active differ in {sorted(linked ^ set(units))}")
    for line in systemctl("list-units", "--all", "--plain", "--no-legend", f"cix-{name}-*").splitlines():
        words = line.replace("●", " ").split()
        if len(words) >= 3 and words[2] != "inactive" and words[0] not in units:
            problems.append(f"{words[0]} is {words[2]} but not part of active")
    for unit, entry in units.items():
        if entry["kind"] in ("slice", "target") or entry.get("scheduled"):
            continue
        properties = dict(line.split("=", 1) for line in systemctl("show", "-p", "ActiveState,MainPID,NeedDaemonReload", unit).splitlines() if "=" in line)
        expected = "inactive" if unit in stopped else "active"
        if properties.get("ActiveState") != expected:
            problems.append(f"{unit} is {properties.get('ActiveState')}, expected {expected}")
        if properties.get("NeedDaemonReload") == "yes":
            problems.append(f"{unit} needs a daemon reload")
        message = re.search(r"MESSAGE=([\w.-]+)", open(f"{active}/units/{unit}").read())
        if entry["kind"] == "service" and expected == "active" and message:
            environment = open(f"/proc/{properties['MainPID']}/environ", "rb").read().decode(errors="replace").split("\0")
            if f"MESSAGE={message.group(1)}" not in environment:
                running = [value for value in environment if value.startswith("MESSAGE=")]
                problems.append(f"{unit} runs {running}, active has MESSAGE={message.group(1)}")
    if systemctl("show", "-p", "MainPID", "--value", f"cix-{name}-db.service").strip() != db_pid:
        problems.append("db restarted")
    print("; ".join(problems) or "ok")
    sys.exit(1 if problems else 0)
  '';
  setup = ''
    env = "CIX_STATE_DIR=/var/lib/cix-index "
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v2"}) scenario-api:v2")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.crashingApi}) scenario-api:broken")
    machine.succeed(env + "cix tag $(nix store add-path ${slow}) slow:v1")
    ${pkgs.lib.concatStringsSep "\n" (pkgs.lib.mapAttrsToList (name: file: ''
      machine.succeed("mkdir -p /tmp/s/${name} && cp ${file} /tmp/s/${name}/compose.json")
    '') files)}
    stopped = "cix-s-parked.service,cix-s-parked-http.socket"

    def cix(arguments, act="none", nth=0):
        status, output = machine.execute("echo 0 > /tmp/steps-n; ( PATH=${fake}/bin:$PATH ACT=" + act + " NTH=" + str(nth) + " " + env + "cix " + arguments + " ) 2>&1", timeout=300)
        return status, output.strip()

    def up(version, act="none", nth=0):
        return cix("up /tmp/s/" + version + "/compose.json", act, nth)

    def calls(version):
        up(version, "count")
        return int(machine.succeed("cat /tmp/steps-n"))

    def settled(label, version):
        status, output = up(version)
        assert status == 0, label + ": the undisturbed up " + version + " failed: " + output
        return machine.execute("${pkgs.python3}/bin/python3 ${check} s " + db + " " + stopped)

    assert up("v1")[0] == 0
    machine.succeed("systemctl stop cix-s-parked.service cix-s-parked-http.socket")
    db = machine.succeed("systemctl show -p MainPID --value cix-s-db.service").strip()

    v2_calls = calls("v2")

    def kill_up_v2():
        up("v2", "kill", v2_calls)

    def lane(label, version, act, prepare=lambda: None):
        assert up("v1")[0] == 0
        prepare()
        total = calls(version)
        print("LANE " + label + ": " + str(total) + " calls")
        failed = []
        for n in range(1, total + 1):
            assert up("v1")[0] == 0, label + " " + str(n) + ": reset"
            prepare()
            up(version, act, n)
            final = "v2" if n % 2 else "v1"
            status, output = settled(label + " " + str(n), final)
            print("STEP " + label + " " + str(n) + " then up " + final + ": " + output)
            if status != 0:
                failed.append(n)
        assert not failed, label + ": wrong host after calls " + str(failed)
  '';
  lanes = {
    up-kill = ''lane("up-kill", "v2", "kill")'';
    up-fail = ''lane("up-fail", "v2", "fail")'';
    repair-kill = ''lane("repair-kill", "v1", "kill", kill_up_v2)'';
    repair-fail = ''lane("repair-fail", "v1", "fail", kill_up_v2)'';
    broken-kill = ''lane("broken-kill", "broken", "kill")'';
    broken-fail = ''lane("broken-fail", "broken", "fail")'';
  };
in
pkgs.lib.mapAttrs (_: lane: scenario.node (setup + lane + "\n")) lanes
