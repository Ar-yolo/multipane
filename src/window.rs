// 窗口枚举与摆放。
//
// 核心只有一句：先把目标窗口从最小化/最大化状态还原，再用 SetWindowPos 摆进目标矩形。
// 看起来简单，但有三处必须做对，否则会出现"摆了没反应"或"摆错位置"：
//
// 1. 最大化窗口必须先 SW_RESTORE。系统会记住它的 zoomed 状态，直接 SetWindowPos
//    会被改回铺满整屏 —— 这是最常见的"摆了没效果"。
// 2. 全屏摆放要先 SetWindowPos 把窗口挪到目标屏，再 SW_MAXIMIZE。SW_MAXIMIZE 只会
//    在**窗口当前所在的那块屏**上最大化，不先挪就只是在原屏上最大化。
// 3. 提权窗口动不了。UIPI 会拦掉非提权进程对提权窗口的 SetWindowPos（ACCESS_DENIED），
//    这是内核安全策略，不是权限配置问题。主程序保持普通权限，这类窗口由 `elevate`
//    按需拉起一个高权限副本去摆（见 elevate.rs）；本模块只在副本里放行。

use crate::display;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetDpiForSystem, GetWindowDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
// windows 0.101 把 OpenProcessToken / QueryFullProcessImageNameW 放在 Threading 下，
// 不在 Security / ProcessStatus 里（与旧版 0.5x 的路径不同，照旧路径引用会编译失败）
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, PostMessageW, SetForegroundWindow, SetWindowPos, ShowWindow,
    GA_ROOT, GWL_EXSTYLE, GWL_STYLE, SW_MAXIMIZE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER,
    WINDOWPLACEMENT, WM_CLOSE, WS_CAPTION, WS_EX_TOOLWINDOW,
};
use windows::core::PWSTR;

#[derive(Clone, Debug)]
pub struct WinInfo {
    pub hwnd: HWND,
    pub pid: u32,
    pub title: String,
    /// 小写可执行文件名，如 `chrome.exe`；取不到时为空
    pub exe: String,
    /// 正常位置。最小化窗口给的是 rcNormalPosition，不是 -32000 那个假坐标
    pub rect: RECT,
    pub elevated: bool,
    pub iconic: bool,
}

/// 系统外壳窗口的类名。桌面、任务栏（含副屏任务栏）、通知区域都在这张表里。
///
/// `list()` 与 `foreground()` 各有一套过滤逻辑，早先两处表不一样：`enum_cb` 只排了
/// 三个，`capturable` 排了六个。双屏机器上 `Shell_SecondaryTrayWnd`（副屏任务栏）
/// 因此能混进候选列表 —— 抽成一份就不会再漂。
const SHELL_CLASSES: [&str; 6] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "TrayNotifyWnd",
    "NotifyIconOverflowWindow",
];

fn rect_intersects(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn intersects_any_monitor(rect: RECT) -> bool {
    let mons: Vec<RECT> = display::enumerate().into_iter().map(|m| m.full).collect();
    mons.is_empty() || mons.iter().any(|m| rect_intersects(rect, *m))
}

fn is_shell_class(class: &str) -> bool {
    SHELL_CLASSES.contains(&class)
}

/// 本进程 exe 名，整个生命周期只查一次。
///
/// 每次枚举都现查一次要付一次 `OpenProcess + QueryFullProcessImageName`
/// （热键每按一次就枚举一次，常驻程序里这就是白付的开销）。
fn self_exe() -> &'static str {
    static SELF: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SELF.get_or_init(|| exe_name(std::process::id()))
}

struct Ctx {
    me: u32,
    /// 本程序自己的 exe 名（如 `multipane.exe`）。另起一份实例做自检时，
    /// 只比 pid 会把对方的窗口也算成候选，按名字再排一次
    self_exe: &'static str,
    /// 所有显示器的整屏矩形（物理像素）。枚举一次给整轮过滤复用 ——
    /// 放在窗口循环里每次调 EnumDisplayMonitors 不划算。
    mons: Vec<RECT>,
    out: Vec<WinInfo>,
}

