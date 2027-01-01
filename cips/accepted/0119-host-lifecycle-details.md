# CIP-119: host-lifecycle-details — choices made while building CIP-115 and CIP-116

Status: **accepted** (2027-01-01). Adds to
[CIP-115](0115-host-lifecycle.md) and
[CIP-116](0116-blue-green.md).

## 1. The problem

The two CIPs leave some values and edge cases open. The builders and reviewers
had to fill them in. They are gathered here, so that they are decided and not
just found in the code.

## 2. Prior work

- **systemd** gives up after 5 starts in 10 seconds by default, and can let the
  delay between restarts grow.
- **Docker** doubles the delay after each crash, up to one minute, and never
  gives up with `restart: always`.
- **Kubernetes** lets the delay grow to five minutes and never gives up.
- **NixOS** with `users.mutableUsers = false` rewrites `/etc/group` at every
  switch, and removes groups it does not know.
- **systemd** also reads users and groups from records in `/run/userdb`, which
  NixOS leaves alone.

## 3. Recommendation

| # | case | choice |
| --- | --- | --- |
| 1 | a service crashes | restart after 1 s; the delay grows to 1 min; never give up |
| 2 | a service exits with status 0 | it is done and stays down; `cix up` counts that as success |
| 3 | a service uses shared memory without naming a group | it gets private shared memory |
| 4 | units of an older cix are still in `/etc/systemd/system` | every command that changes something refuses, and prints the command that removes them |
| 5 | two versions overlap in a handover | limits count per version, so together they can use twice the memory |

Number 2 is about ordinary services. With `handover`, CIP-116 decides.

### 3.1 Groups that survive a NixOS switch

cix makes groups for declared identities and shared directories. On a host with
`users.mutableUsers = false`, a switch removes them. Services keep running, and
then fail at their next restart. This was seen in a VM.

cix will write these groups to `/run/userdb` instead. A test in a VM found such
a group by name and by number, and a unit could use it. A switch on top of it
was not tried yet. Three rules come with it:

- cix chooses the number and keeps it in `/var/lib/cix-compose`, because files
  on disk carry it.
- A group that exists already keeps its number.
- The records are written at boot, before the first service starts.

This is a separate change after CIP-115. Until then, cix warns on such a host.

## 4. Open questions

1. **Are the five choices in the table right?** Lean: yes.
2. **Groups in `/run/userdb`?** Lean: yes.

## 5. Decision

Adopted 2027-01-01 (Mathijs), as recommended: the five choices in the table, and
groups in `/run/userdb`.

## Changelog

- 2027-01-01: drafted and adopted as CIP-119.
