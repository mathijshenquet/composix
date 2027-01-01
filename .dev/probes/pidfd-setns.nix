# Can a `+` hook of a closed-root unit reach the host's mount namespace with pidfd_open(1) and
# setns, where /proc/1 is hidden? And does the program itself get EPERM? (CIP-116.) Prints
# PROBE lines, asserts nothing.
# nix build --impure --no-link -L -f .dev/probes/pidfd-setns.nix    (about 2 min, needs KVM)
let
  flake = builtins.getFlake "git+file://${toString ../..}";
  pkgs = flake.inputs.nixpkgs.legacyPackages.x86_64-linux;
  cix = flake.packages.x86_64-linux.cix;
  scenario = import "${flake}/nix/scenarios/lib.nix" { inherit pkgs cix; };
  probe = pkgs.writeText "pidfd-setns.py" ''
    import errno
    import os
    import sys

    def name(error):
        return errno.errorcode.get(error.errno, str(error.errno))

    def ns(kind):
        try:
            return os.readlink(f"/proc/self/ns/{kind}")
        except OSError as error:
            return name(error)

    out = [sys.argv[1], f"uid={os.getuid()}", "user=" + ns("user"), "pid=" + ns("pid"), "mnt=" + ns("mnt")]
    try:
        open("/proc/1/ns/mnt").close()
        out.append("open=ok")
    except OSError as error:
        out.append("open=" + name(error))
    try:
        pidfd = os.pidfd_open(1)
        out.append("pidfd_open=ok")
        try:
            os.setns(pidfd, os.CLONE_NEWNS)
            out.append("setns=ok")
            # /proc/self is hidden before setns; the host's /proc shows what the hook is in.
            out.extend(["after: user=" + ns("user"), "pid=" + ns("pid"), "mnt=" + ns("mnt")])
            out.append("sees_host=" + str(os.path.isdir("/var/lib/cix-compose")))
        except OSError as error:
            out.append("setns=" + name(error))
    except OSError as error:
        out.append("pidfd_open=" + name(error))
    print("PIDFD-PROBE " + " ".join(out), file=sys.stderr, flush=True)
  '';
  python = "${pkgs.python3}/bin/python3";
in
scenario.nodeWith {
  imports = [ scenario.moduleConfig ];
  users.users.prober = { isSystemUser = true; group = "prober"; };
  users.groups.prober = { };
} ''
  import base64
  import json

  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
  print("PROBE systemd :: " + machine.succeed("systemctl --version | head -1").strip())
  print("PROBE host :: " + machine.succeed("readlink /proc/1/ns/user /proc/1/ns/pid /proc/1/ns/mnt").replace("\n", " "))

  def compose(name, port, extra):
      service = {"item": "scenario-api:v1", "bind": {"http": f"127.0.0.1:{port}"}}
      service.update(extra)
      document = {"cixCompose": 1, "name": name, "children": {"api": service}}
      body = base64.b64encode(json.dumps(document).encode()).decode()
      machine.succeed(f"echo {body} | base64 -d > /tmp/scenario/{name}.json")

  def measure(name, label, dropin=""):
      unit = f"cix-{name}-api.service"
      machine.succeed(f"mkdir -p /run/systemd/system/{unit}.d")
      machine.succeed(f"""cat > /run/systemd/system/{unit}.d/probe.conf <<'EOF'
  [Service]
  ExecCondition=+${python} ${probe} {label}:+ExecCondition
  ExecStartPre=${python} ${probe} {label}:ExecStartPre-as-the-service
  ExecStartPost=+${python} ${probe} {label}:+ExecStartPost
  ExecStopPost=+${python} ${probe} {label}:+ExecStopPost
  {dropin}
  EOF""")
      machine.succeed("systemctl daemon-reload")
      status, output = machine.execute(f"systemctl restart {unit} 2>&1")
      print(f"PROBE {label} restart exit={status} :: {output.strip()}")
      print(f"PROBE {label} properties :: " + machine.succeed(f"systemctl show -p RootDirectory -p PrivateUsers -p PrivatePIDs -p ProtectProc -p DynamicUser -p User {unit}").replace("\n", " "))
      machine.execute(f"systemctl stop {unit}")
      print(f"PROBE {label} journal ::\n" + machine.succeed(f"journalctl --no-pager -o cat -u {unit} | grep -E 'PIDFD-PROBE|Failed|status=' || true"))
      machine.succeed(f"rm -r /run/systemd/system/{unit}.d && systemctl daemon-reload")

  compose("dyn", 18080, {})
  status, output = machine.execute(env + "cix up --closed-root /tmp/scenario/dyn.json 2>&1")
  print(f"PROBE up dyn exit={status} :: {output.strip()}")
  measure("dyn", "dynamic-user")
  measure("dyn", "dynamic-user-privatepids", "PrivatePIDs=yes")

  compose("static", 18081, {"identity": "prober"})
  status, output = machine.execute(env + "cix up --closed-root /tmp/scenario/static.json 2>&1")
  print(f"PROBE up static exit={status} :: {output.strip()}")
  measure("static", "static-identity")
  measure("static", "static-identity-privatepids", "PrivatePIDs=yes")
''