/// 枚举可见、可管理的顶层窗口。
///
/// 过滤顺序有意如此：先花最便宜的调用把绝大多数窗口排掉，再做进程查询与 DWM 查询。
pub fn list() -> Vec<WinInfo> {
    let mut out = list_zorder();
    out.sort_by(|a, b| a.exe.cmp(&b.exe).then(a.title.cmp(&b.title)));
    out
}

/// 与 [`list`] 同源，但保留 EnumWindows 的原生顺序 = Z 序（最上面的在前）。
/// 分屏选择层用这个顺序，因为用户想摆的通常是刚才在看的那个窗口。
pub fn list_zorder() -> Vec<WinInfo> {
    let mut ctx = Ctx {
        me: std::process::id(),
        self_exe: self_exe(),
        mons: display::enumerate().into_iter().map(|m| m.full).collect(),
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.out
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if !IsWindowVisible(hwnd).as_bool() {
            return windows::core::BOOL(1);
        }
        // 只要顶层窗口，子窗口由各自的顶层代理
        if GetAncestor(hwnd, GA_ROOT) != hwnd {
            return windows::core::BOOL(1);
        }
        // 桌面本身也是"顶层可见窗口"，但它不该出现在可摆放列表里
        let class = class_name(hwnd);
        if is_shell_class(&class) {
            return windows::core::BOOL(1);
        }
        // 工具窗（托盘宿主、输入法候选、浮动面板）不是用户想摆的对象
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return windows::core::BOOL(1);
        }
        // 只要"像窗口"的：带标题栏且尺寸正常。
        // 程序自建的隐藏辅助窗（实测 Notepad 有个 1x1 的 "GDI+ Window"）既没标题栏
        // 也没有真实尺寸，不加这两条会被当成可摆放目标。
        // 代价：无边框全屏（WS_POPUP 无 WS_CAPTION）会被排除，需先切窗口化 —— 见 README 已知限制。
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 != WS_CAPTION.0 {
            return windows::core::BOOL(1);
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return windows::core::BOOL(1);
        }
        // 最小化窗口被系统停在 (-32000,-32000) 且尺寸是假的，必须换用"正常位置"，
        // 否则既会被下面的尺寸过滤误杀，摆出来也是错的
        let iconic = IsIconic(hwnd).as_bool();
        if iconic {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                rect = wp.rcNormalPosition;
            }
        }
        // 太小的多半是系统装饰窗口，或是程序自建的隐藏辅助窗（实测 Notepad 有个
        // 1x1 的 "GDI+ Window"，不加这条会被当成可摆放目标）。最小化窗口用的是
        // rcNormalPosition，所以这里仍然按真实尺寸判断
        if rect.right - rect.left < 120 || rect.bottom - rect.top < 80 {
            return windows::core::BOOL(1);
        }
        // 显式要求窗口落在某块屏上。隐藏到托盘的应用常把窗口停到 (-25600,-25600)，
        // 尺寸还可能保持正常大小 —— 只靠尺寸过滤拦不住。
        // 与所有显示器整屏矩形都没有交集，就说明用户现在看不到它，不该出现在候选里。
        if !ctx.mons.is_empty() && !ctx.mons.iter().any(|m| rect_intersects(rect, *m)) {
            return windows::core::BOOL(1);
        }
        // 标题可以为空（部分桌面端应用只给空标题），显示时用 exe 名兜底。
        let title = window_title(hwnd);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == ctx.me {
            return windows::core::BOOL(1);
        }
        // 只排除"本进程"不够：自检命令是另一份 exe，它自己的「分屏管理」窗口
        // 会被当成可摆放目标摆来摆去（实测能把自己摆到副屏去）。
        // 按可执行文件名再排一次，保证选择层里永远只有"别人的窗口"。
        //
        // 进程名查一次就够了 —— 早先这里和下面的 `exe:` 字段各查一次，
        // 每次枚举都是双倍 OpenProcess。
        let exe = exe_name(pid);
        if !ctx.self_exe.is_empty() && exe.eq_ignore_ascii_case(ctx.self_exe) {
            return windows::core::BOOL(1);
        }
        // 被 DWM 隐藏的窗口（UWP 挂起、虚拟桌面另一侧）仍在 IsWindowVisible 里算可见，
        // 摆它们没有意义，还会让面板列表变脏
        if is_cloaked(hwnd) {
            return windows::core::BOOL(1);
        }
        ctx.out.push(WinInfo {
            hwnd,
            pid,
            title,
            exe,
            rect,
            elevated: is_elevated(pid),
            iconic,
        });
        windows::core::BOOL(1)
    }
}

