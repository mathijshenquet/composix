# track/cip115-units: restart, egress, limits, shared memory

First read `.dev/specs/track-cip115-common.md`. Scope: CIP-115 §3.3 to §3.6
(P3, P5, P6, P7).

Yours: `crates/cix-run/src/` (except `manager.rs`, `shell.rs` and
`capabilities.rs`), `crates/cix-compose/src/{model,resolve,generation,network}.rs`,
the Cixfile parser for `CLAIM loopback`, their tests, goldens and scenarios.
Not yours: `crates/cix-compose/src/runtime.rs`, `flake.nix`,
`nix/scenarios/lib.nix`.

Promises to keep:

1. Every `SERVICE` restarts after a crash; an exit with status 0 stays down.
   `restart` in compose tunes delay, burst and window, or is `false`.
   `LIVENESS` only detects a hang.
2. `egress` outside a pod uses the host network: TCP, UDP and DNS out work, only
   declared ports can be bound, and loopback is closed except for a resolver
   that lives there. `CLAIM loopback` opens loopback. Replace the wrong
   "host-network no-op" warning.
3. `limits` in compose maps to systemd as in §3.5. There is no Cixfile syntax
   for it. Reject bad values at check time, with an error that teaches.
4. Both POSIX and System V shared memory are private by default, also without
   `SHM`. Services that name the same `shm.group` share both, and nothing else:
   not `/tmp`, not the network, not process ids. §3.6 proposes a holder unit
   with `IPCNamespacePath=` for System V. That part is untested: try it first,
   and report if it does not work.
5. `SHM` works for a service under its own user (`mode=1777`).

If a host lacks a directive, follow the existing degradation path; never drop
it in silence. A security default that degrades must be visible.

Receipts: a VM scenario per promise that tests behaviour, not unit text. Write
and read shared memory from two strangers, and from two members of one group.
Use `kill -9` and an exit with status 0. Exceed a memory limit. Try a refused
bind and a loopback connection with and without the claim.
