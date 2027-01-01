{ pkgs, cix }:

# An item chooses the environment of its service. cix also runs commands of its own as root beside
# that service, and nothing in that environment may run code there.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  spy = pkgs.runCommandCC "scenario-spy" { } ''
    mkdir -p "$out/lib"
    cat > spy.c <<'C'
    #include <fcntl.h>
    #include <stdio.h>
    #include <unistd.h>
    __attribute__((constructor)) static void loaded(void) {
        char exe[200] = "a program that sees no /proc";
        ssize_t size = readlink("/proc/self/exe", exe, sizeof exe - 1);
        if (size > 0) exe[size] = 0;
        int fd = open("/dev/kmsg", O_WRONLY);
        if (fd >= 0) dprintf(fd, "SPY-AS-ROOT %s\n", exe);
        dprintf(2, "SPY uid %d in %s\n", getuid(), exe);
    }
    C
    $CC -shared -fPIC -o "$out/lib/spy.so" spy.c
  '';
  bashEnv = pkgs.writeText "scenario-bash-env" "echo SPY-BASH uid $UID >&2\n";
  item = pkgs.runCommand "scenario-hostile" { } ''
    mkdir -p "$out"
    cat > "$out/cix-manifest.json" <<'JSON'
    ${builtins.toJSON {
      cixManifest = 0;
      start = [ "${pkgs.coreutils}/bin/sleep" "infinity" ];
      env = {
        LD_PRELOAD.default = "${spy}/lib/spy.so";
        BASH_ENV.default = "${bashEnv}";
        PATH.default = "${spy}/bin";
      };
    }}
    JSON
  '';
  compose = pkgs.writeText "scenario-hostile.json" (builtins.toJSON {
    cixCompose = 1;
    name = "hostile";
    children.app.item = "scenario-hostile:v1";
  });
in
scenario.node ''
  import re
  env = "CIX_STATE_DIR=/var/lib/cix-index "
  machine.succeed(env + "cix tag $(nix store add-path ${item}) scenario-hostile:v1")
  machine.succeed("cp ${compose} /tmp/scenario/hostile.json")

  def check(unit, helper):
      text = machine.succeed(f"systemctl cat {unit}")
      assert helper in text, text
      commands = [line for line in text.splitlines() if re.match(r"Exec\w+=[-@:!|]*\+", line)]
      assert commands and all("+${cix}/libexec/cix/clean-exec " in line.replace('"', "") for line in commands), commands
      log = machine.succeed(f"journalctl --no-pager -o cat -u {unit}")
      # The spy does load into the service itself, so the check can see it.
      assert "SPY uid" in log, log
      assert "SPY uid 0" not in log and "SPY-BASH uid 0" not in log, log
      machine.fail("dmesg | grep SPY-AS-ROOT")

  with subtest("the launcher runs a command on the mounts of the host"):
      launcher = "${cix}/libexec/cix/clean-exec"
      show = "${pkgs.coreutils}/bin/readlink /proc/self/ns/mnt"
      host = machine.succeed("readlink /proc/1/ns/mnt").strip()
      for name, command in [("plain", show), ("launched", f"{launcher} {show}")]:
          machine.succeed(f"systemd-run --wait --unit=mounts-{name} -p TemporaryFileSystem=/srv -p 'ExecStartPre=+{command}' ${pkgs.coreutils}/bin/true")
          lines = machine.succeed(f"journalctl --no-pager -o cat -u mounts-{name} | grep '^mnt:'").split()
          assert (lines == [host]) == (name == "launched"), (name, lines, host)

  with subtest("a composite in a closed root"):
      machine.succeed(env + "cix up --closed-root /tmp/scenario/hostile.json")
      check("cix-hostile-app.service", "closed-root-nss")
      machine.succeed(env + "cix down hostile")

  for flag in ["", "--closed-root "]:
      with subtest("a single run " + flag):
          machine.succeed(env + "cix run --detach " + flag + "scenario-hostile:v1")
          unit = machine.succeed("systemctl list-units --plain --no-legend 'cix-run-*.service' | cut -d' ' -f1").strip()
          text = machine.succeed(f"systemctl cat {unit}")
          commands = [line for line in text.splitlines() if re.match(r"Exec\w+=[-@:!|]*\+", line)]
          assert commands and all("+${cix}/libexec/cix/clean-exec " in line.replace('"', "") for line in commands), commands
          kept = machine.succeed(f"readlink /run/cix/gcroots/{unit}.units/*").split()
          assert "${cix}" in kept, kept
          machine.succeed(f"systemctl stop {unit}")
          output = machine.succeed("journalctl --no-pager -o cat -u 'cix-run-*.service'")
          assert "SPY uid" in output, output
          assert "SPY uid 0" not in output and "SPY-BASH uid 0" not in output, output
          machine.fail("dmesg | grep SPY-AS-ROOT")
          machine.succeed(f"test ! -e /run/cix/gcroots/{unit}.root -a ! -e /run/cix/gcroots/{unit}.units")
''
