// 按需提权：主程序全程保持普通权限；只有当用户点了提权窗口（如 argus-admin.exe）
// 的分屏区域时，才用 ShellExecuteW("runas") 拉起**自身的高权限副本**去执行摆放。
//
// 副本只干一件事、只认固定参数（窗口句柄 + 屏序号 + 槽位，或关闭只要窗口句柄），
// 校验目标后干完即退，不常驻、不监听、不接受任意坐标。主程序用进程退出码拿结果：
//   0 = 已摆好 / 已发出关闭请求 / 2 = 操作失败 / 3 = 参数或目标窗口校验失败
//
// 为什么不做常驻提权（计划任务 schtasks /RL HIGHEST）：本工具平时只轮播壁纸和分屏，
// 没理由整个生命周期都挂最高权限；按需提权的代价只是每次动提权窗口时确认一次 UAC。

use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, GetLastError, HWND,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, PCWSTR};

use crate::{display, layout, screen, window};

/// 一次按需提权操作的结果。
pub enum Outcome {
    Ok,
    Cancelled,
    Failed(String),
}

/// 拉起隐藏的高权限副本执行 `params`，等它退出后返回退出码。
/// UAC 被拒绝 / 启动失败 / 超时返回 `Err(Outcome)`，正常退出返回 `Ok(退出码)`。
///
/// 放到独立线程调用是为了不卡住 Slint 事件循环：UAC 弹窗要等用户点，期间选择层
/// 仍应保持重绘与「点外面收起」可用。
fn run_elevated_child(params: &str) -> Result<u32, Outcome> {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Err(Outcome::Failed(format!("取不到自身路径：{e}"))),
    };
    let file_h = HSTRING::from(exe.as_os_str());
    let verb_h = HSTRING::from("runas");
    let params_h = HSTRING::from(params);

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = PCWSTR(verb_h.as_ptr());
    info.lpFile = PCWSTR(file_h.as_ptr());
    info.lpParameters = PCWSTR(params_h.as_ptr());
    info.lpDirectory = PCWSTR::null();
    info.nShow = SW_HIDE.0;

    let res = unsafe { ShellExecuteExW(&mut info) };
    if let Err(e) = res {
        // 用户点了 UAC 的"否"：GetLastError 是 ERROR_CANCELLED(1223)，
        // ShellExecuteExW 的错误码是 HRESULT_FROM_WIN32(1223) = 0x800704C7
        let code = unsafe { GetLastError() };
        let hres = e.code().0 as u32;
        if code == ERROR_CANCELLED || hres == 0x8007_04C7 {
            return Err(Outcome::Cancelled);
        }
        return Err(Outcome::Failed(format!("无法启动管理员授权（错误 {}）", code.0)));
    }

    let proc = info.hProcess;
    if proc.is_invalid() {
        return Err(Outcome::Failed("系统没有返回管理员副本的进程句柄".into()));
    }
    unsafe {
        // 副本只做一次操作，正常情况下几十毫秒就退出；15 秒只是防卡死
        let waited = WaitForSingleObject(proc, 15_000);
        let mut code = 0u32;
        let got = GetExitCodeProcess(proc, &mut code).is_ok();
        let _ = CloseHandle(proc);
        if waited.0 != 0 {
            return Err(Outcome::Failed("等待管理员操作超时".into()));
        }
        if !got {
            return Err(Outcome::Failed("读不到管理员操作结果".into()));
        }
        Ok(code)
    }
}

/// 主程序（UI 线程之外的线程）调用：拉起隐藏的高权限副本摆放窗口，等它退出后返回结果。
pub fn place_via_uac(hwnd_raw: isize, monitor: usize, slot: &str) -> Outcome {
    let params = format!("--elevated-place {hwnd_raw} {monitor} {slot}");
    let code = match run_elevated_child(&params) {
        Ok(c) => c,
        Err(o) => return o,
    };
    match code {
        0 => Outcome::Ok,
        2 => Outcome::Failed("管理员副本摆放失败（目标窗口拒绝移动或已关闭）".into()),
        3 => Outcome::Failed("管理员副本校验目标窗口失败（窗口可能已关闭）".into()),
        n => Outcome::Failed(format!("管理员副本异常退出（代码 {n}）")),
    }
}

