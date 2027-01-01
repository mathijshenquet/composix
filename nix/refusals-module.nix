# `cix-refusals.service` (CIP-115 §3.4), part of `nix/module.nix`: on with `services.cix.enable`.
{ config, lib, ... }:

let
  cfg = config.services.cix;
in
{
  options.services.cix.refusals = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Log binds refused by cgroup BPF programs (normally systemd SocketBindDeny=)
        to the refusing service's journal so `journalctl -u` and `cix logs` display them.
        Requires Linux 6.7+ with BTF and `kernel.ftrace_enabled=1` (x86_64 tested, aarch64 untested).
      '';
    };
  };

  config = lib.mkIf (cfg.enable && cfg.refusals.enable) {
    systemd.services.cix-refusals = {
      description = "Log cgroup BPF bind refusals (normally SocketBindDeny=) to service journals";
      wantedBy = [ "multi-user.target" ];
      after = [ "systemd-journald.socket" ];

      serviceConfig = {
        Type = "exec";
        SuccessExitStatus = [ 78 ];
        ExecStart = "${cfg.package}/bin/cix refusals-helper";
        Restart = "on-failure";
        RestartSec = "5s";
        # Exit 78 (EX_CONFIG) means the running kernel cannot run the fexit hook
        # (no BTF, missing symbol, or ftrace disabled): stay down without looping.
        RestartPreventExitStatus = [ 78 ];

        # UID 0 is required so systemd-journald trusts OBJECT_SYSTEMD_UNIT= for `journalctl -u`.
        User = "root";
        CapabilityBoundingSet = [ "CAP_BPF" "CAP_PERFMON" ];
        NoNewPrivileges = true;

        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        PrivateNetwork = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        RestrictAddressFamilies = [ "AF_UNIX" ];
        SystemCallArchitectures = "native";
        UMask = "0077";
      };
    };
  };
}
