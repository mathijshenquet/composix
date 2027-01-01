{ pkgs, cix }:

# A service that is controlled over a unix socket: by the members of one group and by one named
# service, and by nobody else. The operator owns the directory of the socket, so its group and mode
# are ordinary host configuration.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  program = pkgs.writeText "control.py" ''
    import os
    import signal
    import socket
    import sys

    path = "/run/control/socket"
    if sys.argv[1] == "serve":
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
        if os.path.exists(path):
            os.unlink(path)
        server = socket.socket(socket.AF_UNIX)
        server.bind(path)
        os.chmod(path, 0o660)
        server.listen()
        value = "unset"
        while True:
            client, _ = server.accept()
            with client:
                value = client.recv(100).decode() or value
                client.sendall(("value " + value).encode())
    with socket.socket(socket.AF_UNIX) as client:
        try:
            client.connect(sys.argv[2] if len(sys.argv) > 2 else path)
            client.sendall(sys.argv[1].encode())
            print("answer: " + client.recv(100).decode(), flush=True)
        except OSError as error:
            print("refused: " + type(error).__name__, flush=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    if len(sys.argv) < 3:
        signal.pause()
  '';
  item = name: argument: dirs: pkgs.runCommand "scenario-control-${name}" { } ''
    install -D -m 644 ${program} "$out/opt/control.py"
    cat > "$out/cix-manifest.json" <<'JSON'
    ${builtins.toJSON {
      cixManifest = 0;
      start = [ "${pkgs.python3}/bin/python3" "opt/control.py" argument ];
      mounts = [ "/opt" ];
      inherit dirs;
    }}
    JSON
  '';
  items = {
    server = item "server" "serve" { run = [ "/run/control" ]; };
    console = item "console" "from-the-console" { };
    stranger = item "stranger" "from-a-stranger" { };
  };
  directory = { "/run/control" = { host = "/run/control-server"; }; };
  compose = pkgs.writeText "scenario-control.json" (builtins.toJSON {
    cixCompose = 1;
    name = "control";
    children = pkgs.lib.mapAttrs (name: _: {
      item = "scenario-control-${name}:v1";
      identity = "control-${name}";
      dirs = directory;
    }) items;
  });
in
scenario.nodeWith {
  imports = [ scenario.moduleConfig ];
  # cix runs an identity with the group of the same name.
  users.groups = { control-operators = { }; control-server = { }; control-console = { }; control-stranger = { }; };
  users.users = {
    control-server = { isSystemUser = true; group = "control-server"; };
    control-console = { isSystemUser = true; group = "control-console"; extraGroups = [ "control-operators" ]; };
    control-stranger = { isSystemUser = true; group = "control-stranger"; };
    operator = { isNormalUser = true; extraGroups = [ "control-operators" ]; };
    visitor.isNormalUser = true;
  };
  systemd.tmpfiles.rules = [ "d /run/control-server 2750 control-server control-operators" ];
} ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  for name, path in [${pkgs.lib.concatStringsSep ", " (pkgs.lib.mapAttrsToList (name: path: ''("${name}", "${path}")'') items)}]:
      machine.succeed(env + "cix tag $(nix store add-path " + path + f") scenario-control-{name}:v1")
  machine.succeed("cp ${compose} /tmp/scenario/control.json")

  def ask(user, word):
      return machine.succeed(f"su {user} -s /bin/sh -c '${pkgs.python3}/bin/python3 ${program} {word} /run/control-server/socket'").strip()

  def last(service):
      unit = f"cix-control-{service}.service"
      invocation = machine.succeed(f"systemctl show {unit} -p InvocationID --value").strip()
      read = f"journalctl --no-pager -o cat _SYSTEMD_INVOCATION_ID={invocation} | grep -E '^(answer|refused)'"
      machine.wait_until_succeeds(read, timeout=60)
      return machine.succeed(read).strip()

  def check():
      machine.wait_until_succeeds("test -S /run/control-server/socket", timeout=60)
      assert ask("operator", "from-an-operator") == "answer: value from-an-operator"
      assert ask("visitor", "from-a-visitor") == "refused: PermissionError"
      machine.succeed("systemctl restart cix-control-stranger cix-control-console")
      assert last("stranger") == "refused: PermissionError", last("stranger")
      assert last("console") == "answer: value from-the-console", last("console")

  for flag in ["", "--closed-root "]:
      with subtest("one group and one named service reach the socket " + flag):
          machine.succeed(env + "cix up " + flag + "/tmp/scenario/control.json")
          check()

  with subtest("the same after a reboot"):
      machine.shutdown()
      machine.start()
      machine.wait_for_unit("multi-user.target")
      check()
''
