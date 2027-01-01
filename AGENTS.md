# composix — agent context

Nix-native docker analogue in Rust. Four parts: index (tag DB / serve / pull),
spec+run (systemd unit generation, hardening), compose (multi-service stacks),
Cixfile (Dockerfile-ish adoption bridge with .nix escape hatch).

## Where truth lives (read in this order to rebuild context)
1. `.dev/LOG.md` — session journal, newest entry first. Top entry = current state + open items.
2. `docs/design.md` — decision registry (D-numbers, cite as "D31"). "Building now" = active scope; "Decisions so far" is authoritative over any other doc on conflict.
3. Per-crate `crates/*/LOG.md` — track-level detail, only when touching that crate.

Other landmarks: `.dev/specs/track-*.md` (past agent specs; write new ones here),
`docs/tour/` + tour harness in tests (executable docs, drift-checked),
`examples/` (each is e2e-verified; don't break them silently), `docs/docker.md`
(honest gap ledger vs docker).

## Environment
- devenv + direnv (`.envrc`); cargo workspace, binary is `cix`.
- Tour/VM tests are the real gate: `cargo test` + the NixOS VM check via the flake.

## Conventions
- Work happens on `track/<name>` branches in herdr-managed worktrees (`herdr worktree create --branch track/<name> --label <name> --no-focus` — worktree + attachable workspace in one, so the fleet is visible in Mathijs's UI; Mathijs 2026-08-02). Pre-existing `.worktrees/<name>` checkouts remain valid until their track lands. Spec file per track in `.dev/specs/`.
- New feature strata get new modules; keep crate module maps current.
- Keep your assigned LOG.md current (append-only, timestamped) — it is the durable memory.
- "Green" claims by agents get independently re-verified before merge — design for that: leave exact repro commands in your LOG.
- A receipt is a SYNCHRONOUS exit status you observed, never detached or quiet output (lesson of 2026-08-02: three consecutive false greens on one scenario from reading detached-build output as success).
- Shared ownership and interior mutability (Arc/Rc/Mutex/RwLock/RefCell/atomics/statics) require a stated justification comment at the site; unjustified uses are review-rejected. "Didn't feel like Rust semantics" is not a justification — it is a complexity hazard (Mathijs, 2026-08-02). Canonical acceptable uses: signal-handler atomics, process-wide instrumentation counters.
- Structural-audit checklist: run `rg -n --pcre2 --glob '*.rs' '(?:\\b(?:Arc|Rc|Mutex|RwLock|RefCell)\\s*(?:<|::)|^\\s*(?:pub(?:\\([^)]*\\))?\\s+)?static\\b)' crates` and review every declaration/use it reports for the required site-local rationale.
- Decisions live in docs/design.md only; propose amendments there, don't fork design prose into other files.
- Track gates (agent-side): fmt / examples fmt / warning-denied clippy / full workspace tests / tour regen+drift, plus the FOCUSED VM scenarios your track touches or adds. The inner-loop VM command is `devenv shell -- nix run .#progressive-vm-check`: it derives selection from the current and base scenario derivations, prints every selected and skipped scenario, and accepts `--full` for the complete matrix. The full `devenv shell -- nix flake check -L` matrix runs once per track, at the orchestrator's independent pre-merge gate — that layer is load-bearing and never skipped (amended 2026-08-02 for gate speed; supersedes the full-matrix-per-agent rule of 2026-07-31 — the guarantee moved layers, it did not weaken: agents never hand-pick what COUNTS as green, they run a smaller declared tier).
- Ledgers stay current (Mathijs, 2026-08-02): a track that lands or changes behavior re-grades the affected docs/docker.md and docs/corpus.md rows in the same track. Desk grades vs verified receipts stay honestly distinguished. Extension (2026-08-04): the same track greps `corpus/migrate/{docker,k8s}/*/GAPS.md` for its CIP/draft name and flips exhibiting cases to `Status: stale — regenerate with <feature>` (see docs/corpus.md "How this corpus is maintained").

## Session close (orchestrator)
Append a dated entry to `.dev/LOG.md`: merged work, decisions taken (with D-numbers), open items *with Mathijs* vs open items *for agents*.

## Facts agents got wrong before
- A failed transient unit does not mean its program did not run. A systemd user manager can run
  the main process and then fail a control process next to it (a readiness probe next to
  `PrivateIPC=yes`, an `ExecStopPost=+` command next to a private `/dev/shm` or a bind). So cix
  probes the sandbox with a harmless command first and then starts the program exactly once; it
  never decides from a failed real unit whether to start the program again. Duplicated program
  output is this class, not output read twice.
- A `+` command in a unit gets the environment of the unit, so also the ENV of the item, and that
  ENV even overrides `SERVICE_RESULT` and `INVOCATION_ID`. Every `+` command that cix writes goes
  through `cix_run::host_command`, which starts it with an empty environment.
- Nix sees no references in a generation (`nix store add-path`). What its units name is kept only
  because `register_generation_gc_roots` roots it.
- systemd reads the `\x2d` of an escaped unit name in some settings that take a path, and not in
  others, depending on its version. Paths use `directory_segment`, without a backslash.
- systemd 261 runs a `+` command (`ExecCondition=+`, `ExecStartPost=+`, …) in the
  unit's mount namespace, although its man page says the file-system namespacing is
  not applied: such a command sees the unit's `/var/lib` tmpfs, not the host's. The
  launcher of `cix_run::host_command` therefore joins PID 1's mount namespace first. It also has
  the unit's PATH, which does not hold `systemctl` on NixOS. Its user and PID namespaces
  are the host's, also with PrivateUsers= or PrivatePIDs=, but its `/proc` can hide
  `/proc/1` and even `/proc/self` (a closed root, ProtectProc=): reach PID 1 with
  `pidfd_open(1)`, not by a path (`.dev/probes/pidfd-setns.nix`).
- `systemctl is-active a b` exits 0 when at least one of the units is active.