/// 按 exe 名或 pid 查窗口。exe 匹配忽略大小写，`.exe` 可省略。
pub fn find(target: &str) -> Vec<WinInfo> {
    let t = target.trim();
    if t.is_empty() {
        return Vec::new();
    }
    let all = list();
    if let Ok(pid) = t.parse::<u32>() {
        let by_pid: Vec<WinInfo> = all.iter().filter(|w| w.pid == pid).cloned().collect();
        if !by_pid.is_empty() {
            return by_pid;
        }
    }
    let needle = t.to_ascii_lowercase();
    let needle = if needle.ends_with(".exe") {
        needle
    } else {
        format!("{needle}.exe")
    };
    all.into_iter().filter(|w| w.exe == needle).collect()
}

/// 摆放。返回 (摆放前矩形, 摆放后矩形)，便于 CLI 与日志核对是否真的生效。
///
/// 这里有两层修正，都来自实测踩到的坑：
///
/// 1. **非 per-monitor aware 的目标**（老程序）看到的坐标系是"系统 DPI 空间"，
///    Windows 会把我们给的物理像素按 `monitor_dpi / system_dpi` 放大，直接传会摆出
///    成倍的窗口。传之前先换算回它那个空间。
/// 2. **per-monitor aware 但跨 DPI 移动的程序**（如 Explorer、Chrome）收到
///    WM_DPICHANGED 后会按新旧 DPI 比例重设自己的尺寸，于是 954 宽变成 1908。
///    这类程序无法预判，只能摆完实测 —— 偏差超 2% 就把同一个矩形再摆一次
///    （第二次不会再触发跨 DPI 重算，见下面 `kw` / `kh` 那段）。
pub fn place(
    info: &WinInfo,
    zone: RECT,
    maximize: bool,
    monitor_dpi: u32,
) -> Result<(RECT, RECT), String> {
    unsafe {
        // 只有"普通进程不动提权窗口"这一条限制。高权限副本（self_elevated）自己可以摆。
        if info.elevated && !self_elevated() {
            return Err(format!(
                "{} 以管理员权限运行，需要管理员授权才能摆放它的窗口",
                info.exe
            ));
        }
        let before = info.rect;

        // 最大化/最小化都要先还原，否则随后的 SetWindowPos 会被系统改回去
        if IsIconic(info.hwnd).as_bool() || IsZoomed(info.hwnd).as_bool() {
            let _ = ShowWindow(info.hwnd, SW_RESTORE);
        }

        let first = adjust_for_awareness(info.hwnd, zone, monitor_dpi);
        apply(info.hwnd, first, maximize)?;

        // 全屏交给 SW_MAXIMIZE，尺寸由系统决定，不需要纠正
        if maximize {
            let mut after = RECT::default();
            let _ = GetWindowRect(info.hwnd, &mut after);
            return Ok((before, after));
        }

        let mut after = RECT::default();
        let _ = GetWindowRect(info.hwnd, &mut after);
        let want_w = zone.right - zone.left;
        let want_h = zone.bottom - zone.top;
        let got_w = after.right - after.left;
        let got_h = after.bottom - after.top;

        // 偏差超过 2% 就把**同一个矩形**再摆一次。
        //
        // 为什么会偏：目标程序跨屏时收到 WM_DPICHANGED，按新旧 DPI 比例重算了自己的
        // 尺寸（实测 Explorer 954 → 1908，Chrome 1274 → 2470）。这次重算只在
        // "跨 DPI 那一次"发生，此时窗口已经在目标屏上，再摆一次就按原值落定。
        //
        // **不要按实测比例把矩形缩回去**（nw = want_w / k）。第二次摆不会再放大，
        // 缩回去的结果是窗口只有一半宽 —— 比不修更糟。这里吃过一次反向修改的亏。
        let kw = (got_w as f64 / want_w.max(1) as f64).max(0.1);
        let kh = (got_h as f64 / want_h.max(1) as f64).max(0.1);
        if (kw - 1.0).abs() > 0.02 || (kh - 1.0).abs() > 0.02 {
            apply(info.hwnd, zone, false)?;
            let _ = GetWindowRect(info.hwnd, &mut after);
        }

        // 最后一步：把 DWM 的不可见边框推到工作区外，让**可见画面**真正贴边。
        //
        // SetWindowPos 吃的是 GetWindowRect，它比肉眼看到的窗口多出约 8px
        // （阴影 + 拖拽热区）。只按 zone 摆的话，左右分屏会留下"4px 槽位缝 + 8px 边框"
        // ≈ 12px 的空白，看起来就是没贴边。Windows 自己的 Snap 也是把这段推到屏外。
        if let Some(vis) = apply_visual(info.hwnd, zone) {
            after = vis;
        }

        Ok((before, after))
    }
}

