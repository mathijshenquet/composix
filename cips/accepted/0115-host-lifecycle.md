# CIP-115: host-lifecycle — a composite that survives its host

Status: **accepted** (2027-01-01; amends CIP-79, D30 and D43). What cix needs
before it can run long-lived services on a NixOS host.
Companion: [CIP-116 blue-green](0116-blue-green.md).

## 1. The problem

`cix up` builds and starts a composite well, but it does not yet keep one
running on a real host. Measured on `0457cec0`:

| # | What happens today | Evidence |
| --- | --- | --- |
| P1 | On stock NixOS `cix up` ends in `Read-only file system`: units go to `/etc/systemd/system`, which NixOS owns. Our VM scenarios hide this by mounting over that directory | VM |
| P2 | After a reboot nothing starts. The composite target has no `WantedBy=`, and nothing else starts it | VM, real reboot |
| P3 | After `kill -9` a service stays down unless it declares `LIVENESS` | VM |
| P4 | **One failed `cix up` blocks the next one and `cix rollback`.** The profile moves before the units are linked. The retry then sees links of an older generation and refuses them as "unmanaged". `compose diff` says `no changes` while the old version still runs | VM, `.dev/probes/failed-activation.nix` |
| P5 | `egress` outside a pod gives no network at all (`PrivateNetwork=yes`), while the warning calls it a "host-network no-op" | VM and code |
| P6 | There are no limits for memory, CPU or open files (known gap, D30) | code |
| P7 | Without `SHM` a service sees the host's `/dev/shm`, so two strangers can share memory there. With `SHM` it gets one it cannot write to | VM, transient unit |
| P8 | The GC roots of every generation are kept forever; no command prunes them | code |
| P9 | Two `cix up` runs at the same time are not excluded; they share the IPAM and profile state | code |

P1 to P5 block even a trial with one listener that holds no key.

## 2. Prior work

- **NixOS** owns `/etc/systemd/system` and replaces it at a switch.
  `/run/systemd/system` is an ordinary systemd unit path, writable, and
  outside what `switch-to-configuration` compares (it looks at
  `/etc/systemd/system`). It is empty after a boot.
- **Docker** keeps its desired state in `/var/lib/docker`, and the daemon
  starts the containers again at boot. The default is *no* restart after a
  crash, which nearly every compose file overrides.
- **systemd** has all the mechanisms: `Restart=on-failure` leaves an exit
  with status 0 down; `MemoryHigh=`, `MemoryMax=`, `CPUQuota=`,
  `AllowedCPUs=`, `Nice=` and `LimitNOFILE=` are the limits.
- **CIP-79** made `LIVENESS` the restart opt-in. **D43** promised host
  networking outside a pod. **D30** parked limits for after v0.

## 3. Recommendation

### 3.1 Desired state on disk, units in `/run`

- cix links its units into `/run/systemd/system`, on every distribution.
- `/var/lib/cix-compose/<name>/active` names the generation that should
  run. It is also a GC root. `cix down` removes it, so a composite an
  operator stopped stays down after a reboot.
- A oneshot `cix-boot.service` brings up every active generation at boot,
  with no build and no network. It uses an internal command, `cix activate`
  ([CIP-117](0117-fewer-new-commands.md)). It
  also recreates what else lives in `/run`: network fragments and closed
  roots.
- The flake gets a `nixosModules.default` that installs cix and
  `cix-boot.service`. This takes one NixOS switch; composites update
  without one after that. Other distributions install the same unit file.

### 3.2 Activation is a transaction

- A host-wide lock covers `up`, `down`, `rollback` and `activate`.
- cix owns a link when it points into a generation *of this composite*,
  whichever one. That alone repairs P4.
- What to restart follows from the units that are really linked, not from
  the profile.
- The profile and `active` move only after the new units are up. On a
  failure cix puts the old links back, restarts what it had touched, and
  exits non-zero.
