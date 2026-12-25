// 窗口前置：Slint 的 show() 不会激活窗口，托盘点击/关于窗口需要显式 SetForegroundWindow。

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetCursorPos, GetWindowRect, HWND_TOPMOST, SetForegroundWindow, SetWindowPos,
    ShowWindow, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_SHOWNORMAL,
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

/// 计算把宽 `w`、高 `h` 的窗口居中到光标所在显示器工作区时的左上角坐标。
///
/// 用于 show 之前的预摆位：那时还没有 HWND，只能按估计尺寸算个近似中心，
/// 等窗口建出来、尺寸落定后再用 [`center_on_cursor_monitor`] 按实际外框校准。
pub fn center_pos_on_cursor_monitor(w: i32, h: i32) -> Option<(i32, i32)> {
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        let work = mi.rcWork;
        if work.right <= work.left || work.bottom <= work.top {
            return None;
        }
        Some((
            work.left + ((work.right - work.left - w) / 2).max(0),
            work.top + ((work.bottom - work.top - h) / 2).max(0),
        ))
    }
}

/// 把窗口按**当前实际尺寸**居中到光标所在显示器的工作区（避开任务栏）。
///
/// 不改尺寸，只挪位置；读的是 Win32 窗口矩形而不是 Slint 逻辑尺寸 —— 设置窗口
/// 有系统边框，缩放后实际外框比客户区大，按逻辑尺寸算会偏。
pub fn center_on_cursor_monitor(hwnd: HWND) {
    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return;
        }
        let Some((x, y)) = center_pos_on_cursor_monitor(wr.right - wr.left, wr.bottom - wr.top)
        else {
            return;
        };
        let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}
