# CIP-118: network-reach — two places a service can still reach without asking

Status: **accepted** (2027-01-01). Amends
[CIP-115](0115-host-lifecycle.md) §3.4 and
[CIP-86](0086-netns.md).

## 1. The problem

CIP-115 closes loopback and the pods' address range for a service with
`egress` outside a pod. A review found two other cases that stay open. Both
are older than CIP-115.

1. **A service with a `PORT` and no claim, outside a pod,** can connect to
   everything on the host's loopback, and can dial out. Adding `CLAIM egress`
   makes it stricter, which is the wrong way round.
2. **A service with `egress` in a pod** can connect to other pods with
   `egress`, and to services on the host. Nothing in compose says it may.

Both follow from the units that cix generates. Neither was tried in a VM.

## 2. Prior work

- **Docker** puts containers on a bridge. Containers on the same network reach
  each other; other networks are kept apart. A published port answers on the
  host's loopback, so a proxy on the host works.
- **systemd** filters by address, for both directions at once. It cannot say
  "answer on loopback, but do not connect to it".

## 3. Recommendation

### 3.1 Outside a pod: leave loopback open, and say so

Closing it would also stop everything on the host that talks to the service
through `127.0.0.1`. A reverse proxy on the same host is the usual setup, so
that would break ordinary web services.

The docs say plainly what such a service can reach. One that must be kept from
loopback goes in a pod without `egress`.

### 3.2 In a pod: close the pods' address range

`egress` in a pod gets `IPAddressDeny=10.231.0.0/16`, as it does outside one.
Traffic to the internet still passes through the gateway, because the filter
looks at the final destination. The members of one pod still reach each other
over the pod's own loopback.

This breaks a composite in which two pods talk over that range today. They can
move into one pod, or use an edge. The host's other addresses stay open, as
outside a pod; the docs say that too.

It lands as its own small change, with a VM test for both directions.

## 4. Open questions

1. **Leave loopback open for a service with a port?** Lean: yes, documented.
2. **Close the pods' address range for `egress` in a pod?** Lean: yes.

## 5. Decision

Adopted 2027-01-01 (Mathijs), as recommended: a service with a port keeps loopback,
and the docs say so; `egress` in a pod loses the address range of the pods.

## Changelog

- 2027-01-01: drafted and adopted as CIP-118.
