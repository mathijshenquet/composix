{ pkgs, cix }:

# CIP-115 §3.2: every activation ends on `active` and on the units that really
# run. Checks that run side by side:
# - restart: what changed restarts even while the composite is still starting,
#   a unit that is not up fails the up, and a new member of an edge alone does
#   not restart the others;
# - repair: a command after a killed one returns to `active`, prune and the
#   garbage collector keep what may run, the host lock is not held while a
#   person answers, and units from the old layout in /etc are refused;
# - history: rollback follows the versions that were active, whatever the
#   history file or the Nix profile holds;
# - stopped: units that are inactive for another reason than an operator
#   (a killed down, a failed boot, a service that exited) run after an up;
# - power: a power cut after an up does not leave `active` on empty files.
let
  scenario = import ./lib.nix { inherit pkgs cix; };
  # Serves only after 20 s; its readiness probe passes then. The declared port
  # lets the probe reach loopback.
  warming = port: pkgs.runCommand "scenario-api-warm-${port}" { } ''
    mkdir -p "$out"
    cp -r ${scenario.api "warm"}/opt "$out/opt"
    chmod -R u+w "$out/opt"
    sed -i '1i import time; time.sleep(20)' "$out/opt/scenario/api.py"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","opt/scenario/api.py"],"mounts":["/opt/scenario"],"env":{"MESSAGE":{"default":"warm"}},"ports":{"aux":{"value":2${builtins.substring 1 4 port},"protocol":"tcp"}},"listeners":{"http":{"type":"stream"}},"dirs":{"state":["/var/lib/api"],"run":["/run/api"]},"readiness":{"type":"http","target":"http://127.0.0.1:${port}/","timeout":"90s"}}
    EOF
  '';
  # `extra` adds a second consumer of the edge: its item and its port.
  compose = name: port: item: extra: pkgs.writeText "activation-${name}.json" (builtins.toJSON {
    cixCompose = 1;
    inherit name;
    children = {
      api = { inherit item; bind.http = "127.0.0.1:${port}"; };
      db = { item = "scenario-db:v1"; };
    } // pkgs.lib.optionalAttrs (extra != null) {
      extra = { item = extra.item; bind.http = "127.0.0.1:${extra.port}"; };
    };
    edges.database = {
      producer = { child = "db"; path = "/run/db"; };
      consumers = { api = { }; } // pkgs.lib.optionalAttrs (extra != null) { extra = { }; };
    };
  });
  warmPorts = { a = "18101"; b = "18102"; d = "18104"; g = "18107"; };
  files = {
    a-warm = compose "a" "18101" "warm:a" null;
    a-v2 = compose "a" "18101" "scenario-api:v2" null;
    b-warm = compose "b" "18102" "warm:b" null;
    b-v2 = compose "b" "18102" "scenario-api:v2" null;
    c-v1 = compose "c" "18103" "scenario-api:v1" null;
    c-busy = compose "c" "18199" "scenario-api:v2" null;
    d-v1 = compose "d" "18104" "scenario-api:v1" null;
    d-warm = compose "d" "18104" "warm:d" null;
    d-extra = compose "d" "18104" "scenario-api:v1" { item = "scenario-api:v1"; port = "18114"; };
    e-v1 = compose "e" "18105" "scenario-api:v1" null;
    e-v2 = compose "e" "18105" "scenario-api:v2" null;
    e-broken = compose "e" "18105" "scenario-api:broken" null;
    f-v1 = compose "f" "18106" "scenario-api:v1" null;
    f-v2 = compose "f" "18106" "scenario-api:v2" null;
    g-v1 = compose "g" "18107" "scenario-api:v1" null;
    g-warm = compose "g" "18107" "warm:g" null;
    h-v1 = compose "h" "18108" "scenario-api:v1" null;
    h-v2 = compose "h" "18108" "scenario-api:v2" null;
    i-v1 = compose "i" "18109" "scenario-api:v1" null;
    j-v1 = compose "j" "18110" "scenario-api:v1" null;
    j-extra = compose "j" "18110" "scenario-api:v1" { item = "scenario-api:broken"; port = "18120"; };
    k-v1 = compose "k" "18111" "scenario-api:v1" null;
    k-broken = compose "k" "18111" "scenario-api:v2" { item = "scenario-api:broken"; port = "18121"; };
    q-v1 = compose "q" "18131" "scenario-api:v1" null;
    q-v2 = compose "q" "18131" "scenario-api:v2" null;
    q-v3 = compose "q" "28131" "scenario-api:v1" null;
    r-v1 = compose "r" "18132" "scenario-api:v1" null;
    r-v2 = compose "r" "18132" "scenario-api:v2" null;
    r-v3 = compose "r" "28132" "scenario-api:v1" null;
    p-v1 = compose "p" "18133" "scenario-api:v1" null;
    p-v2 = compose "p" "18133" "scenario-api:v2" null;
    p-v3 = compose "p" "28133" "scenario-api:v1" null;
    t-v1 = compose "t" "18134" "scenario-api:v1" null;
    t-v2 = compose "t" "18134" "scenario-api:v2" null;
    t-v3 = compose "t" "28134" "scenario-api:v1" null;
    u-v1 = compose "u" "18135" "scenario-api:v1" null;
    u-v2 = compose "u" "18135" "scenario-api:v2" null;
    u-v3 = compose "u" "28135" "scenario-api:v1" null;
    r-v0 = compose "r" "18142" "scenario-api:v2" null;
    y-v1 = compose "y" "18151" "scenario-api:v1" null;
    y-v2 = compose "y" "18151" "scenario-api:v2" null;
    m-v1 = compose "m" "18152" "scenario-api:v1" null;
    x-v1 = compose "x" "18153" "scenario-api:v1" { item = "scenario-done:v1"; port = "18163"; };
    x-v2 = compose "x" "18153" "scenario-api:v1" { item = "scenario-api:v2"; port = "18163"; };
    pod-v1 = pkgs.writeText "activation-pod.json" (builtins.toJSON { cixCompose = 1; name = "pod"; network = "pod"; children.db.item = "scenario-db:v1"; });
  };
  setup = ''
    env = "CIX_STATE_DIR=/var/lib/cix-index "
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.db}) scenario-db:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v1"}) scenario-api:v1")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.api "v2"}) scenario-api:v2")
    machine.succeed(env + "cix tag $(nix store add-path ${scenario.crashingApi}) scenario-api:broken")
    ${pkgs.lib.concatStringsSep "\n" (pkgs.lib.mapAttrsToList (name: port: ''
      machine.succeed(env + "cix tag $(nix store add-path ${warming port}) warm:${name}")
    '') warmPorts)}
    ${pkgs.lib.concatStringsSep "\n" (pkgs.lib.mapAttrsToList (name: file: ''
      machine.succeed("mkdir -p /tmp/p/${name} && cp ${file} /tmp/p/${name}/compose.json")
    '') files)}

    def sh(command, timeout=200):
        status, output = machine.execute("( " + command + " ) 2>&1", timeout=timeout)
        return status, output.strip()

    def up(name):
        status, output = sh(env + "cix up /tmp/p/" + name + "/compose.json")
        print("up " + name + ": exit " + str(status) + " :: " + output.replace("\n", " | "))
        return status, output

    def serves(port, body):
        machine.wait_until_succeeds("curl --max-time 2 --fail --silent http://127.0.0.1:" + port + "/ | grep -Fx " + body, timeout=40)

    def consistent(name):
        active = machine.succeed("readlink -f /var/lib/cix-compose/" + name + "/active").strip()
        machine.succeed("test ! -e /run/cix-compose/" + name + ".json")
        machine.succeed("for link in /run/systemd/system/cix-" + name + "[-.]*; do readlink \"$link\" | grep -qF " + active + "/units/; done")
        return active

    def run(cases):
        failed = []
        for case in cases:
            try:
                case()
                print("CASE " + case.__name__ + ": ok")
            except Exception as error:
                print("CASE " + case.__name__ + ": FAILED: " + repr(error))
                failed.append(case.__name__)
        assert not failed, "failed cases: " + " ".join(failed)

    def kill_warm(name):
        sh("(" + env + "cix up /tmp/p/" + name + "-warm/compose.json > /tmp/warm.log 2>&1 &) > /dev/null 2>&1")
        machine.wait_until_succeeds("test \"$(systemctl show cix-" + name + "-api.service -p SubState --value)\" = start-post", timeout=60)
        machine.succeed("pkill -9 -f '[u]p /tmp/p/" + name + "-warm/compose.json'")
  '';

  restart = ''
    import time
    def up_while_starting():
        # An up while the composite is still starting restarts what changed.
        assert up("a-warm")[0] == 0
        machine.succeed("systemctl stop cix-a.target")
        machine.succeed(env + "cix activate a")
        machine.wait_until_succeeds("test \"$(systemctl show cix-a-api.service -p SubState --value)\" = start-post", timeout=60)
        assert up("a-v2")[0] == 0
        serves("18101", "v2:PONG")
        consistent("a")

    def up_after_killed_first_up():
        # So does the up after a killed first up.
        kill_warm("b")
        assert up("b-v2")[0] == 0
        serves("18102", "v2:PONG")
        consistent("b")

    def failed_socket():
        # A socket that fails leaves its service inactive; that is not up.
        machine.succeed("systemd-run --unit=busy ${pkgs.python3}/bin/python3 -m http.server --bind 127.0.0.1 18199")
        machine.wait_until_succeeds("curl -s http://127.0.0.1:18199/ > /dev/null")
        assert up("c-v1")[0] == 0
        one = consistent("c")
        status, output = up("c-busy")
        assert status != 0 and "cix-c-api-http.socket" in output
        serves("18103", "v1:PONG")
        assert consistent("c") == one

    def new_edge_member():
        # A new member of the edge that fails restarts neither api nor db.
        assert up("j-v1")[0] == 0
        stamps = "systemctl show -p ActiveEnterTimestampMonotonic --value cix-j-api.service cix-j-db.service"
        before = machine.succeed(stamps)
        assert up("j-extra")[0] != 0
        time.sleep(3)
        assert machine.succeed(stamps) == before
        serves("18110", "v1:PONG")

    def stopped_by_operator():
        # A service an operator stopped stays stopped when a failed up returns.
        assert up("k-v1")[0] == 0
        one = consistent("k")
        machine.succeed("systemctl stop cix-k-api.service cix-k-api-http.socket")
        assert up("k-broken")[0] != 0
        time.sleep(3)
        assert consistent("k") == one
        machine.fail("systemctl is-active cix-k-api.service")

    run([up_while_starting, up_after_killed_first_up, failed_socket, new_edge_member, stopped_by_operator])
  '';

  repair = ''
    def repair_that_fails_early():
        # A repair that fails early still returns to active, and so does the next one.
        assert up("d-v1")[0] == 0
        one = consistent("d")
        kill_warm("d")
        machine.succeed("ln -s /etc/hostname /run/systemd/system/cix-d-extra.service")
        status, output = up("d-extra")
        assert status != 0
        serves("18104", "v1:PONG")
        assert "returned to the active generation" in output
        machine.succeed("rm /run/systemd/system/cix-d-extra.service")
        assert consistent("d") == one
        assert up("d-v1")[0] == 0
        serves("18104", "v1:PONG")

    def killed_after_commit():
        # Killed after active moved, before the journal went: active still wins.
        assert up("e-v1")[0] == 0
        sh("(while ! test -e /tmp/e.json; do cp /run/cix-compose/e.json /tmp/e.part 2>/dev/null && mv /tmp/e.part /tmp/e.json; sleep 0.05; done) > /dev/null 2>&1 &")
        assert up("e-v2")[0] == 0
        two = consistent("e")
        machine.succeed("cp /tmp/e.json /run/cix-compose/e.json")
        assert up("e-broken")[0] != 0
        serves("18105", "v2:PONG")
        assert consistent("e") == two

    def prune_keeps_linked():
        # Prune and the garbage collector keep what a killed up left linked.
        assert up("g-v1")[0] == 0
        kill_warm("g")
        machine.succeed(env + "cix prune g --keep 1")
        machine.succeed("nix-collect-garbage")
        machine.succeed("test -z \"$(find /run/systemd/system -name 'cix-g*' -xtype l)\"")
        assert up("g-v1")[0] == 0
        serves("18107", "v1:PONG")
        consistent("g")

    def rollback_without_profile():
        # Rollback does not depend on the Nix profile.
        assert up("f-v1")[0] == 0
        one = consistent("f")
        assert up("f-v2")[0] == 0
        machine.succeed("nix-collect-garbage -d")
        machine.succeed(env + "cix rollback f")
        serves("18106", "v1:PONG")
        assert consistent("f") == one

    def prompt_and_host_lock():
        # A question to a person does not hold the host lock.
        assert up("i-v1")[0] == 0
        sh("(sleep 30 | " + env + "cix down i --purge > /tmp/purge.log 2>&1 &) > /dev/null 2>&1")
        machine.wait_until_succeeds("grep -q . /tmp/purge.log", timeout=20)
        status, output = sh("timeout 10 env " + env + "cix activate e")
        assert status == 0, output

    def old_layout():
        # Units the old layout linked into /etc take precedence; cix refuses and says what to run.
        assert up("h-v1")[0] == 0
        machine.succeed("mkdir /run/u && cp -a /etc/systemd/system/. /run/u/ && mount --bind /run/u /etc/systemd/system")
        machine.succeed("cp -P /run/systemd/system/cix-h* /etc/systemd/system/ && rm /run/systemd/system/cix-h* /var/lib/cix-compose/h/active && systemctl daemon-reload")
        status, output = up("h-v2")
        assert status != 0 and "/etc/systemd/system/cix-h-api.service" in output
        serves("18108", "v1:PONG")
        status, output = sh(env + "cix down h")
        assert status != 0 and "run this again: " in output
        machine.succeed(output.split("run this again: ")[1].splitlines()[0])
        assert up("h-v2")[0] == 0
        serves("18108", "v2:PONG")

    run([repair_that_fails_early, killed_after_commit, prune_keeps_linked, rollback_without_profile, prompt_and_host_lock, old_layout])
  '';

  history = ''
    def active(name):
        return machine.succeed("readlink -f /var/lib/cix-compose/" + name + "/active").strip()

    def rollback(name):
        status, output = sh(env + "cix rollback " + name)
        print("rollback " + name + ": exit " + str(status) + " :: " + output.replace("\n", " | "))
        return status

    def up_after_rollback():
        # Rollback goes to the version that was active before, also after an up.
        assert up("q-v1")[0] == 0
        one = active("q")
        assert up("q-v2")[0] == 0
        assert rollback("q") == 0
        assert up("q-v3")[0] == 0
        assert rollback("q") == 0
        assert active("q") == one

    def repeated_rollback():
        # Repeated rollback walks back through every version that was active.
        seen = []
        for version in ["r-v0", "r-v1", "r-v2", "r-v1"]:
            assert up(version)[0] == 0
            seen.append(active("r"))
        for expected in [seen[2], seen[1], seen[0]]:
            assert rollback("r") == 0
            assert active("r") == expected
        assert rollback("r") != 0

    def history_from_the_profile():
        # Without a history file, as after an upgrade, it comes from the profile once.
        assert up("p-v1")[0] == 0
        one = active("p")
        assert up("p-v2")[0] == 0
        machine.succeed("rm /var/lib/cix-compose/p/generations")
        assert rollback("p") == 0
        assert active("p") == one

    def damaged_history():
        # Lines that name no generation are skipped; nothing restarts for them.
        assert up("u-v1")[0] == 0
        assert up("u-v2")[0] == 0
        machine.succeed("printf '\\377\\376\\n/nix/store/x\\n' >> /var/lib/cix-compose/u/generations")
        since = machine.succeed("systemctl show -p ActiveEnterTimestampMonotonic --value cix-u-api.service")
        assert up("u-v2")[0] == 0
        assert machine.succeed("systemctl show -p ActiveEnterTimestampMonotonic --value cix-u-api.service") == since
        assert up("u-v3")[0] == 0
        assert rollback("u") == 0
        two = active("u")
        assert machine.succeed("grep -c MESSAGE=v2 " + two + "/units/cix-u-api.service").strip() == "1"
        # After a rollback, prune keeps what a rollback can reach.
        machine.succeed(env + "cix prune u --keep 1")
        assert machine.succeed("cat /var/lib/cix-compose/u/generations").split() == [two]
        assert rollback("u") != 0

    def profile_that_cannot_move():
        # The Nix profile is only a mirror: an up that cannot move it succeeds.
        machine.succeed("mkdir -p /nix/var/nix/profiles/cix-compose-t/x")
        status, output = up("t-v1")
        assert status == 0 and "could not point the profile" in output
        serves("18134", "v1:PONG")

    run([up_after_rollback, repeated_rollback, history_from_the_profile, damaged_history, profile_that_cannot_move])
  '';

  # A service of it that ran and exited with status 0.
  done = pkgs.runCommand "scenario-done" { } ''
    mkdir -p "$out"
    cat > "$out/cix-manifest.json" <<EOF
    {"cixManifest":0,"start":["${pkgs.python3}/bin/python3","-c","print('done')"],"listeners":{"http":{"type":"stream"}},"dirs":{"state":["/var/lib/api"],"run":["/run/api"]}}
    EOF
  '';

  stopped = ''
    machine.succeed(env + "cix tag $(nix store add-path ${done}) scenario-done:v1")

    def disturbed(arguments, act, nth):
        return sh("echo 0 > /tmp/steps-n; PATH=${scenario.disturbingSystemctl}/bin:$PATH ACT=" + act + " NTH=" + str(nth) + " " + env + "cix " + arguments)

    def settle(name):
        machine.wait_until_succeeds("test -z \"$(systemctl list-units --plain --no-legend --state=activating,deactivating 'cix-" + name + "-*')\"", timeout=60)

    def all_up(name):
        # Every service and socket of the composite runs, as after any up that succeeds.
        machine.wait_until_succeeds("for unit in $(cd /run/systemd/system && ls | grep '^cix-" + name + "-.*[.]\\(service\\|socket\\)$'); do systemctl is-active --quiet $unit || exit 1; done", timeout=30)
        consistent(name)

    def like_a_boot(name):
        machine.succeed("systemctl stop cix-" + name + ".target")
        settle(name)
        machine.succeed("rm /run/systemd/system/cix-" + name + "[-.]*; systemctl daemon-reload; systemctl reset-failed")

    def a_down_that_was_killed():
        # Units a killed down left inactive were not stopped by an operator.
        assert up("y-v1")[0] == 0
        disturbed("down y", "kill", 1)
        settle("y")
        for version in ["y-v1", "y-v1", "y-v2"]:
            assert up(version)[0] == 0
            all_up("y")
        serves("18151", "v2:PONG")

    def b_boot_that_failed_once():
        assert up("m-v1")[0] == 0
        like_a_boot("m")
        assert disturbed("activate --all", "fail", 1)[0] != 0
        assert up("m-v1")[0] == 0
        all_up("m")

    def c_namespace_that_failed_at_boot():
        assert up("pod-v1")[0] == 0
        like_a_boot("pod")
        machine.succeed("mkdir /run/systemd/system/cix-pod-netns.service.d && printf '[Service]\\nExecStartPre=/run/current-system/sw/bin/false\\n' > /run/systemd/system/cix-pod-netns.service.d/fail.conf")
        sh(env + "cix activate pod")
        settle("pod")
        machine.succeed("rm -r /run/systemd/system/cix-pod-netns.service.d && systemctl daemon-reload")
        assert up("pod-v1")[0] == 0
        all_up("pod")

    def d_service_that_exited_0():
        # A new version of a service that had exited runs before active moves.
        assert up("x-v1")[0] == 0
        machine.wait_until_succeeds("test \"$(systemctl show -p ActiveState,Result --value cix-x-extra.service | paste -sd,)\" = inactive,success", timeout=30)
        assert up("x-v2")[0] == 0
        all_up("x")
        serves("18163", "v2:PONG")

    run([a_down_that_was_killed, b_boot_that_failed_once, c_namespace_that_failed_at_boot, d_service_that_exited_0])
  '';

  power = ''
    import time
    assert up("f-v1")[0] == 0
    machine.succeed("sync")
    assert up("f-v2")[0] == 0
    two = consistent("f")
    time.sleep(8)
    machine.crash()
    machine.start()
    machine.wait_for_unit("multi-user.target")
    print(machine.succeed("journalctl -b -u cix-boot.service --no-pager"))
    machine.succeed("test \"$(systemctl show -p Result --value cix-boot.service)\" = success")
    serves("18106", "v2:PONG")
    assert consistent("f") == two
  '';
in
{
  restart = scenario.node (setup + restart);
  repair = scenario.node (setup + repair);
  history = scenario.node (setup + history);
  stopped = scenario.nodeWith { networking.useNetworkd = true; } (setup + stopped);
  power = scenario.nodeWith scenario.moduleConfig (setup + power);
}
