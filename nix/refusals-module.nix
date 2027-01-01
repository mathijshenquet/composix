# NixOS module for `cix-refusals.service` (CIP-115 §3.4).
# Designed to be imported from `nix/module.nix` via a single `imports = [ ./refusals-module.nix ];`
# line so it is on by default whenever `services.cix.enable = true`, with an opt-out toggle.
{ config, lib, pkgs, ... }:

let
  # When imported alongside `nix/module.nix`, follows `services.cix.enable`.
  # When imported standalone (e.g. in tests), defaults to enabled.
  cixEnabled = lib.attrByPath [ "services" "cix" "enable" ] true config;
  cfg = config.services.cix.refusals;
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

    package = lib.mkOption {
      type = lib.types.package;
      default = lib.attrByPath [ "services" "cix" "package" ] pkgs.cix config;
      defaultText = lib.literalExpression "config.services.cix.package";
      description = "cix package providing the internal refusals helper.";
    };
  };

  config = lib.mkIf (cixEnabled && cfg.enable) {
    systemd.services.cix-refusals = {
      description = "Log cgroup BPF bind refusals (normally SocketBindDeny=) to service journals";
      wantedBy = [ "multi-user.target" ];
      after = [ "systemd-journald.socket" ];

      serviceConfig = {
        Type = "notify";
        ExecStart = "${cfg.package}/bin/cix refusals-helper";
        Restart = "on-failure";
        RestartSec = "5s";
        # Exit 78 (EX_CONFIG) means the running kernel cannot run the fexit hook
        # (no BTF, missing symbol, or ftrace disabled): stay down without looping.
        RestartPreventExitStatus = [ 78 ];

        # UID 0 is required so systemd-journald trusts OBJECT_SYSTEMD_UNIT= for `journalctl -u`.
        User = "root";
        CapabilityBoundingSet = [ "CAP_BPF" "CAP_PERFMON" ];
        AmbientCapabilities = [ "CAP_BPF" "CAP_PERFMON" ];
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
