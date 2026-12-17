//! 自绘托盘菜单的 Windows 侧支持。
//!
//! 三件事：
//! 1. 从 Slint 的托盘隐藏窗口那里截获右键——Slint 的 `SystemTrayIcon` 只暴露
//!    左键 `clicked`，右键直接交给 `TrackPopupMenu`，没有任何回调。这里用
//!    `SetWindowLongPtrW(GWLP_WNDPROC)` 子类化那个隐藏窗口，把右键消息拦下来
//!    换成我们自己的窗口（其余消息原样转发）。
//! 2. 用 DWM 给菜单窗口做圆角 + 细边框，不依赖透明窗口，软件渲染器也能用。
//! 3. 按光标位置把菜单摆在任务栏上方，并按显示器工作区夹紧。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, GWLP_WNDPROC, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, WM_APP,
    WM_CONTEXTMENU, WM_RBUTTONUP, WNDPROC,
};

/// Slint 托盘隐藏窗口的类名（i-slint-core/items/system_tray/windows.rs 里的常量）。
/// 升级 Slint 时若改了名，`install_hook` 会返回 false，右键退回原生菜单，不会崩。
const SLINT_TRAY_CLASS: &str = "SlintSystemTrayWindow";
/// Slint 托盘回调消息 = WM_APP + 1，`wparam` 是图标 uid（它是 1）。
const WM_TRAYICON: u32 = WM_APP + 1;
const TRAY_UID: usize = 1;
/// 菜单窗口标题（无边框下不可见，只用于定位窗口）。
const MENU_TITLE: &str = "MultipaneMenu";

static ORIG_PROC: AtomicIsize = AtomicIsize::new(0);
static LAST_RCLICK: AtomicU64 = AtomicU64::new(0);

// 托盘隐藏窗口的消息在 Slint 事件循环线程上派发，所以回调放线程局部即可，
// 不需要 Send；顺带避开了「用 Sender + 监听线程」那套额外常驻线程的开销。
thread_local! {
    static ON_RIGHT_CLICK: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 按类名 / 标题找本进程自己的窗口
//
// 不能用 FindWindowW：它跨进程搜索，托盘窗口的类名在本进程每个实例里都一样，
// 于是会抓到另一个正在运行的实例的窗口 —— 对别人的窗口调 GetWindowLongPtrW
// 拿 WNDPROC 只会返回 0，子类化必然失败。
// ---------------------------------------------------------------------------

struct FindCtx<'a> {
    needle: &'a [u16],
    by_class: bool,
    result: Option<HWND>,
}

unsafe extern "system" fn find_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut FindCtx) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != unsafe { GetCurrentProcessId() } {
        return BOOL(1);
    }
    let mut buf = [0u16; 128];
    let n = unsafe {
        if ctx.by_class {
            GetClassNameW(hwnd, &mut buf)
        } else {
            GetWindowTextW(hwnd, &mut buf)
        }
    } as usize;
    if n > 0 && &buf[..n] == ctx.needle {
        ctx.result = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

fn own_window(needle: &[u16], by_class: bool) -> Option<HWND> {
    let mut ctx = FindCtx {
        needle,
        by_class,
        result: None,
    };
    unsafe {
        let _ = EnumWindows(Some(find_proc), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.result
}

fn own_window_by_class(name: &str) -> Option<HWND> {
    let v: Vec<u16> = name.encode_utf16().collect();
    own_window(&v, true)
}

fn own_window_by_title(name: &str) -> Option<HWND> {
    let v: Vec<u16> = name.encode_utf16().collect();
    own_window(&v, false)
}

/// 子类化 Slint 的托盘窗口，`on_right_click` 在右键抬起时被调用（事件循环线程）。
pub fn install_hook(on_right_click: Rc<dyn Fn()>) -> bool {
    ON_RIGHT_CLICK.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            *g = Some(on_right_click);
        }
    });

    // Slint 的托盘隐藏窗口要到事件循环开始后才真正建出来，调用方负责重试
    let Some(hwnd) = own_window_by_class(SLINT_TRAY_CLASS) else {
        return false;
    };

    let orig = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
    if orig == 0 {
        return false;
    }
    ORIG_PROC.store(orig, Ordering::SeqCst);
    unsafe {
        let proc_addr = hook_proc as *const () as isize;
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc_addr)
    };
    true
}

