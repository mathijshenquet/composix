# blue-green — replace a running service without a gap

Status: **draft** (2027-01-01; Mathijs wants blue/green clean in cix,
"ofwel een clean seam aan cix te geven ofwel natively te supporten").
Needs [host-lifecycle](host-lifecycle.md) first.

## 1. The problem

`cix up` stops a changed service and starts the new one. For a service that
needs minutes to catch up, or that must never run twice as the active one,
that gap is expensive. A service can solve the hard half itself:

- two instances, `blue` and `green`, share one state directory and its secrets;
- a kernel `flock` in that directory decides which one is active;
- the new one starts passive, catches up in seconds to minutes, and asks the
  active one over a unix socket to hand over;
- the old one watches for a minute, can take back, and exits with status 0.

Such a service needs a place to do this. Today cix has no second instance of a service,
and after a reboot nothing knows which colour was active.

## 2. Prior work

- **Kubernetes** rolling updates and **Kamal** start the new one, wait for a
  health check, move the traffic and stop the old one. The platform decides.
  That is wrong here: an answer on a port does not say who is active.
- **nginx** and **HAProxy** reloads, and systemd's file descriptor store,
  hand over sockets. They do not cover application state or a lock.
- **Leader election** (etcd, Kubernetes leases) has the right shape: the
  application holds the lease and the platform only reads it.

## 3. Recommendation

Support it natively, with the service as the only one that decides.

```json
"api": { "item": "api:v2", "handover": { "within": "5min" } }
```

1. **Two instances.** cix makes `api@blue` and `api@green`, each with its
   own version. They share the identity, the secrets and the durable
   directories. One identity means one file owner, so `flock` and the files
   work for both. `RUNDIR` stays per instance. Each gets `CIX_COLOUR`.
2. **One fact, owned by the service.** The service writes its colour to
   `$CIX_HANDOVER_DIR/active` when it takes the lease, by an atomic rename.
   cix reads that file and never writes it, except at the very first start
   and when an operator asks.
3. **`cix up` with a new version** starts the colour that is not active and
   waits until `active` names it. The running one is not touched. `within`
   sets how long that may take; it has no upper limit, since catching up can
   take many minutes. Then the deploy is done. The old one leaves by itself with status 0 and stays down.
4. **When the time passes**, `cix up` exits non-zero and says which colour is
   active. It kills nothing, because the new one might be taking the lease at
   that moment. `cix handover abort api` asks the passive one to stop.
5. **A second `cix up` while both colours run** is refused, with the reason.
6. **After a reboot** cix starts only the colour in `active`.
7. **After a crash** the same colour restarts. Whether it may be active again
   is for the service and its lock.
8. **`cix rollback`** is a handover to the version before. Within the watch
   time the service can take back by itself.

Changes that apply to both colours, such as limits, take effect at the next
handover. A changed secret does not restart the active colour; `cix up`
says that a handover is needed.

Receipts: a VM scenario with a small test service that uses a real `flock`.
It covers a good handover, a new version that never gets ready, a crash in
each phase, and a reboot in each phase. In every case at most one instance is
active, which the test reads from a log both write to.

## 4. Open questions

1. **Native, or only the seam?** The seam is points 1, 2 and 6; a script of
   the operator then does the rest. Lean: native. The extra part is small,
   and it is the part every user would otherwise write again.
2. **Who owns the word "active"?** Lean: the service, through the file. The
   alternative is a command, `cix handover claim`, which would put the cix
   binary and a socket inside the sandbox.
3. **Services without a lock of their own**, such as a stateless web server:
   should readiness count as taking over? Lean: not in the first version.
   Socket activation covers many of those already.

## Changelog

- 2027-01-01: drafted.
