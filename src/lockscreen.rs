// 锁屏壁纸同步。
//
// Windows 没有对外开放的 Win32 接口能改锁屏图，只能用 WinRT 的
// Windows.System.UserProfile.LockScreen.SetImageFileAsync。
// 这条路径**不需要管理员权限**，第三方锁屏/动态壁纸工具走的也是同一条路。
//
// 两个约束决定了实现形态：
// 1. 它是 IAsyncOperation，必须等完成，不能在 UI 线程上同步等（会卡住事件循环）；
// 2. WinRT 要求调用线程先 RoInitialize。
// 所以每次调用开一个短期 MTA 线程去等结果，调用方只阻塞在这个线程的返回值上。

use std::sync::mpsc;
use std::time::Duration;

use windows::core::HSTRING;
use windows::Storage::StorageFile;
use windows::System::UserProfile::LockScreen;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

/// 大图（4K PNG）在慢盘上偶尔要几秒，留 20 秒余量
const TIMEOUT: Duration = Duration::from_secs(20);

pub fn set_image(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("锁屏路径为空".into());
    }
    let owned = path.to_string();
    let (tx, rx) = mpsc::channel();

    std::thread::Builder::new()
        .name("lock-screen".into())
        .spawn(move || {
            if let Err(e) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                let _ = tx.send(Err(format!("RoInitialize 失败: {e}")));
                return;
            }
            let result = apply(&owned);
            unsafe { RoUninitialize() };
            let _ = tx.send(result);
        })
        .map_err(|e| format!("启动锁屏线程失败: {e}"))?;

    rx.recv_timeout(TIMEOUT)
        .map_err(|_| "设置锁屏超时（图片可能过大或格式不受支持）".to_string())?
}

fn apply(path: &str) -> Result<(), String> {
    // WinRT 的 StorageFile 只认反斜杠绝对路径，Rust 的 Path 显示出来是正斜杠，
    // 直接传会报 0x800700A1（路径无效）。
    let native = path.replace('/', "\\");
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(native.as_str()))
        .and_then(|op| op.join())
        .map_err(|e| format!("打开图片失败: {e}"))?;

    LockScreen::SetImageFileAsync(&file)
        .and_then(|op| op.join())
        .map_err(|e| format!("设置锁屏失败: {e}"))?;
    Ok(())
}
