{ pkgs, cix }:

# CIP-115 §3.4: `egress` outside a pod uses the host network. TCP, UDP and DNS
# out work, only declared ports can be bound, and loopback and the pods'
# address range are closed. DNS goes to the uplink resolver; when the host's
# only resolver is on loopback, cix asks for `CLAIM loopback`, which opens
# loopback.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  probe = pkgs.writeText "egress-probe.py" ''
    import os
    import socket
    import struct
    import time

    def report(label, action):
        try:
            print("egress-probe " + label + " " + action(), flush=True)
        except OSError as error:
            print("egress-probe " + label + " refused errno=" + str(error.errno) + " " + str(error), flush=True)

    def tcp_out():
        with socket.create_connection(("10.99.0.1", 7000), timeout=5) as connection:
            connection.sendall(b"ping")
            return "ok " + connection.recv(64).decode()

    def udp_out():
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as datagram:
            datagram.settimeout(5)
            datagram.sendto(b"ping", ("10.99.0.1", 7001))
            return "ok " + datagram.recv(64).decode()

    def dns():
        nameserver = next(
            line.split()[1]
            for line in open("/etc/resolv.conf", encoding="utf-8")
            if line.startswith("nameserver")
        )
        name = b"".join(bytes([len(part)]) + part for part in b"egress-target.test".split(b".")) + b"\0"
        query = struct.pack(">HHHHHH", 0x1234, 0x0100, 1, 0, 0, 0) + name + struct.pack(">HH", 1, 1)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as datagram:
            datagram.settimeout(5)
            datagram.sendto(query, (nameserver, 53))
            answer = datagram.recv(512)
        return "ok " + nameserver + " " + socket.inet_ntoa(answer[-4:])

    def lookup():
        return "ok " + socket.getaddrinfo("egress-target.test", 7000, socket.AF_INET)[0][4][0]

    def bind(port):
        def action():
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
                listener.bind(("0.0.0.0", port))
                return "ok"
        return action

    def loopback():
        with socket.create_connection(("127.0.0.1", 7002), timeout=3) as connection:
            return "open " + connection.recv(64).decode()

    def pods():
        with socket.create_connection(("10.231.0.1", 7003), timeout=3) as connection:
            return "open " + connection.recv(64).decode()

    report("tcp-out", tcp_out)
    report("udp-out", udp_out)
    report("dns", dns)
    report("lookup", lookup)
    report("bind-declared", bind(int(os.environ["PORT"])))
    report("bind-undeclared", bind(7200))
    report("loopback", loopback)
    report("pods", pods)
    print("egress-probe done", flush=True)
    while True:
        time.sleep(60)
  '';
  client = name: claims: pkgs.runCommand "scenario-egress-${name}" { } ''
    mkdir -p "$out/opt/egress"
    cp ${probe} "$out/opt/egress/probe.py"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/egress/probe.py"],"mounts":["/opt/egress"],"env":{"PORT":{"default":"7100"}},"ports":{"bound":{"env":"PORT","protocol":"tcp"}},"claims":${claims}}
    EOF
  '';
  closed = client "closed" ''["egress"]'';
  # An APP under cix run gets the same network: it resolves through the uplink resolver and
  # exits 0 only when DNS and TCP out work.
  app = pkgs.runCommand "scenario-egress-app" { } ''
    mkdir -p "$out/opt/egress"
    cat > "$out/opt/egress/app.py" <<'PY'
    import socket
    address = socket.getaddrinfo("egress-target.test", 7000, socket.AF_INET)[0][4][0]
    with socket.create_connection((address, 7000), timeout=5) as connection:
        print("egress-app " + address + " " + connection.recv(64).decode(), flush=True)
    PY
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"kind":"app","start":["${pkgs.python3}/bin/python3","opt/egress/app.py"],"mounts":["/opt/egress"],"claims":["egress"]}
    EOF
  '';
  open = client "open" ''["egress","loopback"]'';
  compose = pkgs.writeText "scenario-egress.json" ''
    {
      "cixCompose": 1,
      "name": "egress",
      "children": {
        "closed": { "item": "scenario-egress-closed:v1" },
        "open": { "item": "scenario-egress-open:v1", "env": { "PORT": "7101" } },
        "granted": { "item": "scenario-egress-closed:v1", "loopback": true, "env": { "PORT": "7102" } }
      }
    }
  '';
  # Host-side peers: TCP, UDP and DNS on a non-loopback address, a listener in
  # the pods' range, and a loopback-only service.
  peers = pkgs.writeText "egress-peers.py" ''
    import socket
    import struct
    import threading

    def tcp(address, reply):
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(address)
        listener.listen()
        while True:
            connection, _ = listener.accept()
            with connection:
                connection.sendall(reply)

    def udp(address):
        datagram = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        datagram.bind(address)
        while True:
            _, peer = datagram.recvfrom(64)
            datagram.sendto(b"udp-pong", peer)

    def dns(address):
        # Answers every A query with 10.99.0.1 and every other query with no answer.
        datagram = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        datagram.bind(address)
        while True:
            query, peer = datagram.recvfrom(512)
            end = 12
            while query[end]:
                end += query[end] + 1
            end += 5
            question = query[12:end]
            wanted = struct.unpack(">H", question[-4:-2])[0] == 1
            header = query[:2] + struct.pack(">HHHHH", 0x8180, 1, int(wanted), 0, 0)
            answer = struct.pack(">HHHIH", 0xC00C, 1, 1, 60, 4) + socket.inet_aton("10.99.0.1")
            datagram.sendto(header + question + (answer if wanted else b""), peer)

    threading.Thread(target=tcp, args=(("10.99.0.1", 7000), b"tcp-pong"), daemon=True).start()
    threading.Thread(target=udp, args=(("10.99.0.1", 7001),), daemon=True).start()
    threading.Thread(target=dns, args=(("10.99.0.1", 53),), daemon=True).start()
    threading.Thread(target=tcp, args=(("10.231.0.1", 7003), b"pod-secret"), daemon=True).start()
    tcp(("127.0.0.1", 7002), b"loopback-secret")
  '';
