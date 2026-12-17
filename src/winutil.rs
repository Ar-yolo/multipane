// 窗口前置：Slint 的 show() 不会激活窗口，托盘点击/关于窗口需要显式 SetForegroundWindow。

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, HWND_TOPMOST, SetForegroundWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNORMAL,
};
use windows::core::{HSTRING, PCWSTR};

pub fn bring_to_front(title: &str) {
    let h = HSTRING::from(title);
    unsafe {
        if let Ok(hwnd) = FindWindowW(None, PCWSTR(h.as_ptr())) {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// 已知句柄时的置前：只做"置顶 + 抢焦点"，**不做 ShowWindow(SW_SHOWNORMAL)**。
///
/// SW_SHOWNORMAL 是"还原到正常态"，对隐藏后又被系统压过尺寸的无边框窗口，
/// 会把它恢复成那个错误尺寸（v0.5.3 常驻实例出现过 199×34 只露左上角一块）。
/// 选择层自己已经 show() 过，这里不需要它来显示。
pub fn bring_hwnd_to_front(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
    }
}
