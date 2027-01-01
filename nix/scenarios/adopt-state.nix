{ pkgs, cix }:

# A program that ran as an ordinary unit, with its data on another file system, moves to cix and
# back again. The data stays in place and its owner changes once, by hand.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  python = pkgs.python3;
  program = pkgs.writeText "keeper.py" ''
    import fcntl
    import os
    import signal
    import sys
    import time

    state = "/var/lib/keeper"
    lock = open(state + "/lock", "a")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    with open(state + "/runs", "a") as runs:
        runs.write(sys.argv[1] + "\n")
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    while True:
        time.sleep(1)
  '';
  item = version: pkgs.runCommand "scenario-adopt-${version}" { } ''
    mkdir -p "$out/opt"
    cp ${program} "$out/opt/keeper.py"
    cat > "$out/cix-manifest.json" <<'JSON'
    {"cixManifest":0,"start":["${python}/bin/python3","opt/keeper.py","${version}"],"mounts":["/opt"],"dirs":{"state":["/var/lib/keeper"]}}
    JSON
  '';
  compose = version: pkgs.writeText "scenario-adopt-${version}.json" ''
    {
      "cixCompose": 1,
      "name": "adopt",
      "children": {
        "keeper": {
          "item": "scenario-adopt:${version}",
          "identity": "keeper",
          "dirs": {"/var/lib/keeper": {"host": "/mnt/other/keeper"}}
        }
      }
    }
  '';
in
scenario.node ''
  def old_unit(user):
      machine.succeed(
          "systemd-run --quiet --unit=keeper-old --uid=" + user + " --gid=" + user
          + " -p BindPaths=/mnt/other/keeper:/var/lib/keeper"
          + " ${python}/bin/python3 ${program} old"
      )

  def wait_for_runs(expected):
      machine.wait_until_succeeds(
          "test \"$(tr '\\n' ' ' < /mnt/other/keeper/runs)\" = '" + expected + " '", timeout=60
      )

  def untouched():
      return machine.succeed("stat -c '%i %u %g %a %Z %Y' /mnt/other/keeper /mnt/other/keeper/blocks/* | sort; sha256sum /mnt/other/keeper/blocks/*")

  machine.succeed("printf 'u before - - -\\nu keeper - - -\\n' > /tmp/users.conf; systemd-sysusers /tmp/users.conf")
  machine.succeed("truncate -s 256M /tmp/other.img; mkfs.ext4 -q /tmp/other.img; mkdir -p /mnt/other; mount -o loop /tmp/other.img /mnt/other")
  machine.succeed("mkdir -p /var/lib/keeper /mnt/other/keeper/blocks; for i in $(seq 1 20); do head -c 1M /dev/urandom > /mnt/other/keeper/blocks/$i; done")
  machine.succeed("chown -R before:before /mnt/other/keeper; chmod 0700 /mnt/other/keeper")
  for version, path in [("v1", "${item "v1"}"), ("v2", "${item "v2"}")]:
      machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix tag $(nix store add-path " + path + ") scenario-adopt:" + version)

  machine.succeed("cp ${compose "v1"} /tmp/adopt-v1.json; cp ${compose "v2"} /tmp/adopt-v2.json")

  old_unit("before")
  wait_for_runs("old")
  machine.succeed("systemctl stop keeper-old.service")

  # The one change of owner, by the operator.
  machine.succeed("chown -R keeper:keeper /mnt/other/keeper")
  before = untouched()

  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix up /tmp/adopt-v1.json")
  wait_for_runs("old v1")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix up --closed-root /tmp/adopt-v2.json")
  wait_for_runs("old v1 v2")
  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix rollback adopt")
  wait_for_runs("old v1 v2 v1")
  # A new process can open the data, and nothing was copied, changed or given another owner.
  after = untouched()
  assert before == after, before + "\n" + after
  # Without its file system the program must not start on an empty directory.
  machine.succeed("systemctl show cix-adopt-keeper.service -p RequiresMountsFor --value | grep -F /mnt/other/keeper")

  machine.succeed("CIX_STATE_DIR=/var/lib/cix-index cix down adopt --purge --yes")
  assert untouched() == before
  old_unit("keeper")
  wait_for_runs("old v1 v2 v1 old")
  machine.succeed("systemctl is-active keeper-old.service")

  # A group on the directory lets one named user read along, also what is written later.
  machine.succeed("printf 'g readers - -\\nu reader - - -\\nm reader readers\\nu stranger - - -\\n' > /tmp/readers.conf; systemd-sysusers /tmp/readers.conf")
  machine.succeed("systemctl stop keeper-old.service; chgrp readers /mnt/other/keeper; chmod 2750 /mnt/other/keeper")
  for version, runs in [("v2", "old v1 v2 v1 old v2"), ("v1", "old v1 v2 v1 old v2 v1")]:
      flag = "--closed-root " if version == "v2" else ""
      machine.succeed("rm /mnt/other/keeper/lock; CIX_STATE_DIR=/var/lib/cix-index cix up " + flag + "/tmp/adopt-" + version + ".json")
      wait_for_runs(runs)
      machine.succeed("setpriv --reuid reader --init-groups cat /mnt/other/keeper/runs /mnt/other/keeper/lock")
      machine.fail("setpriv --reuid stranger --init-groups cat /mnt/other/keeper/runs")
      machine.fail("setpriv --reuid reader --init-groups touch /mnt/other/keeper/new")
''
