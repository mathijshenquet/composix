{ pkgs, cix }:

# CIP-116 and CIP-117: blue and green instances hand over without a daemon.
# Crashes and reboots in each phase, a shutdown during an overlap, a power cut
# right after READY, an unreadable record, a process that runs out of memory,
# a rollback that races with READY, a `cix up` killed while it waits, an old
# instance that stays after READY, two services of which one fails, a
# service that uses only `retire`, closed roots, services with a hyphen or a
# nested path, and a lost record. Each part ends with two checks: never two
# active at once, and exactly one instance runs or restarts.
#
# The program is lib.nix's `lease`.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  python = pkgs.python3;
  inherit (scenario) lease;
  # Both instances bind the port with SO_REUSEPORT; nothing tells the old one
  # to leave, so only `retire` ends it. It says READY itself once it listens: a
  # probe on the shared port would be answered by the old one too.
  web = pkgs.runCommand "handover-web" { } ''
    mkdir -p "$out/opt/web"
    cat > "$out/opt/web/web.py" <<'PY'
    import http.server
    import os
    import signal
    import socket
    import sys
    import time

    VERSION = os.environ["VERSION"]
    me = os.environ["CIX_INSTANCE"]


    def log(event):
        with open("/var/lib/web/log", "a") as file:
            file.write(f"{time.time():.3f} {me} {VERSION} {event}\n")


    def term(*_):
        log("gets its stop signal")
        sys.exit(0)


    class Server(http.server.HTTPServer):
        def server_bind(self):
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
            super().server_bind()


    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(VERSION.encode() + b"\n")

        def log_message(self, *arguments):
            pass


    signal.signal(signal.SIGTERM, term)
    open(f"/var/cache/web/{me}", "w").close()
    server = Server(("127.0.0.1", 18300), Handler)
    address = os.environ["NOTIFY_SOCKET"]
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.sendto(b"READY=1", "\0" + address[1:] if address[0] == "@" else address)
    log("serves")
    server.serve_forever()
    PY
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","opt/web/web.py"],"mounts":["/opt/web"],"ports":{"http":{"value":18300,"protocol":"tcp"}},"env":{"VERSION":{"default":"v1"}},"dirs":{"state":["/var/lib/web"],"cache":["/var/cache/web"]},"readiness":{"type":"notify","timeout":"30s"}}
    EOF
  '';
