# track/cip116-blue-green: two instances, one target

First read `.dev/specs/track-cip115-common.md`, then
`cips/accepted/0116-blue-green.md` in full. Scope: all of CIP-116. Start only
after both CIP-115 tracks are on main.

The text of the CIP is the contract. These are the promises a reviewer will
test:

1. `handover` in compose gives a service the instances `blue` and `green`.
   They share its identity, secrets, durable directories and shared memory
   group. Each has its own version, files and `RUNDIR`, and gets `CIX_INSTANCE`
   and `CIX_ROLE`.
2. One record per service names the target, the candidate and the generation of
   each instance. It is written before the candidate starts, replaced whole and
   flushed. Every generation it names is a GC root.
3. The transitions of §3.2 hold, without a daemon. Start from
   `.dev/probes/handover-hooks.sh`: it has the rules and the races already
   found. The hooks belong in the cix binary, not in shell.
4. The hook that handles `READY` completes the deploy, also when no `cix up`
   runs any more. Then `active`, `diff`, `rollback`, `prune` and a reboot all
   agree with what runs.
5. A failing hook never takes a healthy service down.
6. `cix up` waits without holding the host-wide lock, at most `within`, and
   fails at once when the candidate exits before `READY`.
7. `cix rollback` and `cix rollback --stop-first` act as in §3.4. During an overlap
   `rollback` stops the candidate (CIP-117; there is no `handover abort`). When it
   races with `READY` it never stops the target; it becomes a handover back.
8. `retire` sends the stop signal once, never SIGKILL, and only to an instance
   that is not the target.
9. Nothing that cix restarts or retires takes an instance along.

Tests: `docs/guides/without-a-gap.md` runs as the check `guide-without-a-gap` and
must pass as written. If the guide is wrong, change it and say why. Add
`nix/scenarios/handover.nix` for what the guide leaves out: a crash and a reboot
in each phase, a shutdown during an overlap, a power cut right after `READY`, an
unreadable record, a process that runs out of memory, a rollback that races with
`READY`, `cix up` killed while it waits, and a service that uses only `retire`.
Every scenario ends with the same two checks: never two active at once, and
exactly one instance runs or restarts.

The transaction of CIP-115 (`crates/cix-compose/src/activation.rs`) has one repair
rule: converge to `active`, with a journal that only grows. Extend that rule to
instances; do not build a second one beside it. Its test that disturbs every step
must cover a handover too.

Write no new command, flag or environment variable that the CIPs do not name.

The code for instances goes in its own module. Do not spread `blue` and `green`
over the existing ones; a service without `handover` keeps its unit name.