in
scenario.nodeWith {
  services.resolved.enable = true;
  networking.nameservers = [ "10.99.0.1" ];
} ''
  import json
  env = "CIX_STATE_DIR=/var/lib/cix-index "

  def probe_lines(unit):
      machine.wait_until_succeeds(f"journalctl -u {unit} --no-pager | grep -q 'egress-probe done'", timeout=60)
      lines = machine.succeed(f"journalctl -u {unit} --no-pager -o cat | grep '^egress-probe '")
      print(lines)
      return {line.split()[1]: " ".join(line.split()[2:]) for line in lines.splitlines() if len(line.split()) > 2}

  machine.wait_for_unit("systemd-resolved.service")
  machine.succeed("ip link add dummy0 type dummy && ip address add 10.99.0.1/24 dev dummy0 && ip address add 10.231.0.1/16 dev dummy0 && ip link set dummy0 up")
  machine.succeed("systemd-run --unit=egress-peers ${pkgs.python3}/bin/python3 ${peers}")
  machine.wait_until_succeeds("curl --silent --max-time 2 telnet://127.0.0.1:7002 </dev/null | grep -q loopback-secret")
  machine.succeed("grep -qx 'nameserver 127.0.0.53' /etc/resolv.conf")
  machine.succeed("grep -qx 'nameserver 10.99.0.1' /run/systemd/resolve/resolv.conf")

  machine.succeed(env + "cix tag $(nix store add-path ${closed}) scenario-egress-closed:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${open}) scenario-egress-open:v1")
  machine.succeed("cp ${compose} /tmp/scenario/compose.json")
  check = machine.succeed(env + "cix compose check /tmp/scenario/compose.json 2>&1")
  print(check)
  assert "no-op" not in check, check
  assert "children.closed: egress outside a pod dials out over the host network" in check, check
  assert "children.open:" not in check, check
  assert "children.granted.loopback: LOUD capability grant" in check, check

  machine.succeed(env + "cix up /tmp/scenario/compose.json")

  with subtest("egress dials out over the host network with loopback and pods closed"):
      closed = probe_lines("cix-egress-closed.service")
      assert closed["tcp-out"] == "ok tcp-pong", closed
      assert closed["udp-out"] == "ok udp-pong", closed
      assert closed["dns"] == "ok 10.99.0.1 10.99.0.1", closed
      assert closed["lookup"] == "ok 10.99.0.1", closed
      assert closed["bind-declared"] == "ok", closed
      assert closed["bind-undeclared"].startswith("refused errno=1 "), closed
      assert closed["loopback"].startswith("refused "), closed
      assert closed["pods"].startswith("refused "), closed

  with subtest("the operator opens loopback in compose, as CLAIM loopback does"):
      granted = probe_lines("cix-egress-granted.service")
      assert granted["tcp-out"] == "ok tcp-pong", granted
      assert granted["loopback"] == "open loopback-secret", granted
      assert granted["pods"].startswith("refused "), granted
      assert granted["bind-undeclared"].startswith("refused errno=1 "), granted

  with subtest("CLAIM loopback opens loopback"):
      opened = probe_lines("cix-egress-open.service")
      assert opened["tcp-out"] == "ok tcp-pong", opened
      assert opened["loopback"] == "open loopback-secret", opened
      assert opened["bind-undeclared"].startswith("refused errno=1 "), opened
      assert opened["pods"].startswith("refused "), opened

  with subtest("cix ps --json says which version runs, since when, and what it may do"):
      rows = {row["unit"]: row for row in json.loads(machine.succeed("cix ps --json"))}
      def row(name):
          return rows[f"cix-egress-{name}.service"]
      assert [row(name)["claims"] for name in ["closed", "granted", "open"]] == [["egress"], ["egress", "loopback"], ["egress", "loopback"]], rows
      assert [row(name)["binds"] for name in ["closed", "granted", "open"]] == [["tcp:7100"], ["tcp:7102"], ["tcp:7101"]], rows
      assert row("open")["item"].endswith("-scenario-egress-open") and row("closed")["item"] == row("granted")["item"], rows
      before = row("closed")
      assert before["restarts"] == 0 and before["since"] <= machine.succeed("date -u +%Y-%m-%dT%H:%M:%SZ").strip(), before
      assert rows["cix-egress.target"]["claims"] is None and rows["cix-egress.target"]["item"] is None, rows
      machine.succeed("systemctl kill --signal=SIGKILL cix-egress-closed.service")
      def restarted(_):
          after = [row for row in json.loads(machine.succeed("cix ps --json")) if row["unit"] == before["unit"]][0]
          return after["restarts"] == 1 and after["state"] == "active/running" and after["since"] > before["since"]
      retry(restarted, timeout_seconds=30)

  machine.succeed(env + "cix down egress")

  with subtest("cix run --detach gives egress the same network"):
      closed_item = machine.succeed("nix-store --add ${closed}").strip()
      open_item = machine.succeed("nix-store --add ${open}").strip()
      unit = machine.succeed(f"cix run {closed_item} --detach").strip()
      ran = probe_lines(unit)
      assert ran["tcp-out"] == "ok tcp-pong", ran
      assert ran["dns"] == "ok 10.99.0.1 10.99.0.1", ran
      assert ran["loopback"].startswith("refused "), ran
      assert ran["pods"].startswith("refused "), ran
      machine.succeed(f"systemctl stop {unit}")

  with subtest("an app under cix run resolves through the uplink resolver"):
      app_item = machine.succeed("nix-store --add ${app}").strip()
      ran = machine.succeed(f"cix run {app_item} 2>&1")
      print(ran)
      assert "egress-app 10.99.0.1 tcp-pong" in ran.splitlines(), ran

  with subtest("a resolver only on loopback makes cix ask for CLAIM loopback"):
      machine.succeed("echo 'nameserver 127.0.0.1' > /tmp/loopback-resolv.conf")
      machine.succeed("mount --bind /tmp/loopback-resolv.conf /run/systemd/resolve/resolv.conf")
      refused = machine.fail(f"cix run {closed_item} --detach 2>&1")
      assert "declare CLAIM loopback in the item" in machine.fail(f"cix run {app_item} 2>&1")
      print(refused)
      assert "declare CLAIM loopback in the item or give the service \"loopback\": true in compose" in refused, refused
      unit = machine.succeed(f"cix run {open_item} --detach").strip()
      assert probe_lines(unit)["loopback"] == "open loopback-secret"
      machine.succeed(f"systemctl stop {unit}")
      machine.succeed("umount /run/systemd/resolve/resolv.conf")
''
