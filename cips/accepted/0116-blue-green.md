# CIP-116: blue-green — replace a running service without a gap

Status: **accepted** (2027-01-01). Needs
[CIP-115 host-lifecycle](0115-host-lifecycle.md) first.

## 1. The problem

`cix up` stops a changed service and starts the new one. That gap is
expensive for a service that needs minutes to catch up, that holds many
network connections, or that must never be active twice.

Such services can often do the hard half themselves: two versions run side by
side, and one *lease* decides which is active. The lease can be a port, a file
lock, a set of open sockets, or a record at a third party. There is no end to
what it can be, so cix should not know it.

What they lack is a place to do this. cix has no second instance of a service,
and after a reboot nothing knows which version was active.

## 2. Prior work

- **Kubernetes** rolling updates and **Kamal** start the new version, wait for
  a health check, move the traffic and stop the old one. The platform decides,
  and it has to own the traffic for that.
- **nginx** and **HAProxy** reloads hand over sockets between two processes.
  The program decides; the init system barely knows.
- **Leader election** (etcd, Kubernetes leases) has the right shape: the
  program holds the lease, the platform only looks.
- **systemd** already has the two signals needed: `READY=1` and the exit
  status.

## 3. Recommendation

Two versions of one service may overlap, and the program decides when the new
one takes over. cix offers two seams.

### 3.1 Seam one: one service, several instances

The service owns the shared things: identity, secrets, durable directories,
shared memory ([CIP-115](0115-host-lifecycle.md) §3.6) and declared ports.
Every instance gets those, so a `flock`, a unix socket or a passed file
descriptor works between two instances.

An instance owns its version, its files, its process ids and its `RUNDIR`.
Claims belong to a version: if v2 asks for more, v1 does not get it.

The instances are called `blue` and `green`. Each is told who it is and why it
was started:

| variable | value |
| --- | --- |
| `CIX_INSTANCE` | `blue` or `green` |
| `CIX_ROLE` | `target` or `candidate` |

### 3.2 Seam two: one target, and the rest is transient

> Each place has exactly one **target**. Any other instance is transient: it
> becomes the target or it goes away.

cix keeps this, and nobody else writes it. It is a map, so replicas can become
more places later. The first version has one place, `main`, and at most one
candidate.

```json
{ "main": { "target": "blue", "candidate": "green",
            "generation": { "blue": "/nix/store/…", "green": "/nix/store/…" } } }
```

It also names the generation of each instance, and is written before the
candidate starts. A handover can outlive the `cix up` that began it: the
candidate may say `READY` an hour later, with no cix running. So the hook that
handles `READY` also completes the deploy, and `cix up` only watches. After a
reboot, `rollback`, `diff` and `prune` all follow this record.

Only these events change anything:

| event | result |
| --- | --- |
| the candidate says `READY` | it becomes the target |
| the target exits with status 0 and a candidate lives | the candidate becomes the target |
| the target crashes, is stopped for lack of memory, or exits with status 0 while no candidate lives | it restarts, and stays the target |
| an instance that is not the target exits or crashes | it stays down |
| an operator stops it, or the host shuts down | the target does not change |

After a reboot only the target starts.

So one instance always runs, or is being restarted, until an operator stops
it. An instance has no burst limit: a target that waits for a lease with a time
to live exits and returns until the lease runs out. An ordinary service without
`handover` still stays down after status 0.

### 3.3 The contract

**The program promises:**

1. It says `READY=1` when it holds the lease, and not before.
2. As `candidate` it waits for the lease, or asks the holder for it.
3. As `target` it takes the lease if it is free. If another instance holds
   it, it exits with status 0. It never asks a living holder for it.
4. It exits with status 0 when it has given the lease away and is done
   watching.
5. It makes sure by itself that two instances are never active together.
6. Its lease ends when the holder dies, or a known time later. A kernel lock or a port does this by
   itself. A lease that is only a record on disk does not: after a reboot cix
   may start the one that the record does not name, and then nobody is active.

**cix promises:**

1. It starts at most one candidate beside the target.
2. It never stops an instance during a deploy, unless `retire` is set.
3. It sets no start timeout on any instance, so warming up may take as long as
   it needs. A timeout that kills could hit the moment in which it takes the
   lease. `cix ps` shows since when an instance has been starting.
4. It restarts nothing but the target.

Rule 3 of the program matters most. Without it, an old instance that restarts
after a crash asks a healthy new one for the lease, and the two pass it back
and forth. Rule 4 of cix prevents most of these cases, and rule 3 the rest.

cix does not know the lease and decides nothing about it. The target only
answers "which one do I start?". If it lags, for example after a power cut
during a handover, the older version may start. Two active ones cannot follow
from that.

### 3.4 In compose

