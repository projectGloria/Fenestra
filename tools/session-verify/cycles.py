"""12-cycle launcher + child memory verification (Phase 3).

python tools/session-verify/cycles.py [--signal ws://127.0.0.1:8787/room/] [--target primary] [--n 12]
"""
import argparse, os, sys, tempfile, time
sys.path.insert(0, os.path.dirname(__file__))
from launcher import *

ap = argparse.ArgumentParser()
ap.add_argument("--exe", default="target/release/fenestra.exe")
ap.add_argument("--signal", default="ws://127.0.0.1:8787/room/")
ap.add_argument("--target", default="primary")
ap.add_argument("--n", type=int, default=12)
a = ap.parse_args()

tmp = tempfile.mkdtemp(prefix="fenestra-cycles-")
L = Launcher(a.exe, os.path.join(tmp, "settings.json"), a.signal, a.target, log=os.path.join(tmp, "child.log"))
time.sleep(2.0)
base = L.mem()
print(f"launcher startup baseline: {base:.2f} MB (threads {thread_count(L.pid)})")

after_mems = []
child_mems = []
for i in range(1, a.n + 1):
    L.cmd(ID_SHARE)
    child = L.wait(L.child, 5)
    assert child, f"cycle {i}: child did not spawn"
    L.wait(lambda: L.settings_json().get("room_code"), 15)
    time.sleep(2.0)
    cm = private_mb(child)
    child_mems.append(cm)
    L.cmd(ID_STOP)
    gone = L.wait(lambda: L.child() is None, 8)
    assert gone, f"cycle {i}: child did not stop"
    time.sleep(1.0)
    lm = L.mem()
    after_mems.append(lm)
    print(f"  cycle {i:2d}: child={cm:.2f} MB, launcher_after={lm:.2f} MB (delta {lm - base:+.3f} MB)")

L.quit()
max_after = max(after_mems)
max_delta = max(abs(m - base) for m in after_mems)
ok = (base < 15.0) and (max_after < 15.0) and (max_delta <= 1.0)
print(f"summary: base={base:.2f} MB, max_after={max_after:.2f} MB, max_delta={max_delta:.3f} MB, child_range={min(child_mems):.2f}..{max(child_mems):.2f} MB -> {'PASS' if ok else 'FAIL'}")
sys.exit(0 if ok else 1)
