{ pkgs, cix }:

# CIP-115 §3.2: whatever step of an activation is killed or fails, the next
# undisturbed `up` leaves the host at `active`. A `systemctl` in front of the
# real one counts the calls that change the host, and kills cix right after
# call n, or fails call n. Each lane tries every n of one kind of run:
# - up-kill, up-fail: an `up` from v1 to v2;
# - repair-kill, repair-fail: the `up` v1 that repairs an `up` v2 killed at its
#   last call;
# - broken-kill, broken-fail: an `up` whose new service crashes, so that the
#   steps of the repair in the same run are tried too;
# - down, boot: `cix down`, and `cix activate` after a boot, each followed by
#   an up of v1 and by one of v2;
# - handover-kill, handover-fail: an `up` from v1 to v2 in which `lease` hands
#   over from one instance to the other (CIP-116).
# After a run that failed and returned to active, parked is still stopped;
# after the undisturbed up, every unit of active runs.
# The composite has a unit that changes (api), one that never changes and must
# never restart (db), one that v2 removes (old), one that v2 adds and that is
# slow to start (new), and one that the operator stopped (parked). In the
# handover lanes only the record's target of `lease` runs, the active generation.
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
  lease = version: { item = "scenario-lease:v1"; env.VERSION = version; handover = { }; };
  files = {
    v1 = compose "v1" { api = child "scenario-api:v1" "19001"; old = child "scenario-api:v1" "19002"; inherit parked; };
    v2 = compose "v2" { api = child "scenario-api:v2" "19001"; new = child "slow:v1" "19003"; inherit parked; };
    handover-v1 = compose "handover-v1" { api = child "scenario-api:v1" "19001"; old = child "scenario-api:v1" "19002"; lease = lease "v1"; inherit parked; };
    handover-v2 = compose "handover-v2" { api = child "scenario-api:v2" "19001"; new = child "slow:v1" "19003"; lease = lease "v2"; inherit parked; };
    broken = compose "broken" { api = child "scenario-api:v2" "19001"; new = child "slow:v1" "19003"; crash = child "scenario-api:broken" "19005"; inherit parked; };
  };
  fake = scenario.disturbingSystemctl;
  check = pkgs.writeText "steps-check.py" ''
    import json, os, re, subprocess, sys

    name, db_pid = sys.argv[1], sys.argv[2]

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
            # An instance links the generation that its record names for it.
            home = active
            if units.get(file, {}).get("kind") == "instance":
                place = json.load(open(f"/var/lib/cix-compose/{name}/instances/{units[file]['service']}.json"))["main"]
                home = place["generation"].get(file.rsplit("@", 1)[1].removesuffix(".service"), active)
            if not target.startswith(f"{home}/units/"):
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
        if entry["kind"] == "instance":
            place = json.load(open(f"/var/lib/cix-compose/{name}/instances/{entry['service']}.json"))["main"]
            if place.get("candidate") or place["generation"][place["target"]] != active:
                problems.append(f"{entry['service']} has the record {place}")
            state = systemctl("show", "-p", "ActiveState", "--value", unit).strip()
            expected = "active" if unit.endswith(f"@{place['target']}.service") else "inactive"
            if state != expected:
                problems.append(f"{unit} is {state}, expected {expected}")
            continue
        properties = dict(line.split("=", 1) for line in systemctl("show", "-p", "ActiveState,MainPID,NeedDaemonReload", unit).splitlines() if "=" in line)
        expected = "active"
        if properties.get("ActiveState") != expected:
            problems.append(f"{unit} is {properties.get('ActiveState')}, expected {expected}")
        if properties.get("NeedDaemonReload") == "yes":
            problems.append(f"{unit} needs a daemon reload")
        message = re.search(r"MESSAGE=([\w.-]+)", open(f"{active}/units/{unit}").read())
        if entry["kind"] == "service" and properties.get("ActiveState") == "active" and message:
            environment = open(f"/proc/{properties['MainPID']}/environ", "rb").read().decode(errors="replace").split("\0")
            if f"MESSAGE={message.group(1)}" not in environment:
                running = [value for value in environment if value.startswith("MESSAGE=")]
                problems.append(f"{unit} runs {running}, active has MESSAGE={message.group(1)}")
    if db_pid != "-" and systemctl("show", "-p", "MainPID", "--value", f"cix-{name}-db.service").strip() != db_pid:
        problems.append("db restarted")
    print("; ".join(problems) or "ok")
    sys.exit(1 if problems else 0)
  '';
  setup = ''
    import json
    import time
    env = "CIX_STATE_DIR=/var/lib/cix-index "
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v2"}) scenario-api:v2")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.crashingApi}) scenario-api:broken")
    machine.succeed(env + "cix tag $(nix store add-path ${slow}) slow:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.lease}) scenario-lease:v1")
    ${pkgs.lib.concatStringsSep "\n" (pkgs.lib.mapAttrsToList (name: file: ''
      machine.succeed("mkdir -p /tmp/s/${name} && cp ${file} /tmp/s/${name}/compose.json")
    '') files)}
    parked = "cix-s-parked.service cix-s-parked-http.socket"

    def cix(arguments, act="none", nth=0):
        status, output = machine.execute("echo 0 > /tmp/steps-n; ( PATH=${fake}/bin:$PATH ACT=" + act + " NTH=" + str(nth) + " " + env + "cix " + arguments + " ) 2>&1", timeout=300)
        return status, output.strip()

    def up(version, act="none", nth=0):
        return cix("up /tmp/s/" + version + "/compose.json", act, nth)

    def calls(command):
        cix(command, "count")
        return int(machine.succeed("cat /tmp/steps-n"))

    def reset(base="v1"):
        # v1 with parked stopped by the operator.
        assert up(base)[0] == 0
        machine.succeed("systemctl stop " + parked)

    assert up("v1")[0] == 0
    db = machine.succeed("systemctl show -p MainPID --value cix-s-db.service").strip()
    reset()
    v2_calls = calls("up /tmp/s/v2/compose.json")

    def kill_up_v2():
        up("v2", "kill", v2_calls)

    def warm():
        # Every candidate of lease warms up at once. db may restart here, once.
        global db
        assert up("handover-v1")[0] == 0
        db = machine.succeed("systemctl show -p MainPID --value cix-s-db.service").strip()
        machine.succeed("touch /var/lib/cix-s-lease/var/lib/lease/warm-v1 /var/lib/cix-s-lease/var/lib/lease/warm-v2")

    def until_no_candidate_warms():
        # An up while a candidate warms up is refused (CIP-116): it says READY, or it stops.
        record = "/var/lib/cix-compose/s/instances/lease.json"
        for _ in range(120):
            status, text = machine.execute(f"cat {record}")
            candidate = json.loads(text)["main"].get("candidate") if status == 0 else None
            if candidate is None or machine.succeed(f"systemctl show -P ActiveState cix-s-lease@{candidate}.service").strip() in ("inactive", "failed"):
                return
            time.sleep(0.5)
        raise AssertionError(f"the candidate {candidate} of lease neither said READY nor stopped")

    def like_a_boot():
        machine.succeed("systemctl stop cix-s.target && rm /run/systemd/system/cix-s[-.]* && systemctl daemon-reload")

    # A run that fails and returns to active leaves parked stopped; the next
    # up that succeeds starts every unit, parked too. `same_db` says whether db
    # must keep running all the while.
    def lane(label, command, act, prepare=lambda: None, finals=None, same_db=True, base="v1"):
        reset(base)
        prepare()
        total = calls(command)
        print("LANE " + label + ": " + str(total) + " calls")
        failed = []
        for n in range(1, total + 1):
            for final in finals or [base.replace("v1", "v2") if n % 2 else base]:
                reset(base)
                prepare()
                status, output = cix(command, act, n)
                if status != 0 and "returned to the active generation" in output:
                    if machine.execute("systemctl is-active --quiet " + parked.replace(" ", " || systemctl is-active --quiet "))[0] == 0:
                        print("STEP " + label + " " + str(n) + ": parked runs after a failed run")
                        failed.append(n)
                until_no_candidate_warms()
                status, output = up(final)
                assert status == 0, label + " " + str(n) + ": the undisturbed up " + final + " failed: " + output
                status, output = machine.execute("${pkgs.python3}/bin/python3 ${check} s " + (db if same_db else "-"))
                print("STEP " + label + " " + str(n) + " then up " + final + ": " + output.strip())
                if status != 0:
                    failed.append(n)
        assert not failed, label + ": wrong host after calls " + str(sorted(set(failed)))
  '';
  both = ''finals=["v1", "v2"], same_db=False'';
  lanes = {
    up-kill = ''lane("up-kill", "up /tmp/s/v2/compose.json", "kill")'';
    up-fail = ''lane("up-fail", "up /tmp/s/v2/compose.json", "fail")'';
    repair-kill = ''lane("repair-kill", "up /tmp/s/v1/compose.json", "kill", kill_up_v2)'';
    repair-fail = ''lane("repair-fail", "up /tmp/s/v1/compose.json", "fail", kill_up_v2)'';
    broken-kill = ''lane("broken-kill", "up /tmp/s/broken/compose.json", "kill")'';
    broken-fail = ''lane("broken-fail", "up /tmp/s/broken/compose.json", "fail")'';
    down = ''
      lane("down-kill", "down s", "kill", ${both})
      lane("down-fail", "down s", "fail", ${both})
    '';
    handover-kill = ''
      warm()
      lane("handover-kill", "up /tmp/s/handover-v2/compose.json", "kill", base="handover-v1")
    '';
    handover-fail = ''
      warm()
      lane("handover-fail", "up /tmp/s/handover-v2/compose.json", "fail", base="handover-v1")
    '';
    boot = ''
      lane("boot-kill", "activate s", "kill", like_a_boot, ${both})
      lane("boot-fail", "activate s", "fail", like_a_boot, ${both})
    '';
  };
in
pkgs.lib.mapAttrs (_: lane: scenario.node (setup + lane + "\n")) lanes