/// 让窗口的**可见边界**对齐 `target`，返回对齐后的可见矩形。
///
/// 差值逐边算，不用常数：不同窗口的边框宽度不一样（Explorer 有阴影、某些自绘窗口没有，
/// 缩放比例不同也会变）。取不到 `EXTENDED_FRAME_BOUNDS` 的窗口直接放弃补偿 ——
/// 宁可留 8px 空白，也不能凭猜的偏移量乱摆。
fn apply_visual(hwnd: HWND, target: RECT) -> Option<RECT> {
    use windows::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() || rect.right <= rect.left {
            return None;
        }
        let mut ext = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
            || ext.right <= ext.left
        {
            return None;
        }

        // 已经对齐就别再摆一次：多一次 SetWindowPos 会再触发一轮 WM_WINDOWPOSCHANGED，
        // 某些程序（Explorer）会顺手改自己的尺寸，反而把结果弄乱
        let aligned = (ext.left - target.left).abs() <= 1
            && (ext.top - target.top).abs() <= 1
            && (ext.right - target.right).abs() <= 1
            && (ext.bottom - target.bottom).abs() <= 1;
        if aligned {
            return Some(ext);
        }

        let dl = ext.left - rect.left;
        let dt = ext.top - rect.top;
        let dr = rect.right - ext.right;
        let db = rect.bottom - ext.bottom;
        apply(
            hwnd,
            RECT {
                left: target.left - dl,
                top: target.top - dt,
                right: target.right + dr,
                bottom: target.bottom + db,
            },
            false,
        )
        .ok()?;

        let mut out = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut out as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            Some(out)
        } else {
            None
        }
    }
}

fn apply(hwnd: HWND, r: RECT, maximize: bool) -> Result<(), String> {
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .map_err(|e| format!("SetWindowPos 失败: {e}"))?;
        if maximize {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
    Ok(())
}

/// 目标窗口是否 per-monitor aware。
///
/// 不能用 `ctx == 常量` 比较：`GetWindowDpiAwarenessContext` 返回的是句柄，
/// 实测两个不同的窗口都拿到 34，直接等值比较永远为假。必须走官方比较函数。
fn is_pm_aware(hwnd: HWND) -> bool {
    unsafe {
        let ctx: DPI_AWARENESS_CONTEXT = GetWindowDpiAwarenessContext(hwnd);
        AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool()
            || AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE).as_bool()
    }
}

/// 非 per-monitor aware 时，把物理像素矩形换算到它看到的坐标系。
fn adjust_for_awareness(hwnd: HWND, zone: RECT, monitor_dpi: u32) -> RECT {
    if monitor_dpi == 0 || is_pm_aware(hwnd) {
        return zone;
    }
    let sys = unsafe { GetDpiForSystem() } as f64;
    let k = sys / monitor_dpi as f64;
    RECT {
        left: (zone.left as f64 * k).round() as i32,
        top: (zone.top as f64 * k).round() as i32,
        right: (zone.right as f64 * k).round() as i32,
        bottom: (zone.bottom as f64 * k).round() as i32,
    }
}

