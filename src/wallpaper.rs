// IDesktopWallpaper COM 封装：逐台显示器写入同一张图片，保证多屏严格一致。

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper, DWPOS_FILL};

/// 必须在将使用 COM 的线程内调用一次。
pub fn init_sta() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

pub fn uninit() {
    unsafe { CoUninitialize() };
}

fn desktop_wallpaper() -> windows::core::Result<IDesktopWallpaper> {
    unsafe { CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) }
}

/// 返回所有显示器的设备路径（长度即显示器数量）。
pub fn list_monitors() -> windows::core::Result<Vec<String>> {
    unsafe {
        let dw = desktop_wallpaper()?;
        let count = dw.GetMonitorDevicePathCount()?;
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let pw = dw.GetMonitorDevicePathAt(i)?;
            if pw.is_null() {
                continue;
            }
            let id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
            if !id.is_empty() {
                out.push(id);
            }
        }
        Ok(out)
    }
}

/// 返回每台显示器当前实际生效的壁纸路径，用于验证多屏是否真正一致。
pub fn current_wallpapers() -> windows::core::Result<Vec<(String, String)>> {
    unsafe {
        let dw = desktop_wallpaper()?;
        let count = dw.GetMonitorDevicePathCount()?;
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(pw) = dw.GetMonitorDevicePathAt(i) else {
                continue;
            };
            if pw.is_null() {
                continue;
            }
            let id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));

            let hid = HSTRING::from(id.as_str());
            let mut current = String::new();
            if let Ok(wp) = dw.GetWallpaper(PCWSTR(hid.as_ptr())) {
                if !wp.is_null() {
                    current = wp.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(wp.0 as *const core::ffi::c_void));
                }
            }
            out.push((id, current));
        }
        Ok(out)
    }
}

/// 把同一张图应用到所有显示器，返回实际写入的显示器数量。
pub fn apply_same_wallpaper(path: &str) -> windows::core::Result<usize> {
    let p = std::path::Path::new(path);
    let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let hpath = HSTRING::from(abs.to_string_lossy().as_ref());

    unsafe {
        let dw = desktop_wallpaper()?;
        let _ = dw.SetPosition(DWPOS_FILL);

        let count = dw.GetMonitorDevicePathCount().unwrap_or(0);
        let mut applied = 0usize;

        for i in 0..count {
            let Ok(pw) = dw.GetMonitorDevicePathAt(i) else {
                continue;
            };
            if pw.is_null() {
                continue;
            }
            let id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
            if id.is_empty() {
                continue;
            }
            let hid = HSTRING::from(id.as_str());
            if dw
                .SetWallpaper(PCWSTR(hid.as_ptr()), PCWSTR(hpath.as_ptr()))
                .is_ok()
            {
                applied += 1;
            }
        }

        // 枚举失败或没有显示器时退回“全部显示器”语义
        if applied == 0 {
            dw.SetWallpaper(PCWSTR::null(), PCWSTR(hpath.as_ptr()))?;
            applied = 1;
        }

        // 关掉系统幻灯片，避免它抢回控制权
        let _ = dw.Enable(false);

        Ok(applied)
    }
}