unsafe extern "system" fn hook_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAYICON && wparam.0 == TRAY_UID {
        // 默认版本下鼠标事件塞在 lparam 低 16 位
        let event = (lparam.0 as u32) & 0xFFFF;
        if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
            // 这两个消息可能连着来，去重，否则菜单会开了又关
            let now = now_ms();
            if now.saturating_sub(LAST_RCLICK.load(Ordering::Relaxed)) > 200 {
                LAST_RCLICK.store(now, Ordering::Relaxed);
                // 先克隆再调用：回调里可能重入消息泵，持有借用会 panic
                let cb = ON_RIGHT_CLICK.with(|c| c.borrow().clone());
                if let Some(f) = cb {
                    f();
                }
            }
            return LRESULT(0);
        }
    }

    let orig = ORIG_PROC.load(Ordering::SeqCst);
    if orig != 0 {
        let f: WNDPROC = unsafe { std::mem::transmute(orig) };
        return unsafe { CallWindowProcW(f, hwnd, msg, wparam, lparam) };
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 找到菜单窗口（必须在它第一次 show 之后调用）。
pub fn find_menu_window() -> Option<HWND> {
    own_window_by_title(MENU_TITLE)
}

/// 找到 Slint 的托盘隐藏窗口（自测时用来模拟右键消息）。
pub fn tray_window() -> Option<HWND> {
    own_window_by_class(SLINT_TRAY_CLASS)
}

/// 模拟一次托盘右键：往隐藏窗口投递与 Shell_NotifyIcon 完全一致的消息。
pub fn post_fake_right_click(hwnd: HWND) -> bool {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::PostMessageW(
            Some(hwnd),
            WM_TRAYICON,
            WPARAM(TRAY_UID),
            LPARAM(WM_RBUTTONUP as isize),
        )
    }
    .is_ok()
}

/// 取窗口矩形（物理像素）。
pub fn window_rect(hwnd: HWND) -> (i32, i32, i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut r);
    }
    (r.left, r.top, r.right - r.left, r.bottom - r.top)
}

/// DWM 圆角 + 1px 细边框。Win10 上 DWM 没有这个属性，调用失败就当方形，不影响功能。
pub fn style_rounded(hwnd: HWND) {
    unsafe {
        let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        // COLORREF = 0x00BBGGRR，#2b3240
        let border: u32 = 0x0040_322b;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// 按光标把菜单摆在任务栏上方（右边缘对齐光标，底边高于光标），并夹紧到工作区。
pub fn place_near_cursor(hwnd: HWND, w: i32, h: i32) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }

    let mut x = pt.x + 12 - w;
    let mut y = pt.y - h - 8;

    let mon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let work: RECT = if unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        mi.rcWork
    } else {
        RECT { left: 0, top: 0, right: 0, bottom: 0 }
    };
    if work.right > work.left && work.bottom > work.top {
        x = x.clamp(work.left + 4, (work.right - w - 4).max(work.left + 4));
        y = y.clamp(work.top + 4, (work.bottom - h - 4).max(work.top + 4));
    }

    // 窗口此时是隐藏的：先摆好位置再 show，避免先出现在默认位置再跳一下
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

pub fn activate(hwnd: HWND) {
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn foreground() -> HWND {
    unsafe { GetForegroundWindow() }
}

/// 自测用：把光标挪到指定位置（只定位，不注入点击）
pub fn move_cursor(x: i32, y: i32) {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y);
    }
}

/// 自测用：把前台窗口交给桌面，验证菜单的失焦自动收起
pub fn focus_desktop() {
    unsafe {
        let shell = windows::Win32::UI::WindowsAndMessaging::GetShellWindow();
        if !shell.is_invalid() {
            let _ = SetForegroundWindow(shell);
        }
    }
}
