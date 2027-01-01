# track/cip115-activation: units in /run, boot, transactional activation

First read `.dev/specs/track-cip115-common.md`. Scope: CIP-115 §3.1 and §3.2
(P1, P2, P4, P8, P9).

Yours: `crates/cix-compose/src/runtime.rs` and new modules split from it,
`cli.rs`, `ps.rs` where needed, `flake.nix`, a new `nix/module.nix`,
`nix/scenarios/lib.nix` and new scenarios. Not yours: `generation.rs`,
`resolve.rs`, `model.rs`, `crates/cix-run/`.

Promises to keep:

1. Units link into `/run/systemd/system`. Remove the mount over
   `/etc/systemd/system` from the scenarios; that is the test of P1.
2. `/var/lib/cix-compose/<name>/active` names the generation that should run.
   `down` removes it. `cix activate --all` starts every active generation with
   no build and no network; `cix-boot.service` and `nixosModules.default` run
   it at boot. One broken composite must not keep the others down.
3. One host-wide lock for `up`, `down`, `rollback`, `activate` and `prune`.
4. A link is ours when it points into any generation of this composite. What
   restarts follows from the units really linked, not from the profile.
5. Profile and `active` move only after the new units are up. On failure the
   old links return, touched units restart, and the exit code is non-zero.
   A first `up` that fails leaves nothing behind. Being killed halfway must
   leave a state that the next `up` or `rollback` repairs.
6. `compose diff` compares with what is active.
7. `cix prune --keep N` never drops the active generation.

This is alpha: no migration from units in `/etc/systemd/system`, but say
clearly in the PR what an existing user must do once.

Receipts: a VM scenario on stock NixOS with a real reboot, a composite that was
taken down and stays down, a failed `up` followed by a retry and by a rollback
(start from `.dev/probes/failed-activation.nix`), two `up` runs at once, and a
NixOS switch beside a running composite, also with
`users.mutableUsers = false`. Report what that last one shows even when it
fails.
