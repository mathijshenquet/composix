"""Tests the program in docs/guides/without-a-gap.md against the contract of CIP-116, without cix. Run from the repository root, about 10 s."""
import os, re, signal, socket, subprocess, sys, tempfile, time
doc = open("docs/guides/without-a-gap.md").read()
program = re.search(r"#### `alerts.py`\n\n```python\n(.*?)```", doc, re.S).group(1)
d = tempfile.mkdtemp(); path = d + "/alerts.py"
open(path, "w").write(program.replace('"/var/lib/alerts"', repr(d)))
def start(version, role):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM); a = f"{d}/n{time.time()}"; s.bind(a); s.settimeout(30)
    p = subprocess.Popen([sys.executable, path], env={"VERSION": version, "CIX_INSTANCE": version, "CIX_ROLE": role, "WARM_UP": "0.5", "NOTIFY_SOCKET": a}, stdout=subprocess.DEVNULL)
    return p, s
def asked():
    limit = time.monotonic() + 30
    while not os.path.exists(d + "/asked"):
        assert time.monotonic() < limit, "the candidate never asked"
        time.sleep(0.05)
def events(): return [l.split()[1:] for l in open(d + "/log") if "sends" not in l]
one, n1 = start("one", "target"); assert n1.recv(20) == b"READY=1"
extra, _ = start("extra", "target"); assert extra.wait(30) == 0; print("ok target with a busy lease exits 0")
two, n2 = start("two", "candidate"); assert n2.recv(20) == b"READY=1"; assert one.wait(30) == 0
assert events() == [["one","active"],["one","passive"],["two","active"]]; print("ok handover", events())
bad, _ = start("broken", "candidate"); assert bad.wait(30) == 1; assert two.poll() is None; print("ok broken candidate leaves the holder alone")
# a candidate that dies right after it asked
two.send_signal(signal.SIGSTOP); c, _ = start("three", "candidate"); asked(); c.kill(); c.wait(); assert os.path.exists(d + "/asked")
two.send_signal(signal.SIGCONT); assert two.wait(30) == 0
two, n2 = start("two", "target"); assert n2.recv(20) == b"READY=1"; time.sleep(.5); assert two.poll() is None; print("ok restarted target ignores the request of a dead candidate")
# the holder crashes while a candidate waits
two.send_signal(signal.SIGSTOP); c, nc = start("four", "candidate"); asked(); two.kill(); two.wait()
assert nc.recv(20) == b"READY=1"; t, _ = start("two", "target"); assert t.wait(30) == 0; assert c.poll() is None; print("ok holder crash: the candidate takes over, the old target leaves")
c.kill()
