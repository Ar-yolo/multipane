# 独立核对窗口位置：不依赖被测程序的输出，用纯 Win32 自己枚举一遍。
import ctypes, sys
from ctypes import wintypes as wt

u = ctypes.windll.user32
k = ctypes.windll.kernel32
ps = ctypes.windll.psapi
ctypes.windll.user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))

WNDENUMPROC = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)

def exe_of(pid):
    h = k.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
    if not h:
        return ""
    buf = ctypes.create_unicode_buffer(512)
    size = wt.DWORD(512)
    ok = k.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(size))
    k.CloseHandle(h)
    if not ok:
        return ""
    return buf.value.replace("\\", "/").rsplit("/", 1)[-1].lower()

def targets(names):
    out = []
    def cb(hwnd, lp):
        if not u.IsWindowVisible(hwnd):
            return True
        n = u.GetWindowTextLengthW(hwnd)
        if n <= 0:
            return True
        pid = wt.DWORD()
        u.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        e = exe_of(pid.value)
        if e in names:
            r = wt.RECT()
            u.GetWindowRect(hwnd, ctypes.byref(r))
            t = ctypes.create_unicode_buffer(n + 1)
            u.GetWindowTextW(hwnd, t, n + 1)
            out.append((e, hwnd, (r.left, r.top, r.right - r.left, r.bottom - r.top), t.value, bool(u.IsZoomed(hwnd))))
        return True
    u.EnumWindows(WNDENUMPROC(cb), 0)
    return out

names = set(a if a.endswith('.exe') else a + '.exe' for a in sys.argv[1:])
for e, hwnd, rect, title, zoomed in targets(names):
    print(f"{e:<20} hwnd={hwnd:<10} rect={rect[0]},{rect[1]} {rect[2]}x{rect[3]} zoomed={zoomed}  {title[:40]}")
print("count", len(targets(names)))
