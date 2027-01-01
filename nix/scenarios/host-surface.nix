{ pkgs, cix }:

# What a service can reach of the host around it: its own secret, and the state
# of systemd units, which it can read but not change. The same program first runs outside cix, where every door must open;
# otherwise a closed door proves nothing.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  sw = "/run/current-system/sw/bin";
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
        found = [path for path in glob.glob("/run/credentials/cix-surface-*/*") if not path.startswith(own)]
        found or os.listdir("/run/credentials/cix-surface-neighbour.service")
        read(found[0])


    def other_process():
        for path in glob.glob("/proc/[0-9]*/cmdline"):
            if "surface-bystander" in read(path):
                return
        raise OSError("not visible")


    doors = {
        "home-list": lambda: os.listdir("/home/operator"),
        "home-file": lambda: read("/home/operator/note"),
        "root-home": lambda: os.listdir("/root"),
        "secret-source": lambda: read("/run/surface-secrets/neighbour"),
        "secret-other": other_secret,
        "sudo": lambda: run("/run/wrappers/bin/sudo", "-n", "${sw}/true"),
        "docker": docker,
        "systemd-stop": lambda: run("${sw}/systemctl", "--no-ask-password", "stop", "surface-victim.service"),
        "systemd-run": lambda: run("${sw}/systemd-run", "--no-ask-password", "--wait", "${sw}/true"),
        "systemd-read": lambda: run("${sw}/systemctl", "show", "surface-victim.service"),
        "journal": lambda: run("${sw}/bash", "-c", "${sw}/journalctl -q -n 1 _PID=1 | ${sw}/grep -q ."),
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
    print("probe done", flush=True)
    if len(sys.argv) == 1:
        time.sleep(3600)
  '';
  item = name: pkgs.runCommand "scenario-surface-${name}" { } ''
    install -D -m 644 ${probe} "$out/opt/surface/probe.py"
    cat > "$out/cix-manifest.json" <<'JSON'
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/surface/probe.py"],"mounts":["/opt/surface"],"secrets":{"key-${name}":{"as":"KEY_FILE"}}}
    JSON
  '';
  compose = pkgs.writeText "scenario-surface.json" ''
    {
      "cixCompose": 1,
      "name": "surface",
      "children": {
        "neighbour": { "item": "scenario-surface-neighbour:v1" },
        "probe": { "item": "scenario-surface-probe:v1" }
      },
      "secrets": {
        "key-neighbour": { "file": "/run/surface-secrets/neighbour" },
        "key-probe": { "file": "/run/surface-secrets/probe" }
      }
    }
  '';
in
scenario.nodeWith {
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
  machine.succeed("install -d -m 700 /run/surface-secrets")
  machine.succeed("printf key-of-neighbour > /run/surface-secrets/neighbour; printf key-of-probe > /run/surface-secrets/probe")
  machine.succeed(env + "cix tag $(nix store add-path ${item "neighbour"}) scenario-surface-neighbour:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${item "probe"}) scenario-surface-probe:v1")
  machine.succeed("cp ${compose} /tmp/scenario/compose.json")
  machine.succeed(env + "cix up /tmp/scenario/compose.json")

  def doors(text):
      return dict(re.findall(r"^door (\S+) (open|closed)", text, re.M))

  with subtest("outside cix every door opens"):
      outside = machine.succeed("${pkgs.python3}/bin/python3 ${probe} once")
      print(outside)
      assert len(doors(outside)) == 12 and set(doors(outside).values()) == {"open"}, outside
      machine.succeed("systemctl start surface-victim.service")

  with subtest("a service has its own secret and every door but one is closed"):
      # Again, now that the neighbour surely runs and holds its secret.
      machine.succeed("systemctl restart cix-surface-probe.service")
      invocation = machine.succeed("systemctl show cix-surface-probe.service -p InvocationID --value").strip()
      read = "journalctl --no-pager -o cat _SYSTEMD_INVOCATION_ID=" + invocation
      machine.wait_until_succeeds(read + " | grep -x 'probe done'", timeout=120)
      inside = machine.succeed(read)
      print(inside)
      assert "own secret key-of-probe" in inside, inside
      assert len(doors(inside)) == 12, inside
      opened = [name for name, state in doors(inside).items() if state == "open"]
      # The system bus answers questions from everybody.
      assert opened == ["systemd-read"], opened
      machine.succeed("systemctl is-active surface-victim.service cix-surface-neighbour.service")

  machine.succeed(env + "cix down surface")
''
