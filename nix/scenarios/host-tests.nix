{ pkgs, cixSource }:

# The host tests of cix-compose (crates/cix-compose/src/host_tests.rs) as root in a VM,
# against the fake tools of nix/host-tests. scripts/host-tests.sh runs the same tests on a
# development host.
let
  tests = pkgs.rustPlatform.buildRustPackage {
    pname = "cix-compose-tests";
    version = "0.1.0";
    src = cixSource;
    cargoLock.lockFile = ../../Cargo.lock;
    nativeBuildInputs = [ pkgs.jq ];
    doCheck = false;
    buildPhase = ''
      runHook preBuild
      cargo test --offline -p cix-compose --lib --no-run --message-format=json > "$NIX_BUILD_TOP/build.json"
      runHook postBuild
    '';
    installPhase = ''
      install -Dm755 "$(jq -r 'select(.executable != null and .target.kind == ["lib"]) | .executable' "$NIX_BUILD_TOP/build.json")" "$out/bin/cix-compose-tests"
    '';
  };
in
pkgs.testers.runNixOSTest {
  name = "scenario-host-tests";
  nodes.machine = { ... }: {
    environment.systemPackages = [ pkgs.python3 ];
    system.stateVersion = "24.11";
  };
  testScript = ''
    start_all()
    machine.wait_for_unit("multi-user.target")
    # The tests write generations of their own into /nix/store, which the VM mounts read-only.
    print(machine.succeed(
        "unshare --mount sh -c 'mount -o remount,bind,rw /nix/store && "
        "PATH=${../host-tests}:$PATH exec ${tests}/bin/cix-compose-tests --ignored --test-threads=1 host_tests::' 2>&1"
    ))
  '';
}
