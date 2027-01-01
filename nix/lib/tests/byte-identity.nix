{
  pkgs,
  cix,
  project,
  nixpkgsSource,
}:

let
  offline = import ../../offline-cix.nix { inherit pkgs cix nixpkgsSource; };
  offlinePath = "${offline.nix}/bin:/run/current-system/sw/bin";
  cixfileLib = import ../default.nix;
  assemblyBuild = cixfileLib.buildCixfile {
    src = ./fixtures/assembly;
    item = "assembly";
  };
  builderBuild = cixfileLib.buildCixfile {
    src = ./fixtures/builder;
    item = "builder";
  };
in
pkgs.testers.runNixOSTest {
  name = "build-cixfile-byte-identity";

  nodes.machine = { ... }: {
    environment.systemPackages = [ cix pkgs.jq pkgs.nix pkgs.sqlite ];
    environment.etc."cip94-project".source = project;
    environment.etc."cip94-nixpkgs".source = nixpkgsSource;
    nix.settings.experimental-features = [ "nix-command" "flakes" ];
    system.extraDependencies = builderBuild.cip94FetchInputDerivations ++ [
      assemblyBuild
      pkgs.bash
      pkgs.bubblewrap
      pkgs.coreutils
      pkgs.patchelf
      pkgs.proot
      pkgs.stdenvNoCC
    ];
    virtualisation.cores = 4;
    virtualisation.memorySize = 3072;
    system.stateVersion = "24.11";
  };

  testScript = ''
    start_all()
    machine.succeed("mkdir -p /var/lib/cix-index /var/lib/cix-workspaces /tmp/cip94")
    machine.succeed("${offline.setup}")

    def fixture(name):
        path = "/tmp/cip94/" + name
        machine.succeed("cp -a ${project}/nix/lib/tests/fixtures/" + name + " " + path)
        machine.succeed("chmod -R u+w " + path)
        return path

    def cold(path, item):
        command = "env CIX_STATE_DIR=/var/lib/cix-index CIX_BUILD_WORKSPACE_DIR=/var/lib/cix-workspaces ${offline.cix}/bin/cix build --cold " + path
        return machine.succeed(command + " | jq -r ." + item).strip()

    def assert_same_nar(left, right):
        left_hash = machine.succeed("nix hash path --mode nar " + left).strip()
        right_hash = machine.succeed("nix hash path --mode nar " + right).strip()
        assert left_hash == right_hash, left + " (" + left_hash + ") != " + right + " (" + right_hash + ")"

    assembly = fixture("assembly")
    assert_same_nar(cold(assembly, "assembly"), "${assemblyBuild}")

    builder = fixture("builder")
    machine.succeed("env CIX_STATE_DIR=/var/lib/cix-index CIX_BUILD_WORKSPACE_DIR=/var/lib/cix-workspaces ${offline.cix}/bin/cix build --update-lock=build " + builder)
    cold_builder = cold(builder, "builder")
    machine.succeed("sysctl -w user.max_user_namespaces=0")
    machine.succeed("test $(sysctl -n user.max_user_namespaces) = 0")
    machine.fail("runuser -u nixbld1 -- unshare --user true")
    eval_builder = machine.succeed("env PATH=${offlinePath} nix build --impure --print-out-paths --no-link --expr '(import ${project}/nix/lib/default.nix).buildCixfile { src = " + builder + "; item = \"builder\"; system = \"x86_64-linux\"; }'").strip()
    assert_same_nar(cold_builder, eval_builder)

    fhs = fixture("fhs-boundary")
    status, output = machine.execute("env PATH=${offlinePath} nix build --impure --no-link --expr '(import ${project}/nix/lib/default.nix).buildCixfile { src = " + fhs + "; item = \"fhs-boundary\"; system = \"x86_64-linux\"; }' 2>&1")
    assert status != 0
    assert "CIP-95 FHS loader surface" in output, output
  '';
}