/// 主程序（UI 线程之外的线程）调用：拉起高权限副本向提权窗口发 `WM_CLOSE`。
/// 普通权限进程直接 `PostMessage` 会被 UIPI 拦成 ACCESS_DENIED，只能这样按需提权。
pub fn close_via_uac(hwnd_raw: isize) -> Outcome {
    let params = format!("--elevated-close {hwnd_raw}");
    let code = match run_elevated_child(&params) {
        Ok(c) => c,
        Err(o) => return o,
    };
    match code {
        0 => Outcome::Ok,
        2 => Outcome::Failed("管理员副本关闭窗口失败（目标窗口拒绝关闭）".into()),
        3 => Outcome::Failed("管理员副本校验目标窗口失败（窗口可能已关闭）".into()),
        n => Outcome::Failed(format!("管理员副本异常退出（代码 {n}）")),
    }
}

/// 主程序（UI 线程之外的线程）调用：拉起高权限副本强制结束窗口所属进程。
/// 提权进程对普通权限 `OpenProcess(PROCESS_TERMINATE)` 同样会被拒绝，只能按需提权。
pub fn kill_via_uac(hwnd_raw: isize) -> Outcome {
    let params = format!("--elevated-kill {hwnd_raw}");
    let code = match run_elevated_child(&params) {
        Ok(c) => c,
        Err(o) => return o,
    };
    match code {
        0 => Outcome::Ok,
        2 => Outcome::Failed("管理员副本结束进程失败（权限不足或被安全软件拦截）".into()),
        3 => Outcome::Failed("管理员副本校验目标窗口失败（窗口可能已关闭，或目标是受保护进程）".into()),
        n => Outcome::Failed(format!("管理员副本异常退出（代码 {n}）")),
    }
}

/// 高权限副本入口：`--elevated-place <hwnd> <monitor> <slot>`。
///
/// 返回进程退出码；调用方在 main.rs 里拿它直接 `std::process::exit`。
/// 这里不初始化 Slint、不碰单实例互斥量 —— 副本只是一次性干活的，不能在
/// 用户已运行主程序时被单实例逻辑拦成"第二实例"。
pub fn run_helper(args: &[String]) -> i32 {
    screen::make_dpi_aware();

    let Some(hwnd_raw) = args.first().and_then(|s| s.parse::<isize>().ok()) else {
        return 3;
    };
    let Some(monitor) = args.get(1).and_then(|s| s.parse::<usize>().ok()) else {
        return 3;
    };
    let Some(slot) = args.get(2).and_then(|s| layout::Slot::parse(s)) else {
        return 3;
    };

    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    // 只接受"别人的、可见的、带标题栏的顶层应用窗口"；桌面/任务栏/工具窗一律拒绝
    let Some(info) = window::inspect(hwnd) else {
        return 3;
    };
    let Some(mon) = display::enumerate().into_iter().find(|m| m.index == monitor) else {
        return 3;
    };

    let zone = layout::zone(mon.work, slot);
    match window::place(&info, zone, slot == layout::Slot::Full, mon.dpi) {
        Ok(_) => 0,
        Err(_) => 2,
    }
}

/// 高权限副本入口：`--elevated-close <hwnd>`。校验目标同样是「别人的、可见的、
/// 带标题栏的顶层应用窗口」，然后向它发一条 `WM_CLOSE` 就退出。
/// 退出码：0 = 请求已发出 / 2 = 发送失败 / 3 = 参数或目标窗口校验失败。
pub fn run_close_helper(args: &[String]) -> i32 {
    let Some(hwnd_raw) = args.first().and_then(|s| s.parse::<isize>().ok()) else {
        return 3;
    };
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    if window::inspect(hwnd).is_none() {
        return 3;
    }
    match window::request_close(hwnd) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}

/// 高权限副本入口：`--elevated-kill <hwnd>`。校验目标仍是「别人的、可见的、
/// 带标题栏的顶层应用窗口」且不在保护名单里，然后强制结束该窗口所属进程。
/// 退出码：0 = 已结束 / 2 = 结束失败 / 3 = 参数、目标校验或保护名单拒绝。
pub fn run_kill_helper(args: &[String]) -> i32 {
    let Some(hwnd_raw) = args.first().and_then(|s| s.parse::<isize>().ok()) else {
        return 3;
    };
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let Some(info) = window::inspect(hwnd) else {
        return 3;
    };
    if window::kill_blocked_reason(&info).is_some() {
        return 3;
    }
    match window::kill_process(&info) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}
