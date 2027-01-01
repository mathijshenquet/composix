# cix that builds against the nixpkgs of this flake without a network, for use inside a VM.
{ pkgs, cix, nixpkgsSource }:

let
  offlineNix = pkgs.writeShellScriptBin "nix" ''
    exec ${pkgs.nix}/bin/nix --offline "$@"
  '';
  offlineCix = pkgs.writeShellScriptBin "cix" ''
    export XDG_CACHE_HOME=/root/.cache
    export CIX_RUNTIME_HELPER=${cix}/bin/cix
    export PATH=${offlineNix}/bin:${pkgs.lib.makeBinPath [ pkgs.bubblewrap pkgs.strace ]}:$PATH
    exec ${cix}/bin/.cix-wrapped "$@"
  '';
  fetcherCache = pkgs.runCommand "cip94-fetcher-cache" {
    nativeBuildInputs = [ pkgs.git pkgs.sqlite ];
  } ''
    mkdir -p "$out/nix"
    git init --bare --quiet "$out/nix/tarball-cache-v2"
    git --git-dir="$out/nix/tarball-cache-v2" --work-tree=${nixpkgsSource} add -f .
    tree=$(git --git-dir="$out/nix/tarball-cache-v2" write-tree)
    test "$tree" = 75c877e125eee86e5eb69e8f4543f376212a85b8
    git --git-dir="$out/nix/tarball-cache-v2" update-ref refs/tags/cip94-cache "$tree"
    rm "$out/nix/tarball-cache-v2/index"
    git -c pack.threads="$NIX_BUILD_CORES" --git-dir="$out/nix/tarball-cache-v2" gc --prune=now
    sqlite3 "$out/nix/fetcher-cache-v4.sqlite" <<'SQL'
    CREATE TABLE Cache (domain text not null, key text not null, value text not null, timestamp integer not null, primary key(domain,key));
    INSERT INTO Cache VALUES ('gitRevToLastModified', '{"rev":"624af665418d3c65d544145b4d34ad696439570e"}', '{"lastModified":1785090369}', 0);
    INSERT INTO Cache VALUES ('gitRevToTreeHash', '{"rev":"624af665418d3c65d544145b4d34ad696439570e"}', '{"treeHash":"75c877e125eee86e5eb69e8f4543f376212a85b8"}', 0);
    INSERT INTO Cache VALUES ('sourcePathToHash', '{"fingerprint":"624af665418d3c65d544145b4d34ad696439570e","method":"nar","path":"/"}', '{"hash":"sha256-m0pDuRJG7EDo9ri+4Ksu83VsI+PlxNC9lNBfydejce4="}', 0);
    SQL
  '';
in
{
  nix = offlineNix;
  cix = offlineCix;
  # Run once as root, before the first build.
  setup = "mkdir -p /var/lib/cix-index /root/.cache && cp -a ${fetcherCache}/nix /root/.cache/nix && ${pkgs.sqlite}/bin/sqlite3 /root/.cache/nix/fetcher-cache-v4.sqlite 'UPDATE Cache SET timestamp = unixepoch();'";
  lock = pkgs.writeText "Cixfile.lock" (builtins.toJSON {
    inputs.pkgs = {
      url = "github:NixOS/nixpkgs/nixos-unstable";
      rev = "624af665418d3c65d544145b4d34ad696439570e";
      narHash = "sha256-m0pDuRJG7EDo9ri+4Ksu83VsI+PlxNC9lNBfydejce4=";
    };
  });
}