in
scenario.nodeWith {
  imports = [ scenario.moduleConfig ];
  # A NixOS switch during an overlap.
  specialisation.switched.configuration.environment.etc."cix-scenario-switched".text = "switched";
  virtualisation = { cores = 4; memorySize = 2048; };
  # The test VM panics on every OOM kill, also one inside a cgroup.
  boot.kernel.sysctl."vm.panic_on_oom" = pkgs.lib.mkForce 0;
  users.users.leaser = { isSystemUser = true; group = "leaser"; };
  users.groups.leaser = { };
} ''
  import base64
  import hashlib
  import json
  import time

  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.succeed(env + "cix tag $(nix store add-path ${lease}) handover-lease:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${web}) handover-web:v1")

  def compose(file, name, children):
      document = json.dumps({"cixCompose": 1, "name": name, "children": children}).encode()
      body = base64.b64encode(document).decode()
      path = f"/tmp/scenario/{file}.json"
      # The console of the driver once seemed to lose part of a command, which base64 -d
      # cannot notice: compare what arrived, show it, and write it once more.
      for attempt in [1, 2]:
          machine.succeed(f"echo {body} | base64 -d > {path}")
          if machine.succeed(f"sha256sum {path}").split()[0] == hashlib.sha256(document).hexdigest():
              return
          print(f"compose {file}: attempt {attempt} arrived as: " + machine.succeed(f"cat {path}"))
      raise AssertionError(f"compose {file}: the file differed from the document twice")

  def lease_service(version, linger=False, **extra):
      service = {"item": "handover-lease:v1", "env": {"VERSION": version}, "handover": {"within": "60s"}}
      if linger:
          service["env"]["LINGER"] = "yes"
      service.update(extra)
      return service

  def solo(version, linger=False, retire=None, ignore=False):
      name = "solo-" + version + ("-linger" if linger else "") + ("-ignore" if ignore else "")
      # A static identity keeps PrivatePIDs on, which systemd drops for a dynamic user with a state directory.
      service = lease_service(version, linger, identity="leaser", limits={"memory": "96m"}, stopTimeout="3s")
      if retire:
          service["handover"]["retire"] = retire
      if ignore:
          service["env"]["IGNORE_TERM"] = "yes"
      compose(name, "solo", {"lease": service})
      return name

  def up(file, flags=""):
      return machine.execute(env + f"cix up {flags}/tmp/scenario/" + file + ".json 2>&1")

  def up_in_background(file):
      # The driver runs each command with set -e, which the subshell would inherit.
      machine.succeed(f"rm -f /tmp/{file}.rc; (set +e; " + env + f"cix up /tmp/scenario/{file}.json > /tmp/{file}.log 2>&1; echo $? > /tmp/{file}.rc) > /dev/null 2>&1 &")

  def diagnose(file=None):
      commands = [
          "ps -ef | grep -v ' \\[' | tail -40",
          "ls -la /tmp",
          "head -50 /var/lib/cix-compose/*/instances/*.json /run/cix-compose/*/instances/*.runs",
          "cat /run/cix-compose/*.json",
          "tail -20 /var/lib/cix-*/var/lib/lease/log",
          "systemctl list-jobs --no-pager",
      ]
      if file:
          commands.append(f"cat /tmp/{file}.log")
      for command in commands:
          status, output = machine.execute(command + " 2>&1", timeout=20)
          print(f"DIAGNOSIS {command} :: [{status}]\n{output}")

  def background_result(file):
      try:
          machine.wait_until_succeeds(f"test -e /tmp/{file}.rc", timeout=120)
      except Exception:
          diagnose(file)
          raise
      return int(machine.succeed(f"cat /tmp/{file}.rc")), machine.succeed(f"cat /tmp/{file}.log")

  def escaped(service):
      # As cix names units and records after a service path.
      return service.replace("-", "\\x2d").replace("/", "-")

  def segment(service):
      # As cix names directories and env files after a service path: without a backslash.
      return service.replace("-", "+").replace("/", "-")

  def state(composite, service):
      return f"'/var/lib/cix-{composite}-{segment(service)}/var/lib/lease'"

  def env_file(composite, service, colour):
      return f"'/run/cix-compose/{composite}/instances/{segment(service)}@{colour}.env'"

  def sign(composite, service, name):
      machine.succeed(f"touch {state(composite, service)}/'{name}'")

  def mark(composite, service, event):
      # A boot counts from when the kernel started, before anything of it ran.
      when = "$(awk -v now=$(date +%s.%N) '{ printf \"%.3f\", now - $1 }' /proc/uptime)" if event == "boot" else "$(date +%s.%N)"
      machine.succeed(f"echo \"{when} test - {event}\" >> {state(composite, service)}/log")

  def unit(composite, service, colour):
      return f"cix-{composite}-{escaped(service)}@{colour}.service"

  def record(composite, service):
      return json.loads(machine.succeed(f"cat '/var/lib/cix-compose/{composite}/instances/{escaped(service)}.json'"))["main"]

  def active(composite):
      return machine.succeed(f"readlink -f /var/lib/cix-compose/{composite}/active").strip()

  def wait_for_log(composite, service, pattern, count=1):
      try:
          machine.wait_until_succeeds(f"test $(grep -cE '{pattern}' {state(composite, service)}/log) -ge {count}", timeout=90)
      except Exception:
          diagnose()
          raise

  def log_count(composite, service, pattern):
      return int(machine.succeed(f"grep -cE '{pattern}' {state(composite, service)}/log || true").strip() or 0)

  def never_two_active(composite, service):
      holder = None
      # Stable: a handover can take less than the millisecond that the log counts in.
      lines = machine.succeed(f"sort -s -n {state(composite, service)}/log").splitlines()
      for line in lines:
          _, who, _, event = line.split(" ", 3)
          if who == "test":
              if event == "boot" or event == "killed " + str(holder):
                  holder = None
          elif event == "active":
              assert holder in (None, who), f"{who} active while {holder} is: " + "\n".join(lines)
              holder = who
          elif event in ("passive", "stops") or event.startswith("starts"):
              if holder == who:
                  holder = None

  def exactly_one(composite, service):
      units = f"'{unit(composite, service, 'blue')}' '{unit(composite, service, 'green')}'"
      count = "systemctl show -p ActiveState -p SubState " + units + " | grep -cE '^ActiveState=(active|activating|deactivating|reloading)$|^SubState=auto-restart$'"
      machine.wait_until_succeeds(f"test $({count}) = 1", timeout=90)
      target = record(composite, service)["target"]
      machine.succeed(f"systemctl show -p ActiveState -p SubState '{unit(composite, service, target)}' | grep -qE '=(active|activating|auto-restart)$'")

  def closing(composite, service):
      never_two_active(composite, service)
      exactly_one(composite, service)

  def settled(composite, service):
      machine.wait_until_succeeds(f"test ! -e /run/cix-compose/{composite}.json", timeout=60)
      place = record(composite, service)
      assert place.get("candidate") is None, place
      assert active(composite) == place["generation"][place["target"]], (active(composite), place)
      closing(composite, service)
      return place

  def reboot(crash=False):
      if crash:
          machine.crash()
      else:
          machine.shutdown()
      machine.start()
      machine.wait_for_unit("cix-boot.service")

  with subtest("the first up starts blue as the target"):
      status, output = up(solo("v1"))
      assert status == 0, output
      assert record("solo", "lease")["target"] == "blue"
      print("PrivatePIDs of blue :: " + machine.succeed("systemctl show -P PrivatePIDs " + unit("solo", "lease", "blue")))
      wait_for_log("solo", "lease", "blue v1 host mounts EPERM")
      settled("solo", "lease")

  with subtest("steady: a crash brings back the target, a reboot starts only it"):
      mark("solo", "lease", "killed blue")
      machine.succeed("systemctl kill --signal KILL " + unit("solo", "lease", "blue"))
      wait_for_log("solo", "lease", "blue v1 active", 2)
      settled("solo", "lease")
      reboot()
      mark("solo", "lease", "boot")
      wait_for_log("solo", "lease", "blue v1 active", 3)
      settled("solo", "lease")

  with subtest("warming: a crash of the target keeps the handover, a crash of the candidate fails up at once"):
      sign("solo", "lease", "warm-v1")
      up_in_background(solo("v2"))
      wait_for_log("solo", "lease", "green v2 starts candidate")
      status, output = up(solo("v3"))
      assert status != 0 and "is handing over from blue to green" in output, output
      mark("solo", "lease", "killed blue")
      machine.succeed("systemctl kill --signal KILL " + unit("solo", "lease", "blue"))
      wait_for_log("solo", "lease", "blue v1 active", 4)
      assert record("solo", "lease")["candidate"] == "green"
      started = time.monotonic()
      machine.succeed("systemctl kill --signal KILL " + unit("solo", "lease", "green"))
      status, output = background_result(solo("v2"))
      assert status == 1 and "exited before it said READY" in output, output
      assert time.monotonic() - started < 30
      settled("solo", "lease")

  with subtest("warming: a shutdown during the overlap starts only the target"):
      up_in_background(solo("v2"))
      wait_for_log("solo", "lease", "green v2 starts candidate", 2)
      reboot()
      mark("solo", "lease", "boot")
      wait_for_log("solo", "lease", "blue v1 active", 5)
      place = settled("solo", "lease")
      assert place["target"] == "blue"
      assert log_count("solo", "lease", "green v2 starts") == 2

  with subtest("a cix up killed while it waits: READY completes the deploy"):
      up_in_background(solo("v2"))
      wait_for_log("solo", "lease", "green v2 starts candidate", 3)
      machine.succeed("pkill -9 -f '[c]ix up /tmp/scenario/solo-v2.json'")
      sign("solo", "lease", "warm-v2")
      wait_for_log("solo", "lease", "green v2 active")
      place = settled("solo", "lease")
      assert place["target"] == "green"
      wait_for_log("solo", "lease", "blue v1 leaves")

  with subtest("out of memory: the target restarts as the target"):
      restarts = log_count("solo", "lease", "green v2 starts target")
      sign("solo", "lease", "hog-green")
      wait_for_log("solo", "lease", "green v2 eats")
      wait_for_log("solo", "lease", "green v2 starts target", restarts + 1)
      wait_for_log("solo", "lease", "green v2 active", 2)
      assert record("solo", "lease")["target"] == "green"
      settled("solo", "lease")

  with subtest("an old instance that stays after READY"):
      sign("solo", "lease", "warm-v3")
      status, output = up(solo("v3", linger=True))
      assert status == 0, output
      sign("solo", "lease", "warm-v4")
      status, output = up(solo("v4"))
      assert status == 0, output
      wait_for_log("solo", "lease", "blue v3 passive")
      assert record("solo", "lease")["target"] == "green"
      # Nothing that cleans up the host ends the overlap or takes what the old one runs from.
      old = record("solo", "lease")["generation"]["blue"]
      machine.succeed(env + "cix prune solo --keep 1")
      machine.succeed("nix-collect-garbage")
      machine.succeed("/run/current-system/specialisation/switched/bin/switch-to-configuration test")
      machine.succeed(f"test -e {old}/units/{unit('solo', 'lease', 'blue')}")
      # Its hooks run the launcher and the cix that its generation keeps.
      hook = machine.succeed(f"grep -oP '^ExecCondition=\\+\\K/nix/store/[^/]+' {old}/units/{unit('solo', 'lease', 'blue')}").strip()
      assert "clean-exec" in machine.succeed(f"grep '^ExecCondition=' {old}/units/{unit('solo', 'lease', 'blue')}"), hook
      roots = machine.succeed(f"readlink -f /var/lib/cix-compose/gcroots/solo/$(basename {old})/*.root").split()
      assert hook in roots, (hook, roots)
      machine.succeed(f"test \"$(readlink -f /run/systemd/system/{unit('solo', 'lease', 'blue')})\" = {old}/units/{unit('solo', 'lease', 'blue')}")
      machine.succeed("systemctl is-active " + unit("solo", "lease", "blue") + " && systemctl is-active " + unit("solo", "lease", "green"))
      assert log_count("solo", "lease", "blue v3 starts") == 1 and log_count("solo", "lease", "green v4 starts") == 1
      status, output = up(solo("v5"))
      assert status != 0, output
      assert "blue of lease in solo still runs after it handed over to green" in output, output
      assert "systemctl stop " + unit("solo", "lease", "blue") in output, output
      # A crash of the new target, while the old one stays: it comes back as the target.
      mark("solo", "lease", "killed green")
      machine.succeed("systemctl kill --signal KILL " + unit("solo", "lease", "green"))
      wait_for_log("solo", "lease", "green v4 active", 2)
      # rollback stops the old one and hands back to a fresh start of it.
      status, output = machine.execute(env + "cix rollback solo 2>&1")
      assert status == 0, output
      wait_for_log("solo", "lease", "blue v3 starts candidate", 2)
      place = settled("solo", "lease")
      assert place["target"] == "blue"
      wait_for_log("solo", "lease", "green v4 leaves")

  with subtest("after READY: a reboot while the old one stays starts only the target"):
      status, output = up(solo("v4"))
      assert status == 0, output
      wait_for_log("solo", "lease", "blue v3 passive", 2)
      reboot()
      mark("solo", "lease", "boot")
      wait_for_log("solo", "lease", "green v4 active", 4)
      place = settled("solo", "lease")
      assert place["target"] == "green"
      assert log_count("solo", "lease", "blue v3 starts") == 2

  with subtest("a power cut right after READY"):
      sign("solo", "lease", "leave-v3")
      up_in_background(solo("v5"))
      wait_for_log("solo", "lease", "blue v5 starts candidate")
      machine.succeed(f"touch {state('solo', 'lease')}/warm-v5; until grep -q 'blue v5 active' {state('solo', 'lease')}/log; do sleep 0.01; done")
      reboot(crash=True)
      mark("solo", "lease", "boot")
      place = settled("solo", "lease")
      print("after the power cut :: " + json.dumps(place))

  with subtest("an unreadable record: up says so, and the target keeps running"):
      place = record("solo", "lease")
      machine.succeed("cp /var/lib/cix-compose/solo/instances/lease.json /tmp/lease.json")
      machine.succeed("echo garbage > /var/lib/cix-compose/solo/instances/lease.json")
      status, output = up(solo("v6"))
      assert status != 0 and "is not a record of instances" in output, output
      machine.succeed("systemctl is-active " + unit("solo", "lease", place["target"]))
      machine.succeed("cp /tmp/lease.json /var/lib/cix-compose/solo/instances/lease.json")
      settled("solo", "lease")

  with subtest("a rollback that races with READY"):
      before = active("solo")
      other = "green" if record("solo", "lease")["target"] == "blue" else "blue"
      up_in_background(solo("v7"))
      wait_for_log("solo", "lease", other + " v7 starts candidate")
      status, output = machine.execute(f"touch {state('solo', 'lease')}/warm-v7 & " + env + "cix rollback solo 2>&1")
      print(output)
      assert status == 0, output
      status, output = background_result(solo("v7"))
      print(output)
      settled("solo", "lease")
      assert active("solo") == before
      last = machine.succeed(f"grep ' active$' {state('solo', 'lease')}/log | tail -1")
      assert " v7 " not in last, last

  with subtest("two services: one hands over, the other fails"):
      compose("pair-1", "pair", {"a": lease_service("v1"), "b": lease_service("v1")})
      status, output = up("pair-1")
      assert status == 0, output
      first = active("pair")
      sign("pair", "b", "warm-broken")
      compose("pair-2", "pair", {"a": lease_service("v2"), "b": lease_service("broken")})
      up_in_background("pair-2")
      wait_for_log("pair", "b", "green broken fails")
      # Each hands over on its own: the up waits for a, and stops nothing of it.
      time.sleep(2)
      assert record("pair", "a")["candidate"] == "green", record("pair", "a")
      # It warms up until READY, so systemd counts its start as not done yet.
      machine.succeed(f"test \"$(systemctl show -P ActiveState {unit('pair', 'a', 'green')})\" = activating")
      sign("pair", "a", "warm-v2")
      status, output = background_result("pair-2")
      assert status != 0 and "the new instance of b exited before it said READY" in output, output
      assert "a took over and stays" in output, output
      assert active("pair") == first
      assert record("pair", "a")["target"] == "green" and record("pair", "b")["target"] == "blue"
      closing("pair", "a")
      closing("pair", "b")
      diff = machine.succeed(env + "cix compose diff /tmp/scenario/pair-2.json")
      print(diff)
      assert "unit changed: cix-pair-b@blue.service" in diff, diff
      assert "cix-pair-a@" not in diff, diff
      ps = machine.succeed("cix ps")
      print(ps)
      assert "cix run: a (green, target)" in ps and "cix run: b (blue, target)" in ps, ps
      rows = {row["unit"]: row for row in json.loads(machine.succeed("cix ps --json"))}
      for name, instance in [("a", "green"), ("b", "blue")]:
          row = rows[unit("pair", name, instance)]
          assert row["item"] and row["since"] and row["claims"] == [], row
      reboot()
      mark("pair", "a", "boot")
      mark("pair", "b", "boot")
      wait_for_log("pair", "a", "green v2 active", 2)
      wait_for_log("pair", "b", "blue v1 active", 2)
      assert active("pair") == first
      closing("pair", "a")
      closing("pair", "b")
      sign("pair", "b", "warm-v2")
      compose("pair-3", "pair", {"a": lease_service("v2"), "b": lease_service("v2")})
      status, output = up("pair-3")
      assert status == 0, output
      assert active("pair") != first
      assert log_count("pair", "a", "starts candidate") == 1
      settled("pair", "a")
      settled("pair", "b")

  with subtest("a service that uses only retire"):
      compose("web-1", "web", {"web": {"item": "handover-web:v1", "env": {"VERSION": "v1"}, "handover": {"retire": "2s"}}})
      compose("web-2", "web", {"web": {"item": "handover-web:v1", "env": {"VERSION": "v2"}, "handover": {"retire": "2s"}}})
      status, output = up("web-1")
      assert status == 0, output
      status, output = up("web-2")
      assert status == 0, output
      machine.wait_until_succeeds("grep -q 'blue v1 gets its stop signal' /var/lib/cix-web-web/var/lib/web/log", timeout=30)
      machine.wait_until_succeeds("test \"$(systemctl is-active cix-web-web@blue.service)\" = inactive", timeout=30)
      machine.succeed("systemctl is-active cix-web-web@green.service")
      machine.succeed("curl --fail --silent http://127.0.0.1:18300/ | grep -Fx v2")
      time.sleep(3)
      assert machine.succeed("grep -c 'stop signal' /var/lib/cix-web-web/var/lib/web/log").strip() == "1"
      assert json.loads(machine.succeed("cat /var/lib/cix-compose/web/instances/web.json"))["main"]["target"] == "green"
      # Both instances share the cache of the service.
      machine.succeed("test -e /var/cache/cix-web-web/var/cache/web/blue && test -e /var/cache/cix-web-web/var/cache/web/green")
      machine.succeed(env + "cix clean web --what=cache")
      machine.succeed("test ! -e /var/cache/cix-web-web/var/cache/web/green")
      for colour in ["blue", "green"]:
          machine.succeed(f"test \"$(systemctl show -P ActiveState cix-web-web@{colour}.service)\" = inactive")

  with subtest("an old instance that ignores its stop signal stays, and says so"):
      sign("solo", "lease", "warm-s1")
      status, output = up(solo("s1", linger=True, retire="2s", ignore=True))
      assert status == 0, output
      old = record("solo", "lease")["target"]
      sign("solo", "lease", "warm-s2")
      status, output = up(solo("s2", retire="2s"))
      assert status == 0, output
      wait_for_log("solo", "lease", old + " s1 passive")
      machine.wait_until_succeeds(f"cix ps 2>&1 | grep -F 'cix run: lease ({old}, leaving, stop signal sent)'", timeout=30)
      ps = machine.succeed("cix ps 2>&1")
      print(ps)
      assert "got its stop signal at handover.retire and still runs" in ps, ps
      status, output = up(solo("s3"))
      assert status != 0, output
      assert "got its stop signal at handover.retire and still runs" in output, output
      assert "systemctl stop " + unit("solo", "lease", old) in output, output
      assert log_count("solo", "lease", old + " s1 leaves") == 0
      machine.succeed("systemctl stop " + unit("solo", "lease", old))
      settled("solo", "lease")

  with subtest("in closed roots: a whole handover and a reboot"):
      # Longer than the 31 characters of a user name, so systemd names the dynamic user by a hash.
      sealed = "sealed-instances-of-a-long-name"
      def owner(colour):
          return machine.succeed(f"ps -o uid=,user:40= -p $(systemctl show -P MainPID {unit(sealed, 'lease', colour)})").split()
      compose("sealed-1", sealed, {"lease": lease_service("c1")})
      compose("sealed-2", sealed, {"lease": lease_service("c2")})
      status, output = up("sealed-1", "--closed-root ")
      assert status == 0, output
      settled(sealed, "lease")
      wait_for_log(sealed, "lease", "blue c1 active")
      wait_for_log(sealed, "lease", "blue c1 host mounts EPERM")
      assert log_count(sealed, "lease", "joins the host") == 0
      user = owner("blue")
      assert user[1].startswith("_du"), user
      machine.succeed(f"systemctl show -P RootDirectory {unit(sealed, 'lease', 'blue')} | grep -Fx /run/cix/closed-roots/{unit(sealed, 'lease', 'blue')}")
      sign(sealed, "lease", "warm-c2")
      status, output = up("sealed-2", "--closed-root ")
      assert status == 0, output
      place = settled(sealed, "lease")
      assert place["target"] == "green", place
      wait_for_log(sealed, "lease", "green c2 active")
      wait_for_log(sealed, "lease", "blue c1 passive")
      assert owner("green") == user, (owner("green"), user)
      machine.succeed(f"systemctl show -P RootDirectory {unit(sealed, 'lease', 'green')} | grep -Fx /run/cix/closed-roots/{unit(sealed, 'lease', 'green')}")
      mark(sealed, "lease", "boot")
      reboot()
      place = settled(sealed, "lease")
      assert place["target"] == "green", place
      wait_for_log(sealed, "lease", "green c2 active", count=2)
      assert owner("green") == user, (owner("green"), user)
      machine.succeed(env + "cix down " + sealed)
      machine.succeed(f"test ! -e /run/cix/closed-roots/{unit(sealed, 'lease', 'blue')} -a ! -e /run/cix/closed-roots/{unit(sealed, 'lease', 'green')}")

  with subtest("names with a hyphen and a nested path: a commit, a crash, a handover and a reboot"):
      paths = ["my-lease", "tier/lease"]
      def names(version):
          compose("names-" + version, "names", {"my-lease": lease_service(version), "tier": {"children": {"lease": lease_service(version)}}})
          return "names-" + version
      status, output = up(names("n1"))
      assert status == 0, output
      for path in paths:
          settled("names", path)
          sign("names", path, "warm-n2")
          sign("names", path, "warm-n3")
          sign("names", path, "warm-n4")
      status, output = up(names("n2"))
      assert status == 0, output
      for path in paths:
          place = settled("names", path)
          assert place["target"] == "green", (path, place)
          green = machine.succeed(f"systemctl show -P MainPID '{unit('names', path, 'green')}'").strip()
          machine.succeed(f"kill -9 {green}")
          mark("names", path, "killed green")
          wait_for_log("names", path, "green n2 active", count=2)
          closing("names", path)
      status, output = up(names("n3"))
      assert status == 0, output
      for path in paths:
          assert settled("names", path)["target"] == "blue", path
      for path in paths:
          mark("names", path, "boot")
      reboot()
      for path in paths:
          assert settled("names", path)["target"] == "blue", path
          wait_for_log("names", path, "blue n3 active", count=2)
          # /run was empty: linking the target again made its env file, and its condition
          # gave it a role. Green is not linked, so it has neither.
          assert machine.succeed(f"cat {env_file('names', path, 'blue')}") == "CIX_ROLE=target\n", path
          machine.succeed(f"test ! -e {env_file('names', path, 'green')} -a ! -e /run/systemd/system/{unit('names', path, 'green')}")

  with subtest("a lost record of a running service fails up"):
      machine.succeed(f"rm '/var/lib/cix-compose/names/instances/{escaped('tier/lease')}.json'")
      status, output = up(names("n4"))
      assert status != 0, output
      assert "the record of its instances" in output and "systemctl stop " + unit("names", "tier/lease", "blue") in output, output
      machine.succeed(f"systemctl stop '{unit('names', 'tier/lease', 'blue')}'")
      status, output = up(names("n4"))
      assert status == 0, output
      assert settled("names", "tier/lease")["target"] == "blue"

  with subtest("a start of the composite's target starts the target, and leaves a candidate alone"):
      compose("start-1", "start", {"lease": lease_service("s1")})
      status, output = up("start-1")
      assert status == 0, output
      first = settled("start", "lease")["generation"]["blue"]
      machine.succeed("systemctl stop cix-start.target")
      machine.succeed("systemctl start cix-start.target")
      wait_for_log("start", "lease", "blue s1 active", 2)
      closing("start", "lease")
      assert "inactive" == machine.succeed(f"systemctl show -P ActiveState {unit('start', 'lease', 'green')}").strip()
      # A candidate that still warms up after cix up gave up waiting for it.
      service = lease_service("s2")
      service["handover"]["within"] = "3s"
      compose("start-2", "start", {"lease": service})
      status, output = up("start-2")
      assert status != 0 and "lease did not say READY within 3s" in output, output
      assert record("start", "lease")["candidate"] == "green"
      # A target is ordered after what it wants, so a blocking start would wait for READY.
      green = machine.succeed(f"systemctl show -P MainPID {unit('start', 'lease', 'green')}").strip()
      machine.succeed("systemctl start --no-block cix-start.target")
      machine.wait_until_succeeds("systemctl list-jobs --no-legend | grep -q 'cix-start.target *start *waiting'", timeout=30)
      assert machine.succeed(f"systemctl show -P MainPID {unit('start', 'lease', 'green')}").strip() == green
      assert log_count("start", "lease", "green s2 starts candidate") == 1
      assert record("start", "lease")["candidate"] == "green"
      # The change that this cix up left open still completes at READY.
      sign("start", "lease", "warm-s2")
      machine.wait_until_succeeds(f"test \"$(readlink -f /var/lib/cix-compose/start/active)\" != {first}", timeout=60)
      assert settled("start", "lease")["target"] == "green"
      mark("start", "lease", "boot")
      reboot()
      wait_for_log("start", "lease", "green s2 active", 2)
      closing("start", "lease")
      failed = machine.succeed("systemctl list-units --failed --no-legend 'cix-*'").strip()
      assert failed == "", failed
      # blue started at the first up and at the start of the target, not at the boot.
      assert log_count("start", "lease", "blue s1 starts") == 2

  with subtest("down removes the records"):
      for name in ["solo", "pair", "web", "names", "start"]:
          machine.succeed(env + "cix down " + name)
          machine.succeed(f"test ! -e /var/lib/cix-compose/{name}/instances")
          machine.succeed(f"test -z \"$(systemctl list-units --all --no-legend 'cix-{name}-*@*' | awk 'NF {{ print $1 }}')\"")
''
