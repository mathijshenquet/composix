# Replace a service without a gap

`cix up` normally stops the old version and starts the new one. For most
services that is fine. This guide is for a service that needs time to warm up,
or that must never be active twice.

As in [A service on a real host](on-a-host.md), every command here is run in a
virtual machine and compared with this page
(`nix build .#checks.x86_64-linux.guide-without-a-gap`).

## The idea

Two versions may run side by side for a while. One of them holds a *lease*, and
only that one does the work. **The program decides when the lease moves.** cix
starts the new version, waits for it, and remembers which one to start after a
reboot.

The program keeps seven promises:

1. It says `READY=1` when it holds the lease, and not before.
2. As `candidate` it waits for the lease, or asks the holder for it.
3. As `target` it takes the lease if it is free. If another instance has it, it
   exits with status 0.
4. It exits with status 0 when it has given the lease away and is done.
5. Two instances are never active together.
6. The lease ends when its holder dies.
7. It exits when it gets SIGTERM. In its own PID namespace the program is
   process 1, and the kernel gives process 1 no signal that it does not handle:
   without a handler it would ignore the stop signal.

cix tells the program which case it is in, in `CIX_ROLE`.

## A program that does this

`alerts` sends messages, so two active copies would send everything twice. Its
lease is a lock on a file. The kernel drops that lock when the process dies,
which is promise 6.

A candidate warms up, creates the file `asked`, and waits for the lock. The
holder sees the file, stops sending, and lets go.

#### `alerts.py`

```python
#!/usr/bin/env python3
import fcntl
import os
import signal
import socket
import sys
import time

STATE = "/var/lib/alerts"
VERSION = os.environ["VERSION"]
me = os.environ["CIX_INSTANCE"]
candidate = os.environ["CIX_ROLE"] == "candidate"


def ready():
    address = os.environ["NOTIFY_SOCKET"]
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.sendto(b"READY=1", "\0" + address[1:] if address[0] == "@" else address)


def log(event):
    with open(f"{STATE}/log", "a") as file:
        file.write(f"{time.time():.3f} {VERSION} {event}\n")


signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))  # promise 7
lease = open(f"{STATE}/lease", "a")
asked = f"{STATE}/asked"
if candidate:
    time.sleep(float(os.environ["WARM_UP"]))  # a real service catches up here
    if VERSION == "broken":
        sys.exit("cannot start")
    open(asked, "w").close()
    fcntl.flock(lease, fcntl.LOCK_EX)
else:
    try:
        fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(0)

# Whoever asked has the lease now, or died while it waited.
if os.path.exists(asked):
    os.unlink(asked)
log("active")
ready()
while not os.path.exists(asked):
    log("sends")
    time.sleep(0.1)
log("passive")
fcntl.flock(lease, fcntl.LOCK_UN)
print(f"{me} gave the lease away", flush=True)
```

#### `Cixfile`

```dockerfile
FROM github:NixOS/nixpkgs/nixos-unstable AS pkgs

SERVICE alerts
IMPORT ${pkgs.coreutils} ${pkgs.python3}
COPY alerts.py /bin/alerts
START alerts
ENV VERSION=
ENV WARM_UP=3
STATEDIR /var/lib/alerts
READINESS notify IN 30s
```

`READINESS` is `notify`: the program says `READY` itself once it holds the
lease. An HTTP or TCP probe would not do, since both versions share the
network and the old one answers it too; cix refuses `handover` with one.

`handover` in the compose file turns this way of updating on. `within` is how
long `cix up` waits for the new version. The first `cix up` of a service waits
as long, but nothing runs before it to keep: a first version that is not ready
in time stops, as a service without `handover` would. Turning it on for a service that runs
already has a gap, once: cix stops the service and then starts it as blue.
`cix up` and `cix compose diff` say so.

#### `compose.json`

```json
{
  "cixCompose": 1,
  "name": "weather",
  "children": {
    "alerts": {
      "item": "weather/alerts:v1",
      "env": { "VERSION": "one" },
      "handover": { "within": "20s" }
    }
  }
}
```

```console
$ cix build . --namespace weather -t v1 > /dev/null
$ cix up compose.json > /dev/null 2>&1
$ systemctl is-active cix-weather-alerts@blue cix-weather-alerts@green
active
inactive
```

## An update

```console
$ jq '.children.alerts.env.VERSION = "two"' compose.json > next.json && mv next.json compose.json
$ cix up compose.json > /dev/null 2>&1
$ until [ "$(systemctl is-active cix-weather-alerts@blue cix-weather-alerts@green | xargs)" = "inactive active" ]; do sleep 1; done; \
  systemctl is-active cix-weather-alerts@blue cix-weather-alerts@green
inactive
active
```

The log shows who was active, in order. There is one change, and no moment with
two:

```console
$ sort -s -n /var/lib/cix-weather-alerts/var/lib/alerts/log | grep -v sends | cut -d' ' -f2-
one active
one passive
two active
```

The new version took three seconds to warm up. The old one went on sending
meanwhile, so the longest silence is far shorter than that:

```console
$ sort -s -n /var/lib/cix-weather-alerts/var/lib/alerts/log | awk 'p && $1 - p > m { m = $1 - p } { p = $1 } END { print (m < 1 ? "under 1 s" : m " s") }'
under 1 s
```

## A new version that never gets ready

The old version does not notice. `cix up` reports the failure:

```console
$ jq '.children.alerts.env.VERSION = "broken"' compose.json > broken.json
$ cix up broken.json > /tmp/up.log 2>&1
[exit 1]
$ systemctl is-active cix-weather-alerts@green; tail -1 /var/lib/cix-weather-alerts/var/lib/alerts/log | cut -d' ' -f2-
active
two sends
```

## A crash and a reboot

A crash brings back the same version:

```console
$ pid=$(systemctl show -P MainPID cix-weather-alerts@green); systemctl kill --signal KILL cix-weather-alerts@green; \
  until [ "$(systemctl show -P MainPID cix-weather-alerts@green)" != "$pid" ] && systemctl is-active --quiet cix-weather-alerts@green; do sleep 1; done; \
  systemctl is-active cix-weather-alerts@green
active
```

So does a reboot. Only the version that held the lease starts:

```console
$ sudo reboot
$ until systemctl is-active --quiet cix-weather-alerts@green; do sleep 1; done; \
  systemctl is-active cix-weather-alerts@blue cix-weather-alerts@green
inactive
active
$ tail -1 /var/lib/cix-weather-alerts/var/lib/alerts/log | cut -d' ' -f2-
two sends
```

`systemctl start cix-weather.target` starts it too. Like any target it waits
until its services are ready, also for a new version that is still getting
ready; `systemctl start --no-block` returns at once.

## Back to the version before

A rollback is a handover too, in the other direction:

```console
$ cix rollback weather > /dev/null 2>&1
$ until grep -v sends /var/lib/cix-weather-alerts/var/lib/alerts/log | tail -1 | grep -q 'one active'; do sleep 1; done; \
  sort -s -n /var/lib/cix-weather-alerts/var/lib/alerts/log | grep -v sends | tail -2 | cut -d' ' -f2-
two passive
one active
```
