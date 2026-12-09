"""Drive fenestra.exe (the launcher) from outside and measure it.

Uses only the documented test hooks (docs/IPC.md): WM_COMMAND ids posted to the
window of class "FenestraLauncher", the status label (control id 130), and the
settings file. Memory is PrivateUsage via GetProcessMemoryInfo.
"""
import ctypes, ctypes.wintypes as wt, json, os, subprocess, time

u32, k32, psapi = ctypes.windll.user32, ctypes.windll.kernel32, ctypes.windll.psapi
WM_COMMAND, WM_GETTEXT = 0x0111, 0x000D
ID_SHARE, ID_WATCH, ID_STOP, ID_QUIT = 101, 102, 103, 104
ID_STATUS, ID_LINK = 130, 131

class PMC(ctypes.Structure):
    _fields_ = [("cb", wt.DWORD), ("PageFaultCount", wt.DWORD)] + [(n, ctypes.c_size_t) for n in (
        "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage", "QuotaPagedPoolUsage",
        "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage", "PagefileUsage", "PeakPagefileUsage", "PrivateUsage")]

class PE32(ctypes.Structure):
    _fields_ = [("dwSize", wt.DWORD), ("cntUsage", wt.DWORD), ("th32ProcessID", wt.DWORD), ("th32DefaultHeapID", ctypes.c_size_t),
                ("th32ModuleID", wt.DWORD), ("cntThreads", wt.DWORD), ("th32ParentProcessID", wt.DWORD), ("pcPriClassBase", ctypes.c_long),
                ("dwFlags", wt.DWORD), ("szExeFile", ctypes.c_wchar * 260)]

def private_mb(pid):
    h = k32.OpenProcess(0x1000 | 0x0010, False, pid)
    if not h:
        return None
    pmc = PMC(); pmc.cb = ctypes.sizeof(PMC)
    ok = psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb)
    k32.CloseHandle(h)
    return pmc.PrivateUsage / 1048576 if ok else None

def thread_count(pid):
    return next((p.cntThreads for p in processes() if p.th32ProcessID == pid), None)

def processes():
    snap = k32.CreateToolhelp32Snapshot(0x2, 0)
    e = PE32(); e.dwSize = ctypes.sizeof(PE32); out = []
    ok = k32.Process32FirstW(snap, ctypes.byref(e))
    while ok:
        c = PE32(); ctypes.pointer(c)[0] = e; out.append(c)
        ok = k32.Process32NextW(snap, ctypes.byref(e))
    k32.CloseHandle(snap)
    return out

def children(pid, name="fenestra-session.exe"):
    return [p.th32ProcessID for p in processes() if p.th32ParentProcessID == pid and p.szExeFile.lower() == name]

class Launcher:
    def __init__(self, exe, settings, signal, target="primary", log=None, extra=()):
        args = [os.path.abspath(exe), "--settings", settings, "--signal", signal, "--target", target, "--hidden", *extra]
        if log:
            args += ["--child-log", log]
        self.settings = settings
        self.proc = subprocess.Popen(args)
        self.pid = self.proc.pid
        self.hwnd = None
        t0 = time.time()
        while time.time() - t0 < 10 and not self.hwnd:
            self.hwnd = self._find()
            time.sleep(0.05)
        assert self.hwnd, "launcher window not found"

    def _find(self):
        found = []
        @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
        def cb(h, _):
            pid = wt.DWORD(); u32.GetWindowThreadProcessId(h, ctypes.byref(pid))
            buf = ctypes.create_unicode_buffer(64); u32.GetClassNameW(h, buf, 64)
            if pid.value == self.pid and buf.value == "FenestraLauncher":
                found.append(h)
            return True
        u32.EnumWindows(cb, 0)
        return found[0] if found else None

    def cmd(self, id_):
        u32.PostMessageW(self.hwnd, WM_COMMAND, id_, 0)

    def text(self, ctl=ID_STATUS):
        h = u32.GetDlgItem(self.hwnd, ctl)
        buf = ctypes.create_unicode_buffer(512)
        u32.SendMessageW(h, WM_GETTEXT, 512, buf)
        return buf.value

    def mem(self):
        return private_mb(self.pid)

    def child(self):
        c = children(self.pid)
        return c[0] if c else None

    def settings_json(self):
        try:
            return json.load(open(self.settings, encoding="utf-8"))
        except Exception:
            return {}

    def wait(self, pred, timeout, step=0.05):
        t0 = time.time()
        while time.time() - t0 < timeout:
            v = pred()
            if v:
                return v
            time.sleep(step)
        return None

    def quit(self):
        self.cmd(ID_QUIT)
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