- "Up" means: with `READINESS`, it passed. Without, the service ran for longer
  than one restart delay and did not restart. Waiting for a restart is a
  failure.
- An `up` or `rollback` that succeeds has started every unit of its
  generation, also one the operator had stopped with `systemctl`. After a
  failed one, such a unit stays down.
- cix records an open change before it touches the first link. The next command
  that gets the lock repairs what a killed one left behind. `active` is the
  only truth; `rollback` goes to the version before `active`.
- The lock covers changes, not long waits. At boot cix does not wait for
  services to become ready.
- `cix compose diff` compares with what is active.
- `cix prune --keep N` drops older generations and their GC roots.

### 3.3 Restart after a crash becomes the default (amends CIP-79)

Every `SERVICE` gets `Restart=on-failure`, with or without a probe. An exit
with status 0 stays down. Compose can tune it:

```json
"restart": { "delay": "1s", "burst": 4, "window": "2min" }
```

Without these, cix never gives up: the delay grows while the service keeps
failing, and `cix ps` shows the restarts. So an outage at boot that lasts
longer than a few attempts does not leave a service down for good. `burst` is
the opt-in to giving up. `"restart": false` turns restarting off. `LIVENESS` keeps its meaning: it detects a
hang.

### 3.4 `egress` outside a pod dials out and nothing else (amends D43)

The service uses the host's network, so there is no NAT or extra hop.
It may bind only its declared ports. Loopback (127.0.0.0/8 and ::1) and the
address range of cix's pods are closed. DNS goes to the uplink resolver, as in
a pod. If the host's only resolver is on loopback, cix asks for
`CLAIM loopback`, because an exception for its address would open every service
on that address. A transient unit on systemd 262 confirmed it: TCP
out, UDP out and DNS work, binding a TCP port is refused, and loopback times
out.

- A service that needs a local service says so with `CLAIM loopback`. It
  opens all of loopback for now; choosing single services is stage 3.
- Not closed: the host's other addresses, and abstract unix sockets. systemd
  has no setting for either. A service that must be kept from them belongs in a
  pod.
- Not closed either, without `--closed-root` (CIP-84): what every user of the host
  may see, such as readable files on a data disk and the state of systemd units.
  A closed root closes those. `nix/scenarios/host-surface.nix` tries fourteen
  doors in both.
- One trap: an explicit UDP `bind` to port 0 is refused too, and some QUIC
  libraries do that. Such a service has to declare a UDP port.
- The operator can open loopback too, with `"loopback": true` on a service in
  compose. Whether the resolver lives on loopback is a fact of the host, and
  the maker of the item cannot know it.
- A refused bind is silent: the program only gets `EPERM`, and systemd logs
  nothing. `cix ps --json` shows which ports a service may bind. A small service,
  `cix-refusals.service`, writes each refused bind to the journal of the
  service it happened to, with the protocol and the port. So `cix logs` and
  `journalctl -u` show it, and there is no new command. The NixOS module turns
  it on by default. It has as few rights as it can, and limits repeats. It
  hooks a kernel function without a stable interface: where that fails, it
  says so, and everything else keeps working, the refusals included.

### 3.5 Limits are operator policy, in compose

```json
"limits": { "memory": "512M", "memoryHigh": "400M", "cpu": "50%",
            "cpus": "0,2-3", "nice": 5, "files": 2048 }
```

They map one to one onto systemd. They depend on the host, so there is no
Cixfile directive and no manifest field for them.

### 3.6 Shared memory is private, and can be shared by name

Linux has two kinds, and both are open between services today (tested):

| kind | private | shared within a group |
| --- | --- | --- |
| POSIX, files in `/dev/shm` | a tmpfs per service | one directory mounted on `/dev/shm` |
| System V | `PrivateIPC=yes` | `IPCNamespacePath=` of a small holder unit |

Both become private by default. Services that name the same group share both:

```json
"shm": { "group": "bus", "size": "1G" }
```

`JoinsNamespaceOf=` would share System V memory too, but it also joins `/tmp`
and the private network, which is more than the group asked for. The holder
unit is not tested yet.