fn window_title(hwnd: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(hwnd);
        if n <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (n + 1) as usize];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut v: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut v as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && v != 0
}

/// 进程映像名（小写，只留文件名）。
fn exe_name(pid: u32) -> String {
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(
            proc,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(proc);
        if r.is_err() {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}

/// 提权判定。
///
/// 非提权进程对提权进程查询 TokenElevation 通常拿不到 token（ACCESS_DENIED），
/// 所以"打不开 token"本身就是最强的提权信号，比再查一遍进程完整性等级更直接。
fn is_elevated(pid: u32) -> bool {
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        // 用 zeroed 而不是 ::default()，避免依赖各 handle 类型是否实现 Default
        let mut token: HANDLE = std::mem::zeroed();
        let opened = OpenProcessToken(proc, TOKEN_QUERY, &mut token);
        let elevated = if opened.is_err() {
            true
        } else {
            let mut info: TOKEN_ELEVATION = std::mem::zeroed();
            let mut ret = 0u32;
            let got = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut info as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret,
            );
            let _ = CloseHandle(token);
            got.is_ok() && info.TokenIsElevated != 0
        };
        let _ = CloseHandle(proc);
        elevated
    }
}

/// 我们自己是否提权（面板据此决定要不要走按需提权）
///
/// 进程生命周期内不会变，缓存一次可省掉每次判断一次 OpenProcess + Token 查询。
pub fn self_elevated() -> bool {
    static SELF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SELF.get_or_init(|| is_elevated(std::process::id()))
}

/// 当前前台窗口，排除本进程。用于托盘菜单弹出后仍能拿到"用户原本在用的窗口"。
pub fn foreground() -> Option<WinInfo> {
    let hwnd = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    // 前台未必都是应用窗口：点通知区域时前台会变成任务栏，摆它等于什么都没做
    if !capturable(hwnd) {
        return None;
    }
    let mut rect = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
    }
    Some(WinInfo {
        hwnd,
        pid,
        title: window_title(hwnd),
        exe: exe_name(pid),
        rect,
        elevated: is_elevated(pid),
        iconic: unsafe { IsIconic(hwnd).as_bool() },
    })
}

/// 能否作为摆放目标。`list()` 里的过滤条件这里再判一遍，原因是取前台窗口时
/// 不经过枚举，光看 pid 会把任务栏、桌面、被 DWM 隐藏的 UWP 窗口也当成目标。
fn capturable(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        if GetAncestor(hwnd, GA_ROOT) != hwnd {
            return false;
        }
        let class = class_name(hwnd);
        if is_shell_class(&class) {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 != WS_CAPTION.0 {
            return false;
        }
        if is_cloaked(hwnd) {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        // 最小化窗口的矩形是 (-32000,-32000) 的假值，得看正常位置
        if IsIconic(hwnd).as_bool() {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                rect = wp.rcNormalPosition;
            }
        }
        rect.right - rect.left >= 120
            && rect.bottom - rect.top >= 80
            && intersects_any_monitor(rect)
    }
}

/// 按句柄重新校验并构造 WinInfo。高权限副本摆放前用它确认：
/// 目标仍是别人的、可见的、带标题栏的顶层应用窗口（不是桌面/任务栏/工具窗）。
pub fn inspect(hwnd: HWND) -> Option<WinInfo> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        if GetAncestor(hwnd, GA_ROOT) != hwnd {
            return None;
        }
        if is_shell_class(&class_name(hwnd)) {
            return None;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 != WS_CAPTION.0 {
            return None;
        }
        if is_cloaked(hwnd) {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }
        let iconic = IsIconic(hwnd).as_bool();
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        if iconic {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                rect = wp.rcNormalPosition;
            }
        }
        if rect.right - rect.left < 120 || rect.bottom - rect.top < 80 {
            return None;
        }
        Some(WinInfo {
            hwnd,
            pid,
            title: window_title(hwnd),
            exe: exe_name(pid),
            rect,
            elevated: is_elevated(pid),
            iconic,
        })
    }
}

