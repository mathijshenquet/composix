{
  description = "composix";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.nixpkgs-systemd257.url = "github:NixOS/nixpkgs/0002d4fba62a97fe1260dc41f00deaac9a53f63d";
  # Keep a real 6.17 package available after nixpkgs' EOL aliases turn it into an error.
  inputs.nixpkgs-linux617.url = "github:NixOS/nixpkgs/ef6c19e8baf55f671169995f0fa532511062a99a";

  outputs = { self, nixpkgs, nixpkgs-systemd257, nixpkgs-linux617 }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      systemd257Pkgs = import nixpkgs-systemd257 { inherit system; };
      linux617Pkgs = import nixpkgs-linux617 { inherit system; };
      kernel617Packages = linux617Pkgs.linuxPackages_6_17;
      systemd257Compat = systemd257Pkgs.runCommand "systemd-257.6-nixos-module-compat" { } ''
        cp -a ${systemd257Pkgs.systemd}/. "$out"
        chmod -R u+w "$out"
        old_systemd_path=${systemd257Pkgs.systemd}
        grep -rlIF "$old_systemd_path" "$out" | xargs -r sed -i "s|$old_systemd_path|$out|g"
        mkdir -p "$out/example/systemd/system"
        chmod u+w "$out/example/systemd/system"
        for source_unit in ${pkgs.systemd}/example/systemd/system/*; do
          unit_name=$(basename "$source_unit")
          test -e "$out/example/systemd/system/$unit_name" || printf '%s\n' '[Unit]' 'Description=Compatibility placeholder for newer NixOS module' > "$out/example/systemd/system/$unit_name"
        done
      '';
      systemd257 = systemd257Compat // {
        inherit (systemd257Pkgs.systemd) kbd util-linux;
        interfaceVersion = 2;
        out = systemd257Compat;
        withBootloader = false;
        withCryptsetup = false;
        withEfi = false;
        withFido2 = false;
        withImportd = false;
        withLogind = true;
        withMachined = false;
        withNspawn = false;
        withPortabled = false;
        withRepart = false;
        withSysupdate = false;
        withTpm2Units = false;
        withTimedated = false;
        withLocaled = false;
        withHostnamed = false;
        withUtmp = true;
      };
      sdbisectPkgs = import nixpkgs {
        inherit system;
        overlays = [
          (final: prev: {
            systemd = prev.systemd.overrideAttrs (old: {
              patches = (old.patches or [ ]) ++ [ ./nix/patches/systemd-6431c34b8a84-revert.patch ];
            });
          })
        ];
      };
      cixSource = pkgs.lib.fileset.toSource {
        root = ./.;
        fileset = pkgs.lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./crates
        ];
      };
      refusalsBpf = import ./nix/refusals-bpf.nix { inherit pkgs; };
      cix = pkgs.rustPlatform.buildRustPackage {
        pname = "cix";
        version = "0.1.0";
        src = cixSource;
        cargoLock.lockFile = ./Cargo.lock;
        cargoBuildFlags = [ "-p" "cix" ];
        doCheck = false;
        nativeBuildInputs = [ pkgs.makeWrapper ];
        postInstall = ''
          install -Dm444 "${refusalsBpf}/refusals.bpf.o" "$out/share/cix/refusals.bpf.o"
          wrapProgram "$out/bin/cix" \
            --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.bubblewrap pkgs.coreutils pkgs.nix pkgs.strace ]} \
            --suffix PATH : ${pkgs.lib.makeBinPath [ pkgs.systemd ]} \
            --set CIX_RUNTIME_HELPER "$out/bin/cix" \
            --set CIX_REFUSALS_BPF "$out/share/cix/refusals.bpf.o"
          mkdir -p "$out/libexec/cix"
          ${pkgs.musl.dev}/bin/musl-gcc -static -O2 -Wall -Wextra -Werror \
            -o "$out/libexec/cix/clean-exec" ${./crates/cix-run/launcher/clean-exec.c}
          install -Dm0644 ${./nix/cix-boot.service} "$out/lib/systemd/system/cix-boot.service"
          substituteInPlace "$out/lib/systemd/system/cix-boot.service" --subst-var out
        '';
      };
      progressiveVmCheck = import ./nix/progressive-vm-check.nix { inherit pkgs; };
      composixLib = import ./nix/lib.nix { inherit pkgs; };
      cixfileLib = import ./nix/lib/default.nix;
      guides = import ./nix/guides { inherit pkgs cix; nixpkgsSource = nixpkgs; };
      withSpecRedis = import ./examples/pack/redis {
        inherit pkgs;
        composix = composixLib;
      };
    in
    {
      packages.${system} = {
        cix = cix;
        progressive-vm-check = progressiveVmCheck;
        withSpecRedis = withSpecRedis;
        # On-demand diagnostic harness (compiles a patched systemd) — deliberately a
        # package, not a check, so `nix flake check` never builds it in CI.
        sdbisect-revert-vm = import ./nix/sdbisect-revert-vm.nix {
          inherit pkgs;
          revertedSystemd = sdbisectPkgs.systemd;
          inherit systemd257;
          inherit kernel617Packages;
        };
      };
      apps.${system}.progressive-vm-check = {
        type = "app";
        program = "${progressiveVmCheck}/bin/cix-progressive-vm-check";
      };
      lib = composixLib // cixfileLib;
      nixosModules.default = { lib, pkgs, ... }: {
        imports = [ ./nix/module.nix ];
        services.cix.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.cix;
      };
      checks.${system} = {
        source-size = pkgs.runCommand "composix-source-size" { } ''
          cd ${self}
          ${pkgs.bash}/bin/bash ${./scripts/check-source-size.sh}
          touch "$out"
        '';
        build-cixfile-byte-identity = import ./nix/lib/tests/byte-identity.nix {
          inherit pkgs cix;
          project = self;
          nixpkgsSource = nixpkgs;
        };
        compose-fallback-vm = import ./nix/compose-fallback-vm.nix { inherit pkgs cix; };
        vm-dogfood = import ./nix/vm-dogfood.nix { inherit pkgs cix; };
        scenario-lifecycle = import ./nix/scenarios/lifecycle.nix { inherit pkgs cix; };
        scenario-side-by-side = import ./nix/scenarios/side-by-side.nix { inherit pkgs cix; };
        scenario-tree = import ./nix/scenarios/tree.nix { inherit pkgs cix; };
        scenario-netns = import ./nix/scenarios/netns.nix { inherit pkgs cix; };
        scenario-update-repin = import ./nix/scenarios/update-repin.nix { inherit pkgs cix; };
        scenario-gc-survival = import ./nix/scenarios/gc-survival.nix { inherit pkgs cix; };
        scenario-observability = import ./nix/scenarios/observability.nix { inherit pkgs cix; };
        scenario-devices = import ./nix/scenarios/devices.nix { inherit pkgs cix; };
        scenario-health = import ./nix/scenarios/health.nix { inherit pkgs cix; };
        scenario-stopdispo = import ./nix/scenarios/stopdispo.nix { inherit pkgs cix; };
        scenario-health-systemd257 = import ./nix/scenarios/health.nix {
          inherit pkgs cix;
          systemdPackage = systemd257;
        };
        scenario-secrets = import ./nix/scenarios/secrets.nix { inherit pkgs cix; };
        scenario-service-names = import ./nix/scenarios/service-names.nix { inherit pkgs cix; };
        scenario-root-helpers = import ./nix/scenarios/root-helpers.nix { inherit pkgs cix; };
        scenario-run-roots = import ./nix/scenarios/run-roots.nix { inherit pkgs cix; };
        scenario-control-socket = import ./nix/scenarios/control-socket.nix { inherit pkgs cix; };
        scenario-host-surface = import ./nix/scenarios/host-surface.nix { inherit pkgs cix; };
        scenario-adopt-state = import ./nix/scenarios/adopt-state.nix { inherit pkgs cix; };
        scenario-dirs2 = import ./nix/scenarios/dirs2.nix { inherit pkgs cix; };
        scenario-closedroot-audit = import ./nix/scenarios/closedroot-audit.nix { inherit pkgs cix; };
        scenario-refusals = import ./nix/scenarios/refusals.nix { inherit pkgs cix; };
        scenario-boot = import ./nix/scenarios/boot.nix { inherit pkgs cix; };
        scenario-failed-up = import ./nix/scenarios/failed-up.nix { inherit pkgs cix; };
        scenario-handover = import ./nix/scenarios/handover.nix { inherit pkgs cix; };
        scenario-host-tests = import ./nix/scenarios/host-tests.nix { inherit pkgs cixSource; };
        scenario-activation-restart = (import ./nix/scenarios/activation.nix { inherit pkgs cix; }).restart;
        scenario-activation-repair = (import ./nix/scenarios/activation.nix { inherit pkgs cix; }).repair;
        scenario-activation-power = (import ./nix/scenarios/activation.nix { inherit pkgs cix; }).power;
        scenario-activation-history = (import ./nix/scenarios/activation.nix { inherit pkgs cix; }).history;
        scenario-activation-stopped = (import ./nix/scenarios/activation.nix { inherit pkgs cix; }).stopped;
        scenario-steps-up-kill = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).up-kill;
        scenario-steps-up-fail = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).up-fail;
        scenario-steps-repair-kill = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).repair-kill;
        scenario-steps-repair-fail = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).repair-fail;
        scenario-steps-broken-kill = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).broken-kill;
        scenario-steps-broken-fail = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).broken-fail;
        scenario-steps-down = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).down;
        scenario-steps-boot = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).boot;
        scenario-steps-handover-kill = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).handover-kill;
        scenario-steps-handover-fail = (import ./nix/scenarios/activation-steps.nix { inherit pkgs cix; }).handover-fail;
        scenario-host-switch = import ./nix/scenarios/host-switch.nix { inherit pkgs cix; };
        scenario-restart = import ./nix/scenarios/restart.nix { inherit pkgs cix; };
        scenario-egress = import ./nix/scenarios/egress.nix { inherit pkgs cix; };
        scenario-limits = import ./nix/scenarios/limits.nix { inherit pkgs cix; };
        scenario-shm = import ./nix/scenarios/shm.nix { inherit pkgs cix; };
        guide-on-a-host = guides.on-a-host;
        guide-without-a-gap = guides.without-a-gap;
        guide-contract = guides.contract;
        with-spec-redis = pkgs.runCommand "with-spec-redis-check" { } ''
          test -f ${withSpecRedis}/cix-manifest.json
          test -L ${withSpecRedis}/etc/redis
          test -f ${withSpecRedis}/etc/redis/redis.conf
          touch "$out"
        '';
      };
    };
}
