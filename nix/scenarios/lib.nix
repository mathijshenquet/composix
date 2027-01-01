{ pkgs, cix }:

let
  python = pkgs.python3;
  db = pkgs.runCommand "scenario-db" { } ''
    mkdir -p "$out/opt/scenario"
    cat > "$out/opt/scenario/db.py" <<'PY'
    import os
    import socket

    path = "/run/db/db.sock"
    os.makedirs(os.path.dirname(path), exist_ok=True)
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(path)
    os.chmod(path, 0o666)
    listener.listen()
    print("db-line ready", flush=True)
    while True:
        connection, _ = listener.accept()
        with connection:
            connection.settimeout(2)
            try:
                connection.recv(1024)
                connection.sendall(b"PONG")
            except OSError:
                pass
    PY
    chmod 0755 "$out/opt/scenario/db.py"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","opt/scenario/db.py"],"mounts":["/opt/scenario"],"dirs":{"run":["/run/db"]}}
    EOF
  '';

  api = message: pkgs.runCommand "scenario-api-${message}" { } ''
    mkdir -p "$out/opt/scenario"
    cat > "$out/opt/scenario/api.py" <<'PY'
    import os
    import socket

    state = "/var/lib/api/sentinel"
    os.makedirs(os.path.dirname(state), exist_ok=True)
    with open(state, "w", encoding="utf-8") as handle:
        handle.write("survives\n")

    listener = socket.fromfd(3, socket.AF_INET, socket.SOCK_STREAM)
    print("api-line " + os.environ["MESSAGE"], flush=True)
    while True:
        connection, _ = listener.accept()
        with connection:
            connection.settimeout(5)
            try:
                connection.recv(4096)
                with socket.socket(socket.AF_UNIX) as db:
                    db.settimeout(2)
                    db.connect("/run/db/db.sock")
                    db.sendall(b"PING")
                    pong = db.recv(1024).decode("ascii")
                if pong != "PONG":
                    raise OSError("unexpected database response")
            except (OSError, UnicodeDecodeError) as error:
                print("api-db failure: " + str(error), flush=True)
                body = "db unavailable\n"
                response = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}".format(len(body), body)
            else:
                body = os.environ["MESSAGE"] + ":" + pong + "\n"
                response = "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}".format(len(body), body)
            try:
                connection.sendall(response.encode("ascii"))
            except OSError:
                pass
    PY
    chmod 0755 "$out/opt/scenario/api.py"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","opt/scenario/api.py"],"mounts":["/opt/scenario"],"env":{"MESSAGE":{"default":"${message}"}},"listeners":{"http":{"type":"stream"}},"dirs":{"state":["/var/lib/api"],"run":["/run/api"]}}
    EOF
  '';

  # Same shape as `api`, but its process exits at once with status 3.
  crashingApi = pkgs.runCommand "scenario-api-crashing" { } ''
    mkdir -p "$out"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","-c","import sys; sys.exit(3)"],"listeners":{"http":{"type":"stream"}},"dirs":{"state":["/var/lib/api"],"run":["/run/api"]}}
    EOF
  '';

  # A `systemctl` to put in front of the real one. It counts the calls that
  # change the host in /tmp/steps-n; with ACT=kill it kills cix right after
  # call NTH, with ACT=fail it fails that call.
  disturbingSystemctl = pkgs.writeShellScriptBin "systemctl" ''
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

  # A handover program (CIP-116) that logs `<time> <instance> <VERSION> <event>`
  # to its state. The test gives every sign: a candidate warms up until the
  # test writes `warm-<version>`, and an old instance with LINGER stays until
  # `leave-<version>`; `hog-<instance>` makes it eat memory. It logs what setns
  # to PID 1's mount namespace gives it, which must be EPERM.
  lease = pkgs.runCommand "handover-lease" { } ''
    mkdir -p "$out/opt/lease"
    cat > "$out/opt/lease/lease.py" <<'PY'
    import errno
    import fcntl
    import os
    import signal
    import socket
    import sys
    import time

    STATE = "/var/lib/lease"
    VERSION = os.environ["VERSION"]
    me = os.environ["CIX_INSTANCE"]
    role = os.environ["CIX_ROLE"]


    def log(event):
        with open(f"{STATE}/log", "a") as file:
            file.write(f"{time.time():.3f} {me} {VERSION} {event}\n")
            file.flush()
            os.fsync(file.fileno())


    def ready():
        address = os.environ["NOTIFY_SOCKET"]
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
            notify.sendto(b"READY=1", "\0" + address[1:] if address[0] == "@" else address)


    def sign(name):
        return os.path.exists(f"{STATE}/{name}")


    def eat():
        log("eats")
        chunks = []
        while True:
            chunks.append(bytearray(8 * 1024 * 1024))
            time.sleep(0.05)


    def stop(*_):
        log("stops")
        sys.exit(0)


    # With IGNORE_TERM it acts as process 1 without a handler does: the stop signal does nothing.
    signal.signal(signal.SIGTERM, signal.SIG_IGN if os.environ["IGNORE_TERM"] else stop)
    log("starts " + role)
    # The route of cix's hooks to the host must stay closed to the program.
    try:
        os.setns(os.pidfd_open(1), os.CLONE_NEWNS)
        log("joins the host's mounts")
    except OSError as error:
        log("host mounts " + errno.errorcode[error.errno])
    lease = open(f"{STATE}/lease", "a")
    asked = f"{STATE}/asked"
    if role == "candidate":
        while not sign("warm-" + VERSION):
            time.sleep(0.05)
        if VERSION == "broken":
            log("fails")
            sys.exit(1)
        open(asked, "w").close()
        fcntl.flock(lease, fcntl.LOCK_EX)
    else:
        try:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            log("finds the lease taken")
            sys.exit(0)

    if os.path.exists(asked):
        os.unlink(asked)
    log("active")
    ready()
    while not os.path.exists(asked):
        if sign("hog-" + me):
            os.unlink(f"{STATE}/hog-{me}")
            eat()
        time.sleep(0.05)
    log("passive")
    fcntl.flock(lease, fcntl.LOCK_UN)
    if os.environ["LINGER"]:
        while not sign("leave-" + VERSION):
            time.sleep(0.05)
    log("leaves")
    PY
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","opt/lease/lease.py"],"mounts":["/opt/lease"],"env":{"VERSION":{"default":"v1"},"LINGER":{"default":""},"IGNORE_TERM":{"default":""}},"dirs":{"state":["/var/lib/lease"]},"readiness":{"type":"notify","timeout":"60s"}}
    EOF
  '';

  # `api` whose readiness probe never passes: its start stays pending for two
  # minutes, long enough to kill `cix up` halfway through.
  slowApi = pkgs.runCommand "scenario-api-slow" { } ''
    mkdir -p "$out"
    cp -r ${api "slow"}/opt "$out/opt"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${python}/bin/python3","opt/scenario/api.py"],"mounts":["/opt/scenario"],"env":{"MESSAGE":{"default":"slow"}},"listeners":{"http":{"type":"stream"}},"dirs":{"state":["/var/lib/api"],"run":["/run/api"]},"readiness":{"type":"http","target":"http://127.0.0.1:18099/","timeout":"120s"}}
    EOF
  '';

  job = pkgs.runCommand "scenario-job" { } ''
    mkdir -p "$out/bin"
    cat > "$out/bin/scenario-job" <<'SH'
    #!${pkgs.runtimeShell}
    echo scheduled-job
    SH
    chmod 0755 "$out/bin/scenario-job"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"kind":"app","start":["bin/scenario-job"]}
    EOF
  '';

  composeWithUpdate = name: bind: apiRef: message: update:
    let
      env = if message == null then "" else '', "env": { "MESSAGE": "${message}" }'';
      updateField = if update == null then "" else '', "update": "${update}"'';
    in ''
    {
      "cixCompose": 1,
      "name": "${name}",
      "children": {
        "api": { "item": "${apiRef}", "bind": { "http": "${bind}" }${env}${updateField} },
        "db": { "item": "scenario-db:v1" }
      },
      "edges": {
        "database": {
          "producer": { "child": "db", "path": "/run/db" },
          "consumers": { "api": {} }
        }
      }
    }
  '';

  compose = name: bind: apiRef: message:
    composeWithUpdate name bind apiRef message null;

  composeFile = name: bind: apiRef: message:
    pkgs.writeText "scenario-${name}.json" (compose name bind apiRef message);

  trackedComposeFile = name: bind: apiRef: message:
    pkgs.writeText "scenario-${name}.json" (composeWithUpdate name bind apiRef message "track");

  timerComposeFile = pkgs.writeText "scenario-timers.json" ''
    {
      "cixCompose": 1,
      "name": "timers",
      "children": {
        "job": {
          "item": "scenario-job:v1",
          "schedule": "Mon *-*-* 12:00:00",
          "persistent": true,
          "jitter": "5m"
        }
      }
    }
  '';

  nodeWith = extraConfig: script: pkgs.testers.runNixOSTest {
    name = "scenario";
    nodes.machine = { ... }: {
      imports = [ extraConfig ];
      environment.systemPackages = [ cix pkgs.curl pkgs.iproute2 pkgs.jq pkgs.procps pkgs.systemd ];
      environment.variables.NIX_CONFIG = "experimental-features = nix-command flakes";
      networking.useDHCP = false;
      networking.interfaces.eth0.useDHCP = false;
      networking.firewall.enable = false;
      systemd.settings.Manager.DefaultTimeoutStopSec = "1s";
      system.stateVersion = "24.11";
    };
    testScript = ''
      start_all()
      machine.succeed("mkdir -p /var/lib/cix-index /tmp/scenario")
      ${script}
    '';
  };

  node = nodeWith { };

  # A host that installs cix through `nixosModules.default`, and whose Nix
  # store writes survive a reboot of the test VM.
  moduleConfig = {
    imports = [ ../module.nix ];
    services.cix = {
      enable = true;
      package = cix;
    };
    virtualisation.writableStoreUseTmpfs = false;
  };
in
{
  inherit api compose composeFile crashingApi db disturbingSystemctl job lease moduleConfig node nodeWith slowApi timerComposeFile trackedComposeFile;
}