Sharing memory does not share process ids: each service still sees itself as
pid 1.

This also repairs `SHM` itself. Today it mounts a tmpfs that only root may
write, so a service under its own user cannot use it. The mount needs
`mode=1777`, and the test must write a file instead of reading the size.

### 3.7 Stages

1. **Trial**: 3.1 to 3.6. Each of P1 to P7 gets a VM assertion, on stock
   NixOS without the mount trick, with a real reboot and with a NixOS switch
   beside a running composite. The switch test also covers a host with
   `users.mutableUsers = false`, where cix's static users and groups may
   disappear; nobody has tried that yet.
2. **Live services**: [CIP-116](0116-blue-green.md), a socket an operator group
   may use, `cix ps` as JSON (version, since when, claims), and a latency
   measurement of the sandbox. If one sandbox property costs measurable
   latency, compose gets a visible opt-out for that property.
   Measured 2027-01-01 with `.dev/probes/sandbox-latency.sh` on systemd 262: a
   UDP round trip of 11 us differs by -0.3 to +0.6 us in the median between a
   bare unit and a cix service, with or without a closed root. Two bare units
   differ by up to 0.2 us. So no opt-out is needed.
   `cix ps --json` has five more fields per unit, each `null` where cix does not
   know: `item` (the store path that runs, so the version), `since` (UTC, when
   it got its present state), `restarts` (by systemd itself), `claims` (what the
   item claims or compose opens: `egress`, `gpu`, `jit`, `loopback`,
   `device PATH`; no `loopback` in a pod, where it is not the host's), and
   `binds` (the ports it may bind, as `tcp:8080`; `null` is any port). `claims`
   needs one `cix up` with this cix. The table stays as it is.
3. **Shared hosts**: loopback per named service, and shared memory between
   services that recognise each other by process id. In cix every service is
   pid 1 to itself, so such a library probably breaks; this needs a test
   first. Both get their own draft.

Already there: secrets per service, a stop time limit (`stopTimeout`), and
taking over an existing directory (`host:` with a static `identity`).

## 4. Open questions

1. **Restart by default?** Lean: yes. It reverses a CIP-79 choice, but a
   service that stays down after one crash surprises everybody who comes
   from docker compose.
2. **Automatic return to the old version when `up` fails?** Lean: yes. The
   alternative is to stop halfway and let the operator choose.
3. **Loopback closed under `egress`?** Lean: yes. It is stricter than docker
   and will surprise people once; the error can teach the claim.
4. **Order against the epoch sweep and the rename.** Lean: this goes first.
   The dogfood gate in [release-01-scope](../draft/release-01-scope.md) depends on
   it. Unit names are then live on a host, so the `cix-*` or `composix-*`
   choice in [naming-table](../rejected/naming-table.md) is best made before the trial.

## 5. Decision

Adopted 2027-01-01 (Mathijs), as recommended:

1. `SERVICE` restarts after a crash by default.
2. A failed `cix up` returns to the old version by itself.
3. `egress` outside a pod closes loopback; `CLAIM loopback` opens it.
4. This goes before the epoch sweep. The name stays `cix`,
   so unit names are settled and the rename is off.
5. The operator may open loopback in compose (same day).
6. Refused binds are always watched, by a small service that writes to the
   journal. This replaces the command `cix refusals`, which was decided
   earlier the same day: an existing place to look beats a new command.

## Changelog

- 2027-01-01: drafted.
- 2027-01-01: adopted as CIP-115.
- 2027-01-01: after a design review: what "up" means, an open change is
  recorded, no burst limit by default, no exception for a resolver on loopback.
- 2027-01-01: amended by [CIP-117](0117-fewer-new-commands.md) (`activate` is internal),
  [CIP-118](0118-network-reach.md) and [CIP-119](0119-host-lifecycle-details.md).
- 2027-01-01: §3.2 says what `up` does with a service the operator had stopped.
