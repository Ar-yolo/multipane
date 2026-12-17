// 截图：整屏抓取（验证双屏壁纸）或按窗口标题抓取（验证界面），两者共用同一段 GDI 逻辑。

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetProcessDPIAware,
};
use windows::Win32::Foundation::{HWND, LPARAM};

/// 抓图/摆放进程需要 DPI 感知，否则 GetWindowRect 与屏幕像素不在同一坐标系，裁出来会错位。
///
/// 必须是 **Per-Monitor V2**，不能用 `SetProcessDPIAware`（系统级 v1）：
/// 在混合 DPI（主屏 100% + 副屏 200%）下，v1 进程拿到的副屏坐标是被系统"虚拟化"过的
/// 一半值，拿这些值去 SetWindowPos 会摆出 2 倍尺寸的窗口。
pub fn make_dpi_aware() {
    unsafe {
        // 已设置过（例如 winit 启动时已设成 v2）会返回错误，忽略即可
        if windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
        .is_err()
        {
            let _ = SetProcessDPIAware();
        }
    }
}

/// 当前进程的 DPI 感知级别，排查坐标问题时打印出来
pub fn dpi_awareness() -> String {
    // 这个封装返回 PROCESS_DPI_AWARENESS(0=unaware,1=system,2=per-monitor)
    let r = unsafe { windows::Win32::UI::HiDpi::GetProcessDpiAwareness(None) };
    match r {
        Ok(v) => match v.0 {
            0 => "unaware".into(),
            1 => "system".into(),
            2 => "per-monitor".into(),
            n => format!("other({n})"),
        },
        Err(_) => "unknown".into(),
    }
}

fn grab_region(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    path: &str,
) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    if w <= 0 || h <= 0 {
        return Err("抓取区域尺寸异常".into());
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, HGDIOBJ(bmp.0));
        let _ = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY);

        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize =
            std::mem::size_of::<windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = 0;

        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        GetDIBits(
            mem,
            bmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );

        // BGRX -> RGBA
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }

        let img = image::RgbaImage::from_raw(w as u32, h as u32, buf).ok_or("构造图像失败")?;
        img.save(path)?;

        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);

        Ok((w, h))
    }
}

/// 按矩形抓屏（自测截图用），坐标是物理像素的虚拟屏坐标。
pub fn capture_region(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    path: &str,
) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    grab_region(x, y, w, h, path)
}

pub fn capture_virtual_screen(path: &str) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        grab_region(x, y, w, h, path)
    }
}

struct FindCtx {
    needle: String,
    best: Option<(HWND, RECT, i64)>,
}

/// 按窗口标题抓取（含边框），用于自动化验证界面渲染。
/// 同名窗口可能不止一个（托盘宿主窗口也用同一个标题），取标题匹配里面积最大的可见窗口。
pub fn capture_window(
    title: &str,
    path: &str,
) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    let mut ctx = FindCtx {
        needle: title.to_string(),
        best: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    let Some((hwnd, _, _)) = ctx.best else {
        return Err(format!("未找到标题含「{title}」的可见窗口").into());
    };
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r)?;
        grab_region(r.left, r.top, r.right - r.left, r.bottom - r.top, path)
    }
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut FindCtx);
        if !IsWindowVisible(hwnd).as_bool() {
            return windows::core::BOOL(1);
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return windows::core::BOOL(1);
        }
        let area = ((r.right - r.left) as i64) * ((r.bottom - r.top) as i64);
        if area < 50_000 {
            return windows::core::BOOL(1);
        }
        if !window_title(hwnd).contains(&ctx.needle) {
            return windows::core::BOOL(1);
        }
        if ctx.best.as_ref().map(|(_, _, a)| area > *a).unwrap_or(true) {
            ctx.best = Some((hwnd, r, area));
        }
        windows::core::BOOL(1)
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
