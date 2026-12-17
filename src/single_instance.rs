// 单实例：命名互斥量判断是否已运行；第二个实例通过命名事件让已有实例把窗口显示出来，然后自己退出。

use std::thread;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForSingleObject,
};
use windows::core::w;

const MUTEX_NAME: windows::core::PCWSTR = w!("Local\\Multipane.SingleInstance");
const SHOW_EVENT: windows::core::PCWSTR = w!("Local\\Multipane.ShowUI");
/// 旧版本（WallpaperSync）仍使用这对名字：升级交替期间也按单实例处理，
/// 第二个实例会通知旧实例显示窗口，而不是再起一个托盘进程。
const LEGACY_MUTEX: windows::core::PCWSTR = w!("Local\\WallpaperSync.SingleInstance");
const LEGACY_EVENT: windows::core::PCWSTR = w!("Local\\WallpaperSync.ShowUI");

pub enum Acquire {
    Primary,
    Secondary,
}

/// 句柄有意不关闭：随进程退出由系统回收，保证互斥量在整个生命周期内被持有。
pub fn acquire() -> Acquire {
    unsafe {
        match CreateMutexW(None, true, MUTEX_NAME) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    Acquire::Secondary
                } else if let Ok(old) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, LEGACY_MUTEX) {
                    // 新互斥量拿到了，但旧版本实例还在跑
                    let _ = CloseHandle(old);
                    let _ = CloseHandle(handle);
                    Acquire::Secondary
                } else {
                    Acquire::Primary
                }
            }
            // 创建失败时不让用户无法启动程序
            Err(_) => Acquire::Primary,
        }
    }
}

/// 第二个实例调用：通知已有实例把窗口提到前台
pub fn signal_show() {
    unsafe {
        // 自动重置事件；binitialstate=true 让首个实例创建时即处于已触发状态，避免空等。
        // 同时通知新、旧两个事件名：若已有实例是更名前的旧版本，也能把它的窗口叫出来。
        for name in [SHOW_EVENT, LEGACY_EVENT] {
            if let Ok(h) = CreateEventW(None, false, true, name) {
                let _ = SetEvent(h);
                let _ = CloseHandle(h);
            }
        }
    }
}

/// 第一个实例调用：后台等待“请显示窗口”信号
pub fn on_show_requested(cb: impl Fn() + Send + 'static) {
    thread::Builder::new()
        .name("show-ipc".into())
        .spawn(move || unsafe {
            let Ok(h) = CreateEventW(None, false, false, SHOW_EVENT) else {
                return;
            };
            loop {
                if WaitForSingleObject(h, 1000) == WAIT_OBJECT_0 {
                    cb();
                }
            }
        })
        .ok();
}