/// 窗口当前的可见边界（优先 DWM 扩展边框，取不到退回 GetWindowRect）。
/// 高权限副本摆完后，主程序用它把结果矩形读回来显示到状态栏。
pub fn visible_rect(hwnd: HWND) -> RECT {
    use windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS;
    unsafe {
        let mut ext = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && ext.right > ext.left
        {
            return ext;
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        r
    }
}

/// 目标窗口的 DPI 感知上下文原始值，排查跨 DPI 摆放问题时用。
/// -1 = unaware，-2 = system，-3 = per-monitor，-4 = per-monitor v2
pub fn awareness_raw(hwnd: HWND) -> isize {
    unsafe { GetWindowDpiAwarenessContext(hwnd).0 as isize }
}

/// 是否处于最大化状态（最大化后 GetWindowRect 会比屏幕大一圈，那是不可见边框，属正常）
pub fn is_zoomed(hwnd: HWND) -> bool {
    unsafe { IsZoomed(hwnd).as_bool() }
}

/// 句柄是否还有效。菜单里记下的目标窗口可能在点按钮之前就被用户关掉了，
/// 直接拿旧句柄去 SetWindowPos 会失败在系统层，先自己判一次能给出更准确的提示。
pub fn alive(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

/// 请求关闭窗口：发一条 `WM_CLOSE`，等价于点窗口右上角 ×。
///
/// 用 `PostMessage` 而不是 `SendMessage`：目标处理关闭可能要弹「是否保存」模态框，
/// 同步等待会把选择层的 UI 线程一起卡住。是否真的退出交给应用决定 ——
/// 这里**绝不** `TerminateProcess` / 结束进程树（强杀资源管理器会连任务栏一起没，
/// 有未保存内容的应用也会直接丢数据）。
///
/// 普通权限进程对提权窗口调用会被 UIPI 拒绝（返回 ACCESS_DENIED），调用方应先判
/// `WinInfo::elevated` 走按需提权副本（`elevate::close_via_uac`）。
pub fn request_close(hwnd: HWND) -> Result<(), String> {
    unsafe {
        PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))
            .map_err(|e| format!("发送关闭请求失败（错误 {}）", e.code().0 as u32))
    }
}

/// 关闭是否已经生效：窗口已销毁，或已隐藏（关闭时最小化到托盘的程序会隐藏窗口）。
/// 只认窗口可见性，不看进程是否退出 —— 多窗口程序（资源管理器、Office）关掉一张
/// 窗口后进程本来就还在。
pub fn close_finished(hwnd: HWND) -> bool {
    unsafe { !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() }
}

/// 禁止强制结束的进程名单（小写 exe 名）。
///
/// 结束这些进程会让桌面/任务栏消失、登录会话异常或系统弹蓝屏，
/// 没有"特殊警告后仍允许"的场景 —— 直接拒绝，连确认层都不弹。
const PROTECTED_EXES: [&str; 27] = [
    // 桌面外壳与登录会话
    "explorer.exe",
    "dwm.exe",
    "winlogon.exe",
    "wininit.exe",
    "csrss.exe",
    "smss.exe",
    "lsass.exe",
    "services.exe",
    "svchost.exe",
    "sihost.exe",
    "taskhostw.exe",
    "fontdrvhost.exe",
    "dllhost.exe",
    "runtimebroker.exe",
    "shellhost.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "searchhost.exe",
    "textinputhost.exe",
    "audiodg.exe",
    "spoolsv.exe",
    "lsaiso.exe",
    // 内核伪进程（任务管理器里能看到，但没有真实句柄）
    "system",
    "registry",
    "memcompression",
    "secure system",
    // Multipane 自己
    "multipane.exe",
];

/// 该窗口所属进程是否被禁止结束；返回 `Some(原因)` 表示应直接拒绝。
pub fn kill_blocked_reason(info: &WinInfo) -> Option<String> {
    if info.exe.is_empty() {
        return Some("取不到进程名，已禁止结束（无法确认是否为系统进程）".into());
    }
    if PROTECTED_EXES.contains(&info.exe.as_str()) || info.pid == std::process::id() {
        return Some(format!(
            "{} 是系统关键进程，已禁止结束（结束它可能导致桌面或系统异常）",
            info.exe
        ));
    }
    None
}

