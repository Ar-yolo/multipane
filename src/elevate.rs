// 按需提权：主程序全程保持普通权限；只有当用户点了提权窗口（如 argus-admin.exe）
// 的分屏区域时，才用 ShellExecuteW("runas") 拉起**自身的高权限副本**去执行摆放。
//
// 副本只干一件事、只认三个参数（窗口句柄 + 屏序号 + 槽位），校验目标后摆完即退，
// 不常驻、不监听、不接受任意坐标。主程序用进程退出码拿结果：
//   0 = 已摆好 / 2 = 摆放失败 / 3 = 参数或目标窗口校验失败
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
    #[allow(dead_code)]
    Cancelled,
    Failed(String),
}

/// 主程序（UI 线程之外的线程）调用：拉起隐藏的高权限副本摆放窗口，等它退出后返回结果。
///
/// 放到独立线程是为了不卡住 Slint 事件循环：UAC 弹窗要等用户点，期间选择层
/// 仍应保持重绘与「点外面收起」可用。
pub fn place_via_uac(hwnd_raw: isize, monitor: usize, slot: &str) -> Outcome {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(format!("取不到自身路径：{e}")),
    };
    let params = format!("--elevated-place {hwnd_raw} {monitor} {slot}");
    let file_h = HSTRING::from(exe.as_os_str());
    let verb_h = HSTRING::from("runas");
    let params_h = HSTRING::from(params.as_str());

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
            return Outcome::Cancelled;
        }
        return Outcome::Failed(format!("无法启动管理员授权（错误 {}）", code.0));
    }

    let proc = info.hProcess;
    if proc.is_invalid() {
        return Outcome::Failed("系统没有返回管理员副本的进程句柄".into());
    }
    unsafe {
        // 副本只做一次 SetWindowPos，正常情况下几十毫秒就退出；15 秒只是防卡死
        let waited = WaitForSingleObject(proc, 15_000);
        let mut code = 0u32;
        let got = GetExitCodeProcess(proc, &mut code).is_ok();
        let _ = CloseHandle(proc);
        if waited.0 != 0 {
            return Outcome::Failed("等待管理员操作超时".into());
        }
        if !got {
            return Outcome::Failed("读不到管理员操作结果".into());
        }
        match code {
            0 => Outcome::Ok,
            2 => Outcome::Failed("管理员副本摆放失败（目标窗口拒绝移动或已关闭）".into()),
            3 => Outcome::Failed("管理员副本校验目标窗口失败（窗口可能已关闭）".into()),
            n => Outcome::Failed(format!("管理员副本异常退出（代码 {n}）")),
        }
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
