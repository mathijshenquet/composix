# Installs cix and `cix-boot.service`, which starts every composite that has an
# active generation at boot (CIP-115). Composites update without a NixOS switch.
{ config, lib, ... }:

let
  cfg = config.services.cix;
in
{
  imports = [ ./refusals-module.nix ];

  options.services.cix = {
    enable = lib.mkEnableOption "cix, and starting the active cix composites at boot";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The cix package; it ships `cix-boot.service`.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    systemd.packages = [ cfg.package ];
    systemd.services.cix-boot = {
      wantedBy = [ "multi-user.target" ];
      # A switch that updates cix would otherwise start again what an operator
      # stopped, or what exited.
      restartIfChanged = false;
    };
  };
}
