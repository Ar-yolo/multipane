// 分栏几何：把一块屏的工作区切成"全屏 / 两半"。
// 两半的方向由调用方按屏幕方向选：横屏左/右，竖屏上/下。
//
// 为什么不用系统 Snap：Win11 的 Snap 布局**没有公开 API** 可以程序化触发
// （FancyZones 也是自己算坐标 + SetWindowPos 摆的，本模块同理）。
// 所以"半最大化"只能给一个精确矩形，而"全屏"要交给 SW_MAXIMIZE —— 后者才有
// 正确的最大化语义（任务栏避让、双击标题栏还原、Win+↓ 行为都对）。

use windows::Win32::Foundation::RECT;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    Full,
    Left,
    Right,
    Top,
    Bottom,
}

impl Slot {
    pub fn parse(s: &str) -> Option<Slot> {
        match s {
            "full" | "max" => Some(Slot::Full),
            "left" => Some(Slot::Left),
            "right" => Some(Slot::Right),
            "top" => Some(Slot::Top),
            "bottom" => Some(Slot::Bottom),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Slot::Full => "full",
            Slot::Left => "left",
            Slot::Right => "right",
            Slot::Top => "top",
            Slot::Bottom => "bottom",
        }
    }
}

/// 槽位 → 目标矩形（物理像素）。
///
/// 左右分栏**完全贴边、中间无缝隙**：两半各取 `w / 2`，外侧和上下都对齐工作区。
///
/// 两个历史版本的教训：
/// 1. 最早四面八方各留 4px（`half = (w - 3*GAP)/2`），看起来像"窗口浮在屏幕中间"；
/// 2. 之后改成外侧贴边、中间留 4px，用户仍要无缝 —— 分屏的语义就是"两块拼满整屏"，
///    对齐系统 Snap（Win+←/→）的观感，中间不该有可见分界。
///
/// 这里给的仍是 `GetWindowRect` 口径，含约 8px 的 DWM 不可见边框；
/// 把可见画面真正推到边缘、让两半的可见边界相接，由 `window::place` 的 `apply_visual` 收尾。
pub fn zone(work: RECT, slot: Slot) -> RECT {
    let w = work.right - work.left;
    match slot {
        Slot::Full => work,
        Slot::Left | Slot::Right => {
            // 奇数宽时右侧取余数，保证右半的可见边界正好落在 work.right
            let half = w / 2;
            let (left, right) = match slot {
                Slot::Left => (work.left, work.left + half),
                _ => (work.left + half, work.right),
            };
            RECT {
                left,
                top: work.top,
                right,
                bottom: work.bottom,
            }
        }
        Slot::Top | Slot::Bottom => {
            // 上下切分同理：奇数高时下半取余数，贴住 work.bottom
            let h = work.bottom - work.top;
            let half = h / 2;
            let (top, bottom) = match slot {
                Slot::Top => (work.top, work.top + half),
                _ => (work.top + half, work.bottom),
            };
            RECT {
                left: work.left,
                top,
                right: work.right,
                bottom,
            }
        }
    }
}

/// 供日志/CLI 打印
pub fn describe(r: RECT) -> String {
    format!(
        "{},{} {}x{}",
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top
    )
}
