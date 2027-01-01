# A service on a real host

This guide puts two services on a NixOS host and shows what happens when
things go wrong: a crash, a reboot, a bad update. Every command below is run in
a virtual machine as it stands here, and its output is compared with this
page (`nix build .#checks.x86_64-linux.guide-on-a-host`).

The example is a small weather service:

- **`station`** reads the wind speed from a public feed, keeps a history and
  publishes the latest value in shared memory.
- **`alerts`** reads that value and sends a message when the wind is strong. It
  holds a token for the message service.

## Prepare the host

Add cix to the host once. After this, services come, go and change without a
system switch.

```nix
{
  inputs.composix.url = "github:mathijshenquet/composix";
  # in the modules of your host:
  #   inputs.composix.nixosModules.default
  #   { services.cix.enable = true; }
}
```

## Write the services

#### `station.py`

```python
#!/usr/bin/env python3
import os
import signal
import sys
import time
import urllib.request

signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
print("station started", flush=True)
while True:
    with urllib.request.urlopen(os.environ["FEED"], timeout=5) as answer:
        wind = answer.read().decode().strip()
    with open("/var/lib/station/history", "a") as history:
        history.write(wind + "\n")
    with open("/dev/shm/wind.new", "w") as latest:
        latest.write(wind)
    os.chmod("/dev/shm/wind.new", 0o644)
    os.replace("/dev/shm/wind.new", "/dev/shm/wind")
    time.sleep(0.5)
```

#### `alerts.py`

```python
#!/usr/bin/env python3
import os
import signal
import socket
import sys
import time


def ready():
    address = os.environ["NOTIFY_SOCKET"]
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.sendto(b"READY=1", "\0" + address[1:] if address[0] == "@" else address)


signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
token = open(os.environ["TOKEN_FILE"]).read().strip()
limit = float(os.environ["LIMIT"])
print(f"alerts started, limit {limit:g}", flush=True)
ready()
while True:
    try:
        wind = float(open("/dev/shm/wind").read())
    except FileNotFoundError:
        wind = 0
    if wind > limit:
        # A real service would call its message service with the token here.
        with open("/var/lib/alerts/sent", "a") as sent:
            sent.write(f"wind {wind:g} is over {limit:g}\n")
    time.sleep(0.5)
```

Both handle SIGTERM. They must: a service is process 1 in its own process space,
and there a signal without a handler does nothing, so every stop would wait for
its time limit.

`CLAIM egress` lets `station` dial out. `alerts` has no such line, so it has no
network at all.

#### `Cixfile`

```dockerfile
FROM github:NixOS/nixpkgs/nixos-unstable AS pkgs

SERVICE station
IMPORT ${pkgs.coreutils} ${pkgs.python3}
COPY station.py /bin/station
START station
ENV FEED=
STATEDIR /var/lib/station
CLAIM egress

SERVICE alerts
IMPORT ${pkgs.coreutils} ${pkgs.python3}
COPY alerts.py /bin/alerts
START alerts
ENV LIMIT=20
STATEDIR /var/lib/alerts
SECRET token AS TOKEN_FILE
READINESS notify IN 30s
```

`READINESS` tells cix when `alerts` really works: here the program says so itself.
Give every service one. Without it, a service counts as started when it has run
for a second, and an update that breaks it later is not undone.

The compose file holds what depends on this host: addresses, secrets, limits,
and who shares memory with whom.

#### `compose.json`

```json
{
  "cixCompose": 1,
  "name": "weather",
  "children": {
    "station": {
      "item": "weather/station:v1",
      "env": { "FEED": "http://feed:8000/" },
      "shm": { "group": "wind", "size": "16M" },
      "limits": { "memory": "200M", "cpu": "50%" }
    },
    "alerts": {
      "item": "weather/alerts:v1",
      "shm": { "group": "wind", "size": "16M" }
    }
  },
  "secrets": { "token": { "file": "/root/weather/token" } }
}
```

```console
$ install -m 600 /dev/null token && echo example-token > token
$ cix build . --namespace weather -t v1 > /dev/null
$ cix up compose.json > /dev/null
warning: children.station: egress outside a pod dials out over the host network; …
…
$ systemctl is-active cix-weather-station cix-weather-alerts
active
active
```

cix warns about what it cannot close: `station` uses the network of the host. It
can listen nowhere and cannot reach loopback, but it can still reach the host's
other addresses. A pod closes those too.