/// 强制结束该窗口所属的那一个进程（`TerminateProcess`，不走保存流程）。
///
/// 与 [`request_close`] 的区别：`WM_CLOSE` 是"请求"，程序可以弹保存确认框；
/// 这里是**强制结束**，不可拦截、未保存内容直接丢失。调用方必须先经过二次确认。
/// 只结束 `info.pid` 这一个进程，不递归结束子进程树，也不碰同应用的其它进程。
///
/// 执行前复核三件事，避免竞态下杀错进程：
/// 1. 窗口仍存活；
/// 2. 窗口仍属于原 pid（用户可能先点了 × 或程序换过窗口）；
/// 3. 该 pid 当前的映像名仍与枚举时一致（防 pid 复用）。
///
/// 提权目标对普通权限进程会 `ACCESS_DENIED`，调用方应先看 `WinInfo::elevated`
/// 走按需提权副本（`elevate::kill_via_uac`）。
pub fn kill_process(info: &WinInfo) -> Result<(), String> {
    if let Some(reason) = kill_blocked_reason(info) {
        return Err(reason);
    }
    unsafe {
        if !IsWindow(Some(info.hwnd)).as_bool() {
            return Err("窗口已经不存在（程序可能已退出）".into());
        }
        let mut owner = 0u32;
        GetWindowThreadProcessId(info.hwnd, Some(&mut owner));
        if owner == 0 || owner != info.pid {
            return Err("窗口所属进程已变化，已取消结束".into());
        }
        if exe_name(info.pid) != info.exe {
            return Err("进程已变化（pid 可能被复用），已取消结束".into());
        }
        let proc = match OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            info.pid,
        ) {
            Ok(h) => h,
            Err(e) => {
                return Err(format!(
                    "无法打开 {} 的进程（错误 {}，可能需要管理员权限或被安全软件拦截）",
                    info.exe,
                    e.code().0 as u32
                ));
            }
        };
        let res = match TerminateProcess(proc, 1) {
            Ok(()) => {
                // 正常几十毫秒内退出；800ms 只是上限，给状态栏/卡片移除一个确定的时机
                let _ = WaitForSingleObject(proc, 800);
                Ok(())
            }
            Err(e) => Err(format!(
                "结束 {} 失败（错误 {}，可能被安全软件拦截或权限不足）",
                info.exe,
                e.code().0 as u32
            )),
        };
        let _ = CloseHandle(proc);
        res
    }
}

/// 把窗口叫到前台。
///
/// 摆放只是挪位置，窗口仍在后台；选择层一收起，用户看到的是原来那个前台窗口，
/// 会误以为"没摆"。所以摆完顺手调一次 SetForegroundWindow。
/// 它有前台权限限制（系统认为调用方不在前台时会拒绝），失败也不处理：
/// 位置已经摆对，前置只是锦上添花。
pub fn activate(hwnd: HWND) {
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
}

/// 取 Slint 窗口自己的原生 HWND。
///
/// 选择层「收起即销毁、下次唤起重建」后，同一进程里会短暂同时存在旧窗口（正等待销毁）
/// 与新窗口，二者标题都是「分屏管理」。靠 [`find_own_window`] 按标题找可能抓到旧窗口：
/// 帧样式剥到旧句柄上、位置也设给旧句柄，新窗口带着系统标题栏出现在默认级联位置，
/// 而且 `PickerState::hwnd` 指向已销毁窗口后，外部点击命中测试失败 —— 表现为重新打开后
/// 带原生标题栏、点任务栏/外面收不起来。Slint 的 raw-window-handle 特性直接返回
/// 这个 Window 对象的 HWND，不存在歧义。
pub fn slint_window_hwnd(win: &slint::Window) -> Option<HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = win.window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(w) => {
            Some(HWND(w.hwnd.get() as *mut core::ffi::c_void))
        }
        _ => None,
    }
}

