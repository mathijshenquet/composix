# Can a holder unit give a group of services one System V IPC namespace? Prints PROBE lines, asserts nothing (cips/accepted/0115-host-lifecycle.md §3.6).
# nix build --impure --no-link -L -f .dev/probes/shm-ipc-holder.nix    (about 1 min, needs KVM)
let
  flake = builtins.getFlake "git+file://${toString ../..}";
  pkgs = flake.inputs.nixpkgs.legacyPackages.x86_64-linux;
  python = pkgs.python3;
  # Writes or reads one System V segment under a fixed key with ctypes.
  sysv = pkgs.writeText "sysv.py" ''
    import ctypes, sys
    libc = ctypes.CDLL(None, use_errno=True)
    libc.shmat.restype = ctypes.c_void_p
    key, mode = 0x5ca1ab1e, sys.argv[1]
    flags = 0o1000 | 0o666 if mode == "write" else 0
    ident = libc.shmget(key, 4096, flags)
    if ident < 0:
        print("sysv-" + mode + " shmget errno=" + str(ctypes.get_errno()), flush=True)
        sys.exit(3)
    address = libc.shmat(ident, None, 0)
    if mode == "write":
        ctypes.memmove(address, b"sysv-shared\0", 12)
        print("sysv-write ok", flush=True)
    else:
        print("sysv-read " + ctypes.string_at(address).decode(), flush=True)
  '';
  run = props: mode: "systemd-run --wait --pipe --quiet --collect -p DynamicUser=yes ${props} -- ${python}/bin/python3 ${sysv} ${mode} 2>&1";
in
pkgs.testers.runNixOSTest {
  name = "shm-ipc-holder-probe";
  nodes.machine = { ... }: {
    environment.systemPackages = [ pkgs.util-linux ];
    system.stateVersion = "24.11";
    systemd.services.ipc-holder = {
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${pkgs.bash}/bin/sh -ec '${pkgs.coreutils}/bin/mkdir -p /run/cix-ipc; ${pkgs.coreutils}/bin/touch /run/cix-ipc/bus; ${pkgs.util-linux}/bin/unshare --ipc=/run/cix-ipc/bus ${pkgs.coreutils}/bin/true'";
        ExecStop = "${pkgs.bash}/bin/sh -ec '${pkgs.util-linux}/bin/umount /run/cix-ipc/bus; ${pkgs.coreutils}/bin/rm -f /run/cix-ipc/bus'";
      };
    };
  };
  testScript = ''
    def probe(label, command):
        status, output = machine.execute(command)
        print("PROBE " + label + " exit=" + str(status) + " :: " + output.strip().replace("\n", " | "))
    start_all()
    machine.wait_for_unit("multi-user.target")
    probe("systemd", "systemctl --version | head -1")
    machine.succeed("systemctl start ipc-holder.service")
    probe("holder-mount", "findmnt -no SOURCE,FSTYPE /run/cix-ipc/bus; readlink /proc/1/ns/ipc")
    probe("1-member-write", "${run "-p IPCNamespacePath=/run/cix-ipc/bus" "write"}")
    probe("2-member-read", "${run "-p IPCNamespacePath=/run/cix-ipc/bus" "read"}")
    probe("3-member-read-privateusers", "${run "-p IPCNamespacePath=/run/cix-ipc/bus -p PrivateUsers=yes" "read"}")
    probe("4-host-read", "${python}/bin/python3 ${sysv} read 2>&1")
    probe("5-stranger-write", "${run "-p PrivateIPC=yes" "write"}")
    probe("6-stranger-read", "${run "-p PrivateIPC=yes" "read"}")
    probe("7-default-write", "${run "" "write"}")
    probe("8-default-read-other", "${run "" "read"}")
    probe("9-member-ipcs", "systemd-run --wait --pipe --quiet --collect -p IPCNamespacePath=/run/cix-ipc/bus -- ${pkgs.util-linux}/bin/ipcs -m 2>&1")
    machine.succeed("systemctl restart ipc-holder.service")
    probe("10-after-holder-restart-read", "${run "-p IPCNamespacePath=/run/cix-ipc/bus" "read"}")
    probe("11-ipc-ns-file-nsfs", "stat -f -c %T /run/cix-ipc/bus")
  '';
}
