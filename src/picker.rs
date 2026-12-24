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

/// 卡片图区的逻辑尺寸（ui/picker.slint：卡片宽 324 − 左右 padding 10×2，图区高 188）。
/// 实际生成按窗口 DPI 换算成物理像素（100% 304×188、125% 380×235、150% 456×282），
/// 界面用 image-fit: contain 按 1:1 呈现：不拉伸、不裁切、也不再被渲染器放大发虚。
pub const BOX_W: f32 = 304.0;
pub const BOX_H: f32 = 188.0;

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
                snapshot(info.hwnd, 1.0)
            };
            Card { info, thumb }
        })
        .collect()
}

/// 抓一张缩略图。失败、全黑、尺寸异常都返回 None。
///
/// `scale` 是选择层窗口的 DPI 缩放系数（1.0 / 1.25 / 1.5 …）：输出尺寸贴着卡片
/// 图区的物理像素算，避免位图在界面里被放大或二次缩放。
pub fn snapshot(hwnd: HWND, scale: f32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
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
                let scale = if scale.is_finite() { scale.clamp(1.0, 4.0) } else { 1.0 };
                let box_w = (BOX_W * scale).round() as u32;
                let box_h = (BOX_H * scale).round() as u32;
                Some(resample_fit(src, w as u32, h as u32, box_w, box_h))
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

/// 等比缩放到图区内（只用区域平均缩小，不放大），保持源窗口原始宽高比。
///
/// 旧实现把任意窗口强行按 320×180 的横纵步长分别采样，竖长/宽扁窗口会被拉扁，
/// 再用 image-fit: cover 又裁掉一圈；这里改为：
/// 1. 取 `min(框宽/源宽, 框高/源高, 1.0)` 的统一比例 → 位图本身比例正确；
/// 2. 缩小时每个目标像素取对应源像素块的平均值（盒式滤波），文字与 1px 边框
///    不会像最近邻那样断笔、锯齿；
/// 3. 源图比框还小时保留原像素数，由界面 contain 等比放大，不额外占内存。
/// 界面侧用 contain 居中显示，空余处露出卡片深色底。
fn resample_fit(
    src: &[u8],
    sw: u32,
    sh: u32,
    box_w: u32,
    box_h: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let fit = (box_w as f32 / sw as f32)
        .min(box_h as f32 / sh as f32)
        .min(1.0);
    let dw = ((sw as f32 * fit).round() as u32).clamp(1, sw);
    let dh = ((sh as f32 * fit).round() as u32).clamp(1, sh);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(dw, dh);
    let dst = buf.make_mut_bytes();
    let src_len = src.len();

    // 原尺寸：逐像素换通道即可（DIB 是 BGRA，Slint 要 RGBA）
    if dw == sw && dh == sh {
        let n = (sw * sh) as usize;
        for i in 0..n {
            let p = i * 4;
            dst[p] = src[p + 2];
            dst[p + 1] = src[p + 1];
            dst[p + 2] = src[p];
            dst[p + 3] = 0xFF;
        }
        return buf;
    }

    let row_bytes = (sw as usize) * 4;
    let swu = sw as usize;
    let shu = sh as usize;
    for y in 0..dh {
        let y0 = (y as usize * shu / dh as usize).min(shu - 1);
        let mut y1 = ((y as usize + 1) * shu / dh as usize).min(shu);
        if y1 <= y0 {
            y1 = y0 + 1;
        }
        for x in 0..dw {
            let x0 = (x as usize * swu / dw as usize).min(swu - 1);
            let mut x1 = ((x as usize + 1) * swu / dw as usize).min(swu);
            if x1 <= x0 {
                x1 = x0 + 1;
            }
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            for sy in y0..y1 {
                let base = sy * row_bytes;
                for sx in x0..x1 {
                    let o = base + sx * 4;
                    if o + 3 >= src_len {
                        continue;
                    }
                    b += src[o] as u32;
                    g += src[o + 1] as u32;
                    r += src[o + 2] as u32;
                    n += 1;
                }
            }
            let d = ((y as usize * dw as usize + x as usize) * 4) as usize;
            if n == 0 {
                dst[d] = 0;
                dst[d + 1] = 0;
                dst[d + 2] = 0;
            } else {
                dst[d] = (r / n) as u8;
                dst[d + 1] = (g / n) as u8;
                dst[d + 2] = (b / n) as u8;
            }
            dst[d + 3] = 0xFF;
        }
    }
    buf
}
