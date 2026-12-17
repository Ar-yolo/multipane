// 开机自启：写 HKCU\Software\Microsoft\Windows\CurrentVersion\Run，不需要管理员权限。
// 只改当前用户，不使用计划任务（避免额外权限与 UAC）。

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Multipane";
/// 历代更名前的值名（壁纸同步 / 双屏管家）。留着会让开机启动多次，
/// 新实例会被单实例挡掉但每次开机都白起进程，迁移时一并删掉。
const LEGACY_NAMES: &[&str] = &["ScreenMate", "WallpaperSync"];

fn value_of(name: &str) -> Option<String> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|k| k.get_value::<String, _>(name))
        .ok()
}

/// 自启时用的命令行：带 --silent，开机不弹设置窗口，只进托盘
pub fn launch_command() -> String {
    match std::env::current_exe() {
        Ok(p) => format!("\"{}\" --silent", p.display()),
        Err(_) => String::new(),
    }
}

pub fn is_enabled() -> bool {
    value_of(VALUE_NAME).is_some() || LEGACY_NAMES.iter().any(|name| value_of(name).is_some())
}

pub fn set_enabled(enable: bool) -> Result<(), String> {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
        .map_err(|e| format!("打开注册表失败: {e}"))?;
    if enable {
        let cmd = launch_command();
        if cmd.is_empty() {
            return Err("无法获取程序路径".into());
        }
        key.set_value(VALUE_NAME, &cmd)
            .map_err(|e| format!("写入自启项失败: {e}"))?;
        // 旧值只在名字不同时清理，删不掉（比如权限）不影响主流程
        for name in LEGACY_NAMES {
            if *name != VALUE_NAME {
                let _ = key.delete_value(*name);
            }
        }
        Ok(())
    } else {
        let mut r = Ok(());
        for name in std::iter::once(&VALUE_NAME).chain(LEGACY_NAMES.iter()) {
            match key.delete_value(*name) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => r = Err(format!("删除自启项失败: {e}")),
            }
        }
        r
    }
}

/// 启动时校正：已启用但路径变了（用户移动了 exe）则重写；只登记了旧值名时也迁到新值名
pub fn sync_if_enabled() {
    if !is_enabled() {
        return;
    }
    let want = launch_command();
    if want.is_empty() {
        return;
    }
    // 新值名还没登记，或者登记的命令与当前 exe 不一致，都重写并清理旧值名
    if value_of(VALUE_NAME).as_deref() != Some(want.as_str()) {
        let _ = set_enabled(true);
    }
}