/// 按标题在本进程的窗口里找句柄。
///
/// 早先直接用 `FindWindowW(None, title)`：双实例运行时（托盘常驻那份 + 命令行自检那份）
/// 两边的「分屏管理」窗口标题一模一样，`FindWindowW` 按 Z 序返回别人的那个，
/// 于是 `SetWindowPos` 全落在了一个隐藏窗口上 —— 表现为"位置怎么调都不动"，
/// 排查了半天才发现是抓错了窗口。加上 pid 过滤后，同 exe 多实例也不会串。
pub fn find_own_window(title: &str) -> Option<HWND> {
    struct Ctx {
        me: u32,
        want: Vec<u16>,
        found: Option<HWND>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            if ctx.found.is_some() {
                return windows::core::BOOL(0); // 已找到，停止枚举
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != ctx.me {
                return windows::core::BOOL(1);
            }
            let n = GetWindowTextLengthW(hwnd);
            if n <= 0 || (n as usize) != ctx.want.len() {
                return windows::core::BOOL(1);
            }
            let mut buf = vec![0u16; n as usize + 1];
            let got = GetWindowTextW(hwnd, &mut buf);
            if got < 0 || ctx.want[..] != buf[..got as usize] {
                return windows::core::BOOL(1);
            }
            ctx.found = Some(hwnd);
            windows::core::BOOL(0)
        }
    }

    let want: Vec<u16> = title.encode_utf16().collect();
    let mut ctx = Ctx {
        me: std::process::id(),
        want,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.found
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

// ---------- DWM 系统背景（仅 --acrylic 度量用） ----------

/// 给窗口挂上 DWM 系统背景。`kind`：2 = Mica（云母），3 = Acrylic（亚克力）。
///
/// 这条链路只服务 `--picker --acrylic` 的 A/B 度量，正式界面不用：
/// 系统背景要求窗口客户区是 **alpha 表面**，而本项目跑的是 Slint 的软件渲染器
/// （softbuffer 出的是不透明位图）。透明区域在软件渲染器上会直接变黑 ——
/// 也就是说想要亚克力，就必须把这个窗口换成 GPU 渲染器，代价见 README 的实测表。
///
/// 返回一句人话状态给命令行打印。失败通常不是参数错，而是：
/// - 系统不到 Win11 22H2（属性 38 不存在，调用返回错误）；
/// - 窗口不是 alpha 表面（合成器把透明当黑色，此时"看起来像黑了"）。
pub fn apply_backdrop(hwnd: HWND, kind: i32) -> String {
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DWM_WINDOW_CORNER_PREFERENCE, DWMWINDOWATTRIBUTE,
    };
    // windows 0.101 的 DWMWINDOWATTRIBUTE 是 i32 元组结构体，且还没收 SYSTEMBACKDROP
    // 这个常量，所以按编号构造；SystemBackdrop 的属性号固定是 38。
    const DWMWA_USE_IMMERSIVE_DARK_MODE: i32 = 20;
    const DWMWA_SYSTEMBACKDROP_TYPE: i32 = 38;

    let mut ok = Vec::new();
    let mut fail = Vec::new();
    unsafe {
        // 深色模式：亚克力在浅色配色下是发白的磨砂，压在深色卡片上很脏
        let dark: i32 = 1;
        match DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_USE_IMMERSIVE_DARK_MODE),
            &dark as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        ) {
            Ok(()) => ok.push("dark".to_string()),
            Err(e) => fail.push(format!("dark: {e}")),
        }

        // 真正的背景材质。调用成功不代表看得见 —— 还要窗口本身是 alpha 表面，
        // 这一条由渲染器决定（软件渲染器给不出，所以 --acrylic 必须配 femtovg）。
        match DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_SYSTEMBACKDROP_TYPE),
            &kind as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        ) {
            Ok(()) => ok.push(format!("backdrop={kind}")),
            Err(e) => fail.push(format!("backdrop: {e}")),
        }

        let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
    if fail.is_empty() {
        format!("已生效（{}）", ok.join(", "))
    } else {
        format!("部分失败：{}｜成功：{}", fail.join("; "), ok.join(", "))
    }
}
