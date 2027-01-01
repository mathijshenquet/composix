{ pkgs, cix }:

# CIP-115 §3.6: POSIX (/dev/shm) and System V shared memory are private by
# default. Services that name the same `shm.group` share both, and nothing
# else: not /tmp, not the network, not process ids. `SHM` works under the
# service's own user.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  probe = pkgs.writeText "shm-probe.py" ''
    import ctypes
    import os
    import sys
    import time

    libc = ctypes.CDLL(None, use_errno=True)
    libc.shmat.restype = ctypes.c_void_p
    KEY = 0x5ca1ab1e
    PAYLOAD = b"cix-shared-memory"

    def namespaces():
        return " ".join(kind + "=" + os.readlink("/proc/self/ns/" + kind) for kind in ("ipc", "net", "mnt"))

    if sys.argv[1] == "write":
        with open("/dev/shm/cix-probe", "wb") as handle:
            handle.write(PAYLOAD)
        with open("/tmp/cix-probe", "wb") as handle:
            handle.write(PAYLOAD)
        ident = libc.shmget(KEY, 4096, 0o1000 | 0o666)
        if ident < 0:
            print("shm-probe sysv-write errno=" + str(ctypes.get_errno()), flush=True)
            sys.exit(3)
        ctypes.memmove(libc.shmat(ident, None, 0), PAYLOAD + b"\0", len(PAYLOAD) + 1)
        print("shm-probe wrote pid=" + str(os.getpid()) + " " + namespaces(), flush=True)
        while True:
            time.sleep(60)

    while True:
        # The usual "create or attach" open: with fs.protected_regular=2 the kernel refuses
        # O_CREAT on another user's file in a sticky group-writable directory.
        try:
            descriptor = os.open("/dev/shm/cix-probe", os.O_RDWR | os.O_CREAT, 0o666)
            with os.fdopen(descriptor, "rb") as handle:
                posix = handle.read().decode() or "missing-empty"
        except OSError as error:
            posix = "missing-" + str(error.errno)
        ident = libc.shmget(KEY, 0, 0)
        sysv = ctypes.string_at(libc.shmat(ident, None, 0)).decode() if ident >= 0 else "missing-" + str(ctypes.get_errno())
        tmp = "seen" if os.path.exists("/tmp/cix-probe") else "absent"
        print("shm-probe read posix=" + posix + " sysv=" + sysv + " tmp=" + tmp + " pid=" + str(os.getpid()) + " " + namespaces(), flush=True)
        time.sleep(1)
  '';
  item = role: shm: pkgs.runCommand "scenario-shm-${role}" { } ''
    mkdir -p "$out/opt/shm"
    cp ${probe} "$out/opt/shm/probe.py"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/shm/probe.py","${role}"],"mounts":["/opt/shm"]${shm}}
    EOF
  '';
  # The writer declares SHM, so the strangers also prove that SHM works under a DynamicUser.
  writer = item "write" '',"shm":"8M"'';
  reader = item "read" "";
  compose = pkgs.writeText "scenario-shm.json" ''
    {
      "cixCompose": 1,
      "name": "shm",
      "children": {
        "writer": { "item": "scenario-shm-writer:v1" },
        "reader": { "item": "scenario-shm-reader:v1" },
        "publisher": { "item": "scenario-shm-writer:v1", "shm": { "group": "bus", "size": "16M" } },
        "subscriber": { "item": "scenario-shm-reader:v1", "shm": { "group": "bus" } }
      }
    }
  '';
in
# Level 2 refuses O_CREAT on another user's file in a sticky group-writable directory.
scenario.nodeWith { boot.kernel.sysctl."fs.protected_regular" = 2; } ''
  env = "CIX_STATE_DIR=/var/lib/cix-index "

  def fields(line):
      return dict(part.split("=", 1) for part in line.split()[2:] if "=" in part)

  def wrote(unit):
      machine.wait_until_succeeds(f"journalctl -u {unit} --no-pager -o cat | grep -q '^shm-probe wrote'", timeout=60)
      line = machine.succeed(f"journalctl -u {unit} --no-pager -o cat | grep '^shm-probe wrote' | tail -1")
      print(unit + ": " + line.strip())
      return fields(line)

  def read_after_write(unit):
      # A reader line printed after both writers wrote; readers print every second.
      machine.succeed("sleep 3")
      line = machine.succeed(f"journalctl -u {unit} --no-pager -o cat | grep '^shm-probe read' | tail -1")
      print(unit + ": " + line.strip())
      return fields(line)

  machine.succeed(env + "cix tag $(nix store add-path ${writer}) scenario-shm-writer:v1")
  machine.succeed(env + "cix tag $(nix store add-path ${reader}) scenario-shm-reader:v1")
  machine.succeed("cp ${compose} /tmp/scenario/compose.json")
  machine.succeed(env + "cix up /tmp/scenario/compose.json")

  stranger = wrote("cix-shm-writer.service")
  member = wrote("cix-shm-publisher.service")

  with subtest("two strangers share neither kind of shared memory"):
      seen = read_after_write("cix-shm-reader.service")
      assert seen["posix"].startswith("missing-"), seen
      assert seen["sysv"].startswith("missing-"), seen
      assert seen["ipc"] != stranger["ipc"], (seen, stranger)

  with subtest("two members of one group share both kinds"):
      seen = read_after_write("cix-shm-subscriber.service")
      assert seen["posix"] == "cix-shared-memory", seen
      assert seen["sysv"] == "cix-shared-memory", seen
      assert seen["ipc"] == member["ipc"], (seen, member)

  with subtest("and nothing else: not /tmp, not the network, not process ids"):
      assert seen["tmp"] == "absent", seen
      assert seen["net"] != member["net"], (seen, member)
      assert seen["mnt"] != member["mnt"], (seen, member)
      assert seen["pid"] == "1" and member["pid"] == "1", (seen, member)

  with subtest("the host sees none of it"):
      machine.fail("test -e /dev/shm/cix-probe")
      machine.fail("${pkgs.util-linux}/bin/ipcs -m | grep -qi 0x5ca1ab1e")

  with subtest("SHM works under the service's own user and keeps its size"):
      machine.succeed("systemctl show cix-shm-writer.service --property=DynamicUser --value | grep -qx yes")
      pid = machine.succeed("systemctl show cix-shm-writer.service --property=MainPID --value").strip()
      machine.succeed(f"grep -E ' /dev/shm .*[ ,]size=(8192k|8M)(,|$)' /proc/{pid}/mountinfo")

  machine.succeed(env + "cix down shm")
  machine.fail("test -e /run/cix-compose/shm/ipc/bus")
''
