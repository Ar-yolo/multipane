// 显示器枚举：分屏摆放要先知道每块屏"工作区"的物理像素矩形。
//
// 只在需要时枚举（打开面板 / CLI），**不装 WM_DISPLAYCHANGE 监听、不起线程**，
// 这样常驻态开销为零；副屏热插拔或改分辨率后，下一次打开面板自然拿到新几何。
//
// 两个必须区分的矩形：
// - rcMonitor 整块屏幕（含任务栏区域）
// - rcWork    可用工作区（已扣除任务栏）—— 摆放窗口应该用这个，否则会被任务栏压住

use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::BOOL;

/// MONITORINFOF_PRIMARY
const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone, Debug)]
pub struct Monitor {
    /// 排序后的序号，0 是主屏
    pub index: usize,
    /// 设备名，如 `\\.\DISPLAY2`。同型号两块屏可能重名，仅用于展示与排查
    pub device: String,
    /// 整块屏幕（物理像素）
    pub full: RECT,
    /// 工作区（物理像素，已扣任务栏）
    pub work: RECT,
    pub primary: bool,
    /// 该屏的有效 DPI（96 = 100%，192 = 200%）
    pub dpi: u32,
}

impl Monitor {
    pub fn width(&self) -> i32 {
        self.work.right - self.work.left
    }
    pub fn height(&self) -> i32 {
        self.work.bottom - self.work.top
    }
    /// 横向（宽 >= 高）。旋转屏/竖屏由系统报告的工作区宽高反映，不依赖 DMDO 查询。
    /// 正方形按横向处理：左右分屏更符合一般直觉。
    pub fn landscape(&self) -> bool {
        self.width() >= self.height()
    }
    /// 是否包含某个点（用于"光标所在屏"）
    fn contains(&self, p: POINT) -> bool {
        p.x >= self.full.left && p.x < self.full.right && p.y >= self.full.top && p.y < self.full.bottom
    }
}

/// 枚举全部显示器。主屏排在首位，其余按 (上, 左) 排序，保证结果稳定。
pub fn enumerate() -> Vec<Monitor> {
    let mut out: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_cb), LPARAM(&mut out as *mut _ as isize));
    }
    out.sort_by_key(|m| (!m.primary, m.full.top, m.full.left));
    for (i, m) in out.iter_mut().enumerate() {
        m.index = i;
    }
    out
}

unsafe extern "system" fn enum_cb(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    unsafe {
        let out = &mut *(lparam.0 as *mut Vec<Monitor>);
        // MONITORINFOEXW 的第一个字段就是 MONITORINFO，cbSize 要给完整结构大小
        let mut mi: MONITORINFOEXW = std::mem::zeroed();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ok = GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool();
        if ok {
            let len = mi.szDevice.iter().position(|c| *c == 0).unwrap_or(mi.szDevice.len());
            let mut dpi = 96u32;
            let mut dpiy = 96u32;
            let _ = GetDpiForMonitor(
                hmon,
                MDT_EFFECTIVE_DPI,
                &mut dpi as *mut u32,
                &mut dpiy as *mut u32,
            );
            out.push(Monitor {
                index: 0,
                device: String::from_utf16_lossy(&mi.szDevice[..len]),
                full: mi.monitorInfo.rcMonitor,
                work: mi.monitorInfo.rcWork,
                primary: mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                dpi,
            });
        }
        BOOL(1)
    }
}

/// 按选择器取目标屏。`secondary` 在只有一块屏时返回错误，不静默退化成主屏。
pub fn pick(sel: &str) -> Result<Monitor, String> {
    let all = enumerate();
    if all.is_empty() {
        return Err("没有检测到显示器".into());
    }
    match sel {
        "primary" | "main" => all
            .iter()
            .find(|m| m.primary)
            .cloned()
            .ok_or_else(|| "找不到主屏".into()),
        "cursor" => {
            let mut pt = POINT::default();
            unsafe {
                if GetCursorPos(&mut pt).is_err() {
                    return Err("取不到光标位置".into());
                }
            }
            all.iter()
                .find(|m| m.contains(pt))
                .or_else(|| all.first())
                .cloned()
                .ok_or_else(|| "光标不在任何显示器上".into())
        }
        // 默认与 "secondary" 一致
        _ => {
            let sec = all.iter().filter(|m| !m.primary).count();
            if sec == 0 {
                return Err("只有一块显示器，没有副屏可摆放".into());
            }
            all.iter()
                .filter(|m| !m.primary)
                .min_by_key(|m| (m.full.top, m.full.left))
                .cloned()
                .ok_or_else(|| "找不到副屏".into())
        }
    }
}

/// 供面板展示：所有屏的简短描述
pub fn describe_all() -> String {
    let all = enumerate();
    all.iter()
        .map(|m| {
            format!(
                "{}#{} {}x{} @({},{}) dpi{}",
                if m.primary { "主屏" } else { "副屏" },
                m.index,
                m.width(),
                m.height(),
                m.work.left,
                m.work.top,
                m.dpi
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}