The wind is 12, under the limit, so nothing is sent yet. The history grows:

```console
$ sleep 3; sort -u /var/lib/cix-weather-station/var/lib/station/history
12
$ cat /var/lib/cix-weather-alerts/var/lib/alerts/sent
cat: …: No such file or directory
[exit 1]
```

## What a service can reach

`cix enter` is not needed to check this; `nsenter` looks through the eyes of the
running process.

The secret belongs to `alerts` only, and neither service sees your home
directory:

```console
$ see() { nsenter -t $(systemctl show -P MainPID cix-weather-$1) -m -- /run/current-system/sw/bin/bash -c "$2"; }; \
  see alerts 'cat /run/credentials/*/token'; see station 'cat /run/credentials/*/token'; see station 'ls /root/weather'
example-token
cat: …: No such file or directory
ls: …
[exit 2]
```

Both see the shared value. The host and everybody else do not:

```console
$ see() { nsenter -t $(systemctl show -P MainPID cix-weather-$1) -m -- /run/current-system/sw/bin/bash -c "$2"; }; \
  see alerts 'cat /dev/shm/wind'; echo; cat /dev/shm/wind
12
cat: /dev/shm/wind: No such file or directory
[exit 1]
```

Files of the host that every user may read stay readable for a service, such as
those on a data disk. `cix up --closed-root compose.json` closes that too: the
service then starts from an empty root with only its own things in it. Use it for
a service that talks to strangers, and give the flag at every `cix up`, since the
next one without it opens the root again. See
[Closed root](../cixfile.md#closed-root).

## A crash

A service that dies comes back, and keeps its data. An exit with status 0 is not
a crash: then it stays down.

```console
$ systemctl show -P MainPID cix-weather-station > /tmp/station.pid
$ systemctl kill --signal KILL cix-weather-station; sleep 4; systemctl is-active cix-weather-station
active
$ [ $(cat /tmp/station.pid) != $(systemctl show -P MainPID cix-weather-station) ] && echo "a new process"
a new process
```

## An update

Change one setting. Only the service that changed restarts:

```console
$ systemctl show -P MainPID cix-weather-station > /tmp/station.pid
$ jq '.children.alerts.env.LIMIT = "10"' compose.json > next.json && mv next.json compose.json
$ cix up compose.json > /dev/null 2>&1
$ systemctl is-active cix-weather-station; \
  [ $(cat /tmp/station.pid) = $(systemctl show -P MainPID cix-weather-station) ] && echo "the same process"
active
the same process
$ until [ -s /var/lib/cix-weather-alerts/var/lib/alerts/sent ]; do sleep 1; done; \
  sort -u /var/lib/cix-weather-alerts/var/lib/alerts/sent
wind 12 is over 10
```

Going back is one command. It builds nothing and needs no network:

```console
$ cix rollback weather > /dev/null
$ journalctl -u cix-weather-alerts -o cat | grep 'alerts started' | tail -1
alerts started, limit 20
```

## An update that fails

This version cannot start, because its limit is not a number. It never gets
ready, so `cix up` fails and puts the old version back:

```console
$ jq '.children.alerts.env.LIMIT = "strong"' compose.json > broken.json
$ cix up broken.json > /tmp/up.log 2>&1
[exit 1]
$ sleep 1; systemctl is-active cix-weather-alerts; journalctl -u cix-weather-alerts -o cat | grep 'alerts started' | tail -1
active
alerts started, limit 20
```

Nothing is stuck. The next good update just works:

```console
$ cix up compose.json > /dev/null 2>&1
$ journalctl -u cix-weather-alerts -o cat | grep 'alerts started' | tail -1
alerts started, limit 10
```

## A reboot

```console
$ sudo reboot
$ until systemctl is-active --quiet cix-weather-alerts; do sleep 1; done; \
  systemctl is-active cix-weather-station cix-weather-alerts
active
active
$ journalctl -b -u cix-weather-alerts -o cat | grep 'alerts started' | tail -1
alerts started, limit 10
```

The version you last activated is back. What you stop stays stopped:

```console
$ cix down weather > /dev/null
$ sudo reboot
$ sleep 5; systemctl is-active cix-weather-station
inactive
[exit 4]
```

Its data is still there for the next `cix up`:

```console
$ sort -u /var/lib/cix-weather-station/var/lib/station/history
12
```
