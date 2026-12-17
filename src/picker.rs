// 分屏选择层的数据源：枚举可摆放窗口 + 抓一张缩略图。
//
// 缩略图用 `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)` 直接让目标窗口把自己
// 画到我们的内存 DIB 上。相比"截屏再裁"有两个好处：被遮挡/不在前台的窗口也能拿到，
// 而且不会把别的窗口内容混进来。代价是部分程序（Chrome、Electron、部分 UWP）会返回
// 全黑 —— 这种情况返回 None，界面退化成"图标 + 标题"卡片，不留黑洞。

use std::ffi::c_void;

use slint::{Rgba8Pixel, SharedPixelBuffer};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
// PrintWindow 在 windows 元数据里归到 Storage::Xps（它原本是给打印做预览的），
// 不在 UI 模块下 —— 找半天找不到时先看这个模块。
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};

use crate::window::{self, WinInfo};

/// 抓图上限。超过这个尺寸的窗口按比例缩到框内再画，避免为一张缩略图
/// 临时申请几十 MB（副屏竖屏 1920×2952 就是 22 MB）。
const MAX_SRC_W: i32 = 1600;
const MAX_SRC_H: i32 = 1600;

/// 缩略图输出尺寸（16:9）。界面用 image-fit: cover 裁切显示。
pub const THUMB_W: u32 = 320;
pub const THUMB_H: u32 = 180;

pub struct Card {
    pub info: WinInfo,
    pub thumb: Option<SharedPixelBuffer<Rgba8Pixel>>,
}

/// Z 序枚举，前台窗口提到第一张 —— 用户最可能想摆的就是刚才在用的那个。
///
/// **只枚举，不抓图**。抓图是同步 GDI 调用，一张 1600×1600 的窗口要 10~100ms，
/// 六张就是半秒。选择层要先显示、再逐张填缩略图，否则热键按下去要愣一下才见界面。
pub fn list_targets(limit: usize) -> Vec<WinInfo> {
    let mut wins = window::list_zorder();
    if let Some(fg) = window::foreground() {
        if let Some(pos) = wins.iter().position(|w| w.hwnd == fg.hwnd) {
            let w = wins.remove(pos);
            wins.insert(0, w);
        }
    }
    wins.truncate(limit);
    wins
}

/// 枚举 + 逐张抓图。只有 `--picker-test` 这类一次性命令用它，
/// 正式界面走 [`list_targets`] + 分帧 [`snapshot`]。
pub fn collect(limit: usize) -> Vec<Card> {
    list_targets(limit)
        .into_iter()
        .map(|info| {
            // 最小化的窗口本来就没有画面，别浪费一次 PrintWindow
            let thumb = if info.iconic {
                None
            } else {
                snapshot(info.hwnd)
            };
            Card { info, thumb }
        })
        .collect()
}

/// 抓一张缩略图。失败、全黑、尺寸异常都返回 None。
pub fn snapshot(hwnd: HWND) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe {
        if windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc).is_err() {
            return None;
        }
    }
    let w = (rc.right - rc.left).min(MAX_SRC_W);
    let h = (rc.bottom - rc.top).min(MAX_SRC_H);
    if w < 16 || h < 16 {
        return None;
    }

    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        if mem.is_invalid() {
            ReleaseDC(None, screen);
            return None;
        }

        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        // 负高度 = 自顶向下，省掉后面翻转整幅图
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB.0;

        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = match CreateDIBSection(Some(screen), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                let _ = DeleteDC(mem);
                ReleaseDC(None, screen);
                return None;
            }
        };
        let old = SelectObject(mem, HGDIOBJ(dib.0));
        // 2 = PW_RENDERFULLCONTENT，让 DWM 合成过的内容也参与绘制（Win8.1+）
        let ok = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(2)).as_bool();
        SelectObject(mem, old);

        // 先把像素拷走再删位图：DeleteObject 之后 bits 就是悬空指针，
        // 顺序反过来会直接段错误（这里踩过一次）
        let out = if ok && !bits.is_null() {
            let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            // PrintWindow 失败时常见表现不是返回 0，而是整块 0x00000000：
            // 抽样若干点判断，全 0 就当没抓到
            if is_blank(src) {
                None
            } else {
                Some(downscale(src, w as u32, h as u32))
            }
        } else {
            None
        };

        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        out
    }
}

fn is_blank(src: &[u8]) -> bool {
    let px = src.len() / 4;
    if px == 0 {
        return true;
    }
    let step = (px / 512).max(1);
    let mut i = 0usize;
    while i < px {
        let o = i * 4;
        if src[o] != 0 || src[o + 1] != 0 || src[o + 2] != 0 {
            return false;
        }
        i += step;
    }
    true
}

/// 最近邻缩放。缩略图只有 320px 宽，双线性带来的收益肉眼不可见，
/// 而最近邻是纯整数运算，一张 1600×1600 的图降到 320×180 约 1 ms。
fn downscale(src: &[u8], sw: u32, sh: u32) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(THUMB_W, THUMB_H);
    let dst = buf.make_mut_bytes();
    let sx_step = (sw as f32 / THUMB_W as f32).max(1.0);
    let sy_step = (sh as f32 / THUMB_H as f32).max(1.0);
    for y in 0..THUMB_H {
        let sy = ((y as f32 + 0.5) * sy_step) as u32;
        let sy = sy.min(sh - 1);
        let row = (sy * sw) as usize;
        for x in 0..THUMB_W {
            let sx = (((x as f32 + 0.5) * sx_step) as u32).min(sw - 1);
            let so = (row + sx as usize) * 4;
            let dof = ((y * THUMB_W + x) * 4) as usize;
            // DIB 是 BGRA，Slint 要 RGBA
            dst[dof] = src[so + 2];
            dst[dof + 1] = src[so + 1];
            dst[dof + 2] = src[so];
            dst[dof + 3] = 0xFF;
        }
    }
    buf
}