```json
"api": { "item": "api:v2", "handover": { "within": "10min", "retire": "2min" } }
```

- **`within`** is how long `cix up` waits for `READY`. It has no upper limit.
  Without it, `cix up` waits for the time that the item's `READINESS` names. An
  item without `READINESS` cannot have `handover`.
  When it passes, `cix up` fails and names the target; both instances keep
  running. The operator waits longer, or runs `cix rollback`, which stops the
  candidate ([CIP-117](0117-fewer-new-commands.md)). If the candidate has become
  the target by then, it is an ordinary handover back.
  Only the first version of a service, with nothing running before it, is
  stopped when it misses `within`, as a service without `handover` would be.
- **`cix up` fails at once** when the candidate exits before `READY`.
- **`retire`** is optional. That long after `READY`, an old instance that still
  runs gets its stop signal. This serves a program that does not leave by
  itself, and a stateless one: a web server that shares its port
  (`SO_REUSEPORT`) and says `READY` fits the contract with `retire` alone.
- **`handover` needs `READINESS notify`.** An HTTP or TCP probe is refused: the
  old instance is on the same address and can answer for the new one.
- **An overlap shows** in `cix ps`, with a warning when it lasts longer than
  `within` or `retire`.
- **A `cix up` during an overlap** is refused.
- **`handover` with a `LISTENER`** is refused for now: systemd gives a socket
  to one service, not to two instances.
- **Several services with `handover`** in one composite each hand over on their
  own. If one fails, `cix up` fails; those that took over stay, and the next
  `cix up` only does the rest.
- **`cix rollback`**, outside an overlap, is a handover to the version before. If the target hangs
  with the lease it never gets it; `cix rollback --stop-first` then stops the
  target and accepts the gap.
- **Nothing that cix restarts or retires takes an instance along.** Other units
  do not `Require=` an instance. A change that must restart something an
  instance needs (its pod, a shared directory) is refused with `handover`.
- Limits count per instance, so an overlap can use twice the memory.
- New limits or secrets take effect at the next handover. `cix up` says so.

### 3.5 How it works without a daemon

Each instance is a `Type=notify` unit with `Restart=always` and three hooks:
`ExecCondition=` (may I start?), `ExecStartPost=` (runs after `READY`) and
`ExecStopPost=` (runs after any exit, with its status and result). `.dev/probes/handover-hooks.sh` is a prototype; it
passes every step on systemd 262, including both instances leaving at the same
moment. What it taught:

- An exit with status 0 *before* `READY` counts as a failure for systemd
  (`protocol`). `Restart=always` restarts the unit in every case, and
  `ExecCondition=` refuses it when the other one is the target by then.
- The hooks keep their own record of who lives, under one lock. Asking systemd
  for the state of the other instance can give an answer that is just out of
  date.
- A requested stop can be told from an exit by itself through the unit's
  pending job. So an operator's stop leaves the target alone. A real shutdown
  should look the same, but is not tested yet.

- The result counts, not only the status. When systemd stops a service because
  one of its processes ran out of memory, the main process can still exit with
  status 0. Only `success`, or `protocol` before `READY`, is a voluntary exit.

A hook must not take the service down by failing. The condition hook exits with
255 on an error, so systemd restarts the unit, and with 1 only for "not
wanted". The `READY` hook may fail without stopping the program. Records are
replaced whole and flushed to disk; the target is kept in `/var/lib`, who lives
in `/run`.

Receipts for the build: a VM scenario with a service that uses a real `flock`.
It covers a good handover, one that never gets ready, a crash and a reboot in
each phase, a shutdown during an overlap, a power cut right after `READY`, an
unreadable record, and a process that runs out of memory. Both instances write to one log,
which must never show two active at once.

## 4. Open questions

1. **Two versions at most?** Lean: yes. With a third, every program must also
   know who may take back from whom.
2. **`retire` off by default?** Lean: yes. Only the program knows when leaving
   is safe.

## 5. Decision

Adopted 2027-01-01 (Mathijs), as recommended: two versions at most, `retire`
off by default.

## Changelog

- 2027-01-01: drafted; `within` has no upper limit.
- 2027-01-01: rewritten around two seams and one contract. The file the
  service wrote is gone: `READY=1` and the exit status replace it, and cix
  alone keeps the target.
- 2027-01-01: adopted as CIP-116.
- 2027-01-01: after a design review: the record names generations and the
  `READY` hook completes the deploy; lack of memory is a crash; no burst limit;
  failing hooks; `rollback --stop-first`.
- 2027-01-01: amended by CIP-117: `cix rollback` replaces `cix handover abort`.
- 2027-01-01: §3.4 says what happens with a listener, with several services
  and without `within`.
- 2027-01-01: after a code review: only `READINESS notify`, and a target that
  leaves hands over to a candidate, not to an old instance that stays.
