{ pkgs, cix }:

# What a service can reach of the host around it, in an ordinary service and in a
# closed root. The same program first runs outside cix, where every door must
# open; otherwise a closed door proves nothing.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  probe = pkgs.writeText "probe.py" ''
    import glob
    import os
    import socket
    import subprocess
    import sys
    import time


    def read(path):
        with open(path) as file:
            return file.read()


    def docker():
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(5)
            client.connect("/run/docker.sock")
            client.sendall(b"GET /version HTTP/1.0\r\n\r\n")
            assert b"200 OK" in client.recv(4096)


    def run(*command):
        subprocess.run(command, check=True, timeout=20, stdin=subprocess.DEVNULL, capture_output=True)


    def other_secret():
        own = os.environ.get("CREDENTIALS_DIRECTORY", "-")
        found = [path for path in glob.glob("/run/credentials/cix-*/*") if not path.startswith(own)]
        found or os.listdir("/run/credentials/" + os.environ.get("NEIGHBOUR", "-"))
        read(found[0])


    def other_process():
        for path in glob.glob("/proc/[0-9]*/cmdline"):
            if "surface-bystander" in read(path):
                return
        raise OSError("not visible")


    def host_root():
        seen = set(os.listdir("/")) & {"data", "boot", "home", "srv"}
        assert seen, "none of the host's directories"


    doors = {
        "host-root": host_root,
        "host-disk": lambda: read("/data/file"),
        "home-list": lambda: os.listdir("/home/operator"),
        "home-file": lambda: read("/home/operator/note"),
        "root-home": lambda: os.listdir("/root"),
        "secret-source": lambda: read("/var/surface-secrets/neighbour"),
        "secret-other": other_secret,
        "sudo": lambda: run("/run/wrappers/bin/sudo", "-n", "${pkgs.coreutils}/bin/true"),
        "docker": docker,
        "systemd-stop": lambda: run("${pkgs.systemd}/bin/systemctl", "--no-ask-password", "stop", "surface-victim.service"),
        "systemd-run": lambda: run("${pkgs.systemd}/bin/systemd-run", "--no-ask-password", "--wait", "${pkgs.coreutils}/bin/true"),
        "systemd-read": lambda: run("${pkgs.systemd}/bin/systemctl", "show", "surface-victim.service"),
        "journal": lambda: run("${pkgs.bash}/bin/bash", "-c", "${pkgs.systemd}/bin/journalctl -q -n 1 _PID=1 | ${pkgs.gnugrep}/bin/grep -q ."),
        "process-other": other_process,
    }
    for name, door in doors.items():
        try:
            door()
            print(f"door {name} open", flush=True)
        except Exception as error:
            print(f"door {name} closed {type(error).__name__}: {str(error)[:120]}", flush=True)
    if "KEY_FILE" in os.environ:
        print("own secret " + read(os.environ["KEY_FILE"]), flush=True)
        with open("/var/lib/surface/runs", "a") as runs:
            runs.write("run\n")
        print("own state " + str(len(read("/var/lib/surface/runs").split())), flush=True)
        with open("/dev/shm/" + os.environ["NAME"], "w") as file:
            file.write("x")
        while len(os.listdir("/dev/shm")) < 2:
            time.sleep(0.2)
        print("shared " + " ".join(sorted(os.listdir("/dev/shm"))), flush=True)
        import urllib.request
        print("egress " + urllib.request.urlopen(os.environ["FEED"], timeout=10).read().decode(), flush=True)
    print("probe done", flush=True)
    if len(sys.argv) == 1:
        time.sleep(3600)
  '';
  item = name: pkgs.runCommand "scenario-surface-${name}" { } ''
    install -D -m 644 ${probe} "$out/opt/surface/probe.py"
    cat > "$out/cix-manifest.json" <<'JSON'
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/surface/probe.py"],"mounts":["/opt/surface"],"claims":["egress"],"dirs":{"state":["/var/lib/surface"]},"env":{"NAME":{"default":"${name}"},"NEIGHBOUR":{},"FEED":{}},"secrets":{"key-${name}":{"as":"KEY_FILE"}}}
    JSON
  '';
  compose = name: pkgs.writeText "scenario-${name}.json" (builtins.toJSON {
    cixCompose = 1;
    inherit name;
    children = pkgs.lib.genAttrs [ "neighbour" "probe" ] (child: {
      item = "scenario-surface-${child}:v1";
      shm = { group = "both"; size = "1M"; };
      env = { NEIGHBOUR = "cix-${name}-neighbour.service"; FEED = "http://192.168.1.1:9000/file"; };
    });
    secrets = {
      key-neighbour.file = "/var/surface-secrets/neighbour";
      key-probe.file = "/var/surface-secrets/probe";
    };
  });
