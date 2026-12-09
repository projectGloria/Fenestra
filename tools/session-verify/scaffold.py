"""Launcher/child split smoke test (scaffolding commit).

python tools/session-verify/scaffold.py [--signal ws://127.0.0.1:8787/room/] [--target primary]
"""
import argparse, os, subprocess, sys, tempfile, time
sys.path.insert(0, os.path.dirname(__file__))
from launcher import *
import json as _j
def joined(out):
    for line in out.splitlines():
        try:
            m = _j.loads(_j.loads(line).get('msg', '{}'))
        except Exception:
            continue
        if m.get('type') == 'joined':
            return True
    return False

ap = argparse.ArgumentParser()
ap.add_argument("--exe", default="target/release/fenestra.exe")
ap.add_argument("--signal", default="ws://127.0.0.1:8787/room/")
ap.add_argument("--target", default="primary")
a = ap.parse_args()
tmp = tempfile.mkdtemp(prefix="fenestra-scaffold-")
here = os.path.dirname(os.path.abspath(__file__))
results = []
def check(name, ok, detail=""):
    results.append(ok); print(f"[{'PASS' if ok else 'FAIL'}] {name} {detail}")

L = Launcher(a.exe, os.path.join(tmp, "settings.json"), a.signal, a.target, log=os.path.join(tmp, "child.log"))
time.sleep(2)
base = L.mem()
check("launcher idle at startup < 15 MB", base < 15, f"{base:.2f} MB, threads {thread_count(L.pid)}")

# Session 1: create a room.
L.cmd(ID_SHARE)
child = L.wait(L.child, 5)
check("Share spawns fenestra-session.exe", bool(child), f"pid {child}")
room = L.wait(lambda: L.settings_json().get("room_code"), 15)
check("child reports room code once; launcher stores it", bool(room), f"room {room}, token stored DPAPI: {bool(L.settings_json().get('host_token_dpapi'))}")
time.sleep(3)
v = subprocess.run(["node", os.path.join(here, "viewer.mjs"), a.signal, room or "xxxxxx", "2"], capture_output=True, text=True).stdout
check("viewer can join the hosted room", joined(v), v.strip().replace("\n", " | ")[:160])
cm = private_mb(child) if child else None
print(f"       child PrivateUsage while sharing: {cm and round(cm, 2)} MB")
L.cmd(ID_STOP)
gone = L.wait(lambda: L.child() is None, 8)
check("Stop ends the child", bool(gone))
st = L.wait(lambda: L.text() if "ended" in L.text().lower() else None, 3)
check("launcher status after stop", st == "Session ended.", repr(st))
time.sleep(1.5)
after = L.mem()
check("launcher after session < 15 MB", after < 15, f"{after:.2f} MB (startup {base:.2f}, delta {after-base:+.3f}), threads {thread_count(L.pid)}")

# Session 2: re-authenticate as host of the same room.
L.cmd(ID_SHARE)
L.wait(L.child, 5); time.sleep(3)
v = subprocess.run(["node", os.path.join(here, "viewer.mjs"), a.signal, room or "xxxxxx", "2"], capture_output=True, text=True).stdout
check("second session re-joins the same room with the stored host_token", joined(v) and L.settings_json().get("room_code") == room, f"room {L.settings_json().get('room_code')}")

# Crash: kill the child.
c = L.child()
subprocess.run(["taskkill", "/F", "/PID", str(c)], capture_output=True)
st = L.wait(lambda: L.text() if "unexpectedly" in L.text() else None, 5)
check("child crash -> 'session ended unexpectedly', back to idle", bool(st), repr(st or L.text()))
time.sleep(1.5)
after2 = L.mem()
check("launcher after crash < 15 MB", after2 < 15, f"{after2:.2f} MB, threads {thread_count(L.pid)}")
L.quit()
print("child log:", os.path.join(tmp, "child.log"))
print("ALL PASS" if all(results) else "FAILURES")
sys.exit(0 if all(results) else 1)
