# Builds the standalone BPF object for `cix refusals` without a kernel or vmlinux.h.
# Struct offsets and enum values are resolved at runtime from `/sys/kernel/btf/vmlinux`.
{ pkgs }:

pkgs.runCommand "cix-refusals-bpf" { } ''
  mkdir -p "$out"
  ${pkgs.llvmPackages.clang-unwrapped}/bin/clang \
    -O2 -target bpf -Wall -Wextra -Werror \
    -c ${../crates/cix-run/bpf/refusals.bpf.c} \
    -o "$out/refusals.bpf.o"
''
