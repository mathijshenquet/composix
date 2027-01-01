# Each guide in docs/guides is run as it is written, by run.py. One machine follows the guide; the other, `feed`, plays the
# public weather service, so nothing needs the internet.
{ pkgs, cix, nixpkgsSource }:

let
  offline = import ../offline-cix.nix { inherit pkgs cix nixpkgsSource; };
  feed = pkgs.writeText "feed.py" ''
    from http.server import BaseHTTPRequestHandler, HTTPServer

    class Feed(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(open("/tmp/wind", "rb").read())

        def log_message(self, *arguments):
            pass

    HTTPServer(("", 8000), Feed).serve_forever()
  '';
  guide = name: document: pkgs.testers.runNixOSTest {
    name = "guide-${name}";
    nodes.machine = {
      imports = [ ../module.nix ];
      services.cix = { enable = true; package = cix; };
      environment.systemPackages = [ (pkgs.lib.hiPrio offline.cix) pkgs.jq pkgs.nix ];
      environment.variables.CIX_STATE_DIR = "/var/lib/cix-index";
      nix.settings.experimental-features = [ "nix-command" "flakes" ];
      system.extraDependencies = [ pkgs.bash pkgs.coreutils pkgs.jq.bin pkgs.jq.dev pkgs.python3 pkgs.stdenvNoCC ];
      # Without the last one the store forgets its new paths at a reboot.
      virtualisation = { cores = 4; memorySize = 3072; diskSize = 6144; writableStoreUseTmpfs = false; };
      system.stateVersion = "24.11";
    };
    nodes.feed = {
      networking.firewall.allowedTCPPorts = [ 8000 ];
      systemd.services.feed = {
        wantedBy = [ "multi-user.target" ];
        preStart = "echo 12 > /tmp/wind";
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 ${feed}";
      };
      system.stateVersion = "24.11";
    };
    skipTypeCheck = true;
    testScript = ''
      import sys
      sys.path.insert(0, "${./.}")
      from run import run_guide

      start_all()
      feed.wait_for_open_port(8000)
      machine.wait_for_unit("multi-user.target")
      machine.succeed("${offline.setup}")
      machine.succeed("install -D -m 644 ${offline.lock} /root/weather/Cixfile.lock")
      run_guide(machine, "${document}", "/root/weather")
    '';
  };
in
{
  on-a-host = guide "on-a-host" ../../docs/guides/on-a-host.md;
  without-a-gap = guide "without-a-gap" ../../docs/guides/without-a-gap.md;
  # The program of without-a-gap against the contract of CIP-116, without cix or a VM.
  contract = pkgs.runCommand "guide-contract" { nativeBuildInputs = [ pkgs.python3 ]; } ''
    install -D -m 644 ${../../docs/guides/without-a-gap.md} docs/guides/without-a-gap.md
    python3 ${./contract.py}
    touch "$out"
  '';
}