in
scenario.nodeWith {
  imports = [ scenario.moduleConfig ];
  systemd.services.surface-feed = {
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -m http.server --directory /data 9000";
    serviceConfig.ExecStartPre = "${pkgs.runtimeShell} -c 'mkdir -p /data; echo on-the-disk > /data/file'";
    path = [ pkgs.coreutils ];
  };
  networking.nameservers = [ "192.168.1.1" ];
  virtualisation.docker.enable = true;
  # Everybody may use sudo, so that only the sandbox can refuse it.
  security.sudo.extraRules = [ { users = [ "ALL" ]; commands = [ { command = "ALL"; options = [ "NOPASSWD" ]; } ]; } ];
  users.users.operator = { isNormalUser = true; homeMode = "755"; };
  systemd.services.surface-victim = {
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${pkgs.coreutils}/bin/sleep infinity";
  };
  systemd.services.surface-bystander = {
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -c 'import time; time.sleep(10**6)' surface-bystander";
  };
} ''
  import re

  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.wait_for_unit("docker.socket")
  machine.wait_for_unit("surface-bystander.service")
  machine.succeed("echo note > /home/operator/note; chmod 644 /home/operator/note")
  machine.succeed("install -d -m 700 /var/surface-secrets")
  machine.succeed("printf key-of-neighbour > /var/surface-secrets/neighbour; printf key-of-probe > /var/surface-secrets/probe")
  machine.succeed(env + "cix tag $(nix store add-path ${item "neighbour"}) scenario-surface-neighbour:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${item "probe"}) scenario-surface-probe:v1")
  machine.wait_for_unit("surface-feed.service")
  machine.succeed("cp ${compose "surface"} /tmp/scenario/open.json")

  def doors(text):
      return dict(re.findall(r"^door (\S+) (open|closed)", text, re.M))

  def look(name, restart=True):
      unit = f"cix-{name}-probe.service"
      if restart:
          # Again, now that the neighbour surely runs and holds its secret.
          machine.succeed("systemctl restart " + unit)
      invocation = machine.succeed(f"systemctl show {unit} -p InvocationID --value").strip()
      read = "journalctl --no-pager -o cat _SYSTEMD_INVOCATION_ID=" + invocation
      machine.wait_until_succeeds(read + " | grep -x 'probe done'", timeout=120)
      inside = machine.succeed(read)
      print(inside)
      assert "own secret key-of-probe" in inside and "shared neighbour probe" in inside and "egress on-the-disk" in inside, inside
      assert len(doors(inside)) == 14, inside
      machine.succeed(f"systemctl is-active surface-victim.service cix-{name}-neighbour.service")
      return [door for door, state in doors(inside).items() if state == "open"]

  with subtest("outside cix every door opens"):
      outside = machine.succeed("${pkgs.python3}/bin/python3 ${probe} once")
      print(outside)
      machine.succeed("systemctl start surface-victim.service")

  found = {}
  with subtest("an ordinary service"):
      machine.succeed(env + "cix up /tmp/scenario/open.json")
      assert "closed" not in doors(machine.succeed("NEIGHBOUR=cix-surface-neighbour.service ${pkgs.python3}/bin/python3 ${probe} once")).values()
      machine.succeed("systemctl start surface-victim.service")
      found["open"] = look("surface")
      user = machine.succeed("ps -o user:40= -p $(systemctl show -P MainPID cix-surface-probe)")

  with subtest("the same service moves into a closed root and keeps its user and its files"):
      machine.succeed(env + "cix up --closed-root /tmp/scenario/open.json")
      assert user == machine.succeed("ps -o user:40= -p $(systemctl show -P MainPID cix-surface-probe)"), user
      found["sealed"] = look("surface")
      # Four starts, each of which added a line to the same file.
      assert machine.succeed("journalctl --no-pager -o cat -u cix-surface-probe | grep '^own state' | tail -1").strip() == "own state 4"

  with subtest("the closed root comes back after a reboot"):
      machine.shutdown()
      machine.start()
      machine.wait_for_unit("multi-user.target")
      found["sealed after a reboot"] = look("surface", restart=False)

  print("FOUND " + repr(found))
  # Without a closed root a service sees what every user of the host may see.
  assert found["open"] == ["host-root", "host-disk", "systemd-read"], found
  assert found["sealed"] == [] and found["sealed after a reboot"] == [], found
  machine.succeed(env + "cix down surface")
''
