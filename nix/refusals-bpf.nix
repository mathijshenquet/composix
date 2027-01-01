# Builds the CO-RE BPF object for `cix refusals` without a kernel or vmlinux.h.
# Copies the source to a relative filename so no Nix store path leaks into the object.
{ pkgs }:

pkgs.runCommand "cix-refusals-bpf" { } ''
  mkdir -p "$out"
  cp ${../crates/cix-run/bpf/refusals.bpf.c} refusals.bpf.c
  ${pkgs.llvmPackages.clang-unwrapped}/bin/clang \
    -g -O2 -target bpf -Wall -Wextra -Werror \
    -fdebug-prefix-map="$PWD=." \
    -c refusals.bpf.c \
    -o "$out/refusals.bpf.o"
''
