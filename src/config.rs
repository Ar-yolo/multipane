// 配置持久化：%AppData%\Multipane\config.json，原子写入（临时文件 + rename）。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;

/// 当前配置目录名。
const APP_DIR: &str = "Multipane";
/// 更名前的配置目录。首次以 Multipane 启动时自动迁移，升级不丢设置。
const LEGACY_DIRS: &[&str] = &["WallpaperSync"];

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AppConfig {
    /// 壁纸文件夹绝对路径
    pub folder: String,
    /// 轮播间隔（分钟，1–1440）
    pub interval_minutes: u64,
    /// 是否递归扫描子文件夹
    pub recursive: bool,
    /// 随机顺序（false = 按文件名顺序循环）
    pub shuffle: bool,
    /// 轮播是否暂停
    pub paused: bool,
    /// 壁纸功能总开关。false = 只保留分屏管理，不轮播、不响应缩略图/立即切换/锁屏同步；
    /// 与 `paused` 的区别：暂停只是临时停定时器，仍可手动换图；关闭是彻底停用壁纸这条线。
    /// 关闭时不会改动当前桌面壁纸（避免顶掉动态壁纸工具的桌面内容）。
    pub wallpaper_enabled: bool,
    /// 开机自启（写 HKCU Run）
    pub autostart: bool,
    /// 换桌面壁纸时同步改锁屏图（WinRT LockScreen，无需管理员权限）
    pub sync_lock_screen: bool,
    /// 唤起分屏选择层的全局热键，形如 "Ctrl+Alt+Space"。空串 = 不注册
    pub hotkey: String,
    /// 更新来源偏好："mirror"（加速镜像优先，默认）/ "official"（GitHub 直连优先）
    pub update_source: String,
    /// 启动时自动检查更新（只检查并提示，不自动下载或安装；默认关闭）
    pub auto_check_update: bool,
    /// 上一次成功应用的图片路径，用于重启后续播/避免随机重复
    pub last_file: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            folder: default_folder(),
            interval_minutes: 30,
            recursive: false,
            shuffle: false,
            paused: false,
            wallpaper_enabled: true,
            autostart: false,
            sync_lock_screen: true,
            hotkey: "Ctrl+Alt+Space".into(),
            update_source: "mirror".into(),
            auto_check_update: false,
            last_file: String::new(),
        }
    }
}

impl AppConfig {
    /// 更新检查/下载是否优先走加速镜像（"official" 以外的值一律按默认镜像优先处理）。
    pub fn mirror_first(&self) -> bool {
        self.update_source != "official"
    }

    /// 规范化更新来源字段，避免手改配置写出未知值。
    pub fn normalized_update_source(&self) -> &'static str {
        if self.update_source == "official" {
            "official"
        } else {
            "mirror"
        }
    }
}

fn default_folder() -> String {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    if home.is_empty() {
        return String::new();
    }
    // 常见图片目录优先；都没有就留空，让用户自己选，绝不默认扫描整个用户目录
    for name in ["Pictures", "图片", "Desktop"] {
        let p = PathBuf::from(&home).join(name);
        if p.is_dir() {
            return p.to_string_lossy().to_string();
        }
    }
    String::new()
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join(APP_DIR)
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn load() -> AppConfig {
    let p = config_path();
    let text = std::fs::read_to_string(&p).ok();
    match text {
        Some(s) => serde_json::from_str(s.trim_start_matches('\u{feff}')).unwrap_or_default(),
        // 首次以 Multipane 启动：先尝试从旧配置目录迁移；都没有才按首次运行处理，
        // 默认不轮播，等用户确认过文件夹再点“恢复轮播”，避免擅自换掉现有壁纸
        None => {
            if let Some(c) = migrate_legacy() {
                return c;
            }
            let mut c = AppConfig::default();
            c.paused = true;
            c
        }
    }
}

/// 从旧目录（`WallpaperSync`）读配置并写到新目录；没有可迁移的配置时返回 None。
fn migrate_legacy() -> Option<AppConfig> {
    let base = std::env::var("APPDATA").ok()?;
    for name in LEGACY_DIRS {
        let old = PathBuf::from(&base).join(name).join("config.json");
        let Ok(s) = std::fs::read_to_string(&old) else {
            continue;
        };
        let Ok(c) = serde_json::from_str::<AppConfig>(s.trim_start_matches('\u{feff}')) else {
            continue;
        };
        save(&c);
        log_line(&format!("配置已从旧目录迁移：{}", old.display()));
        return Some(c);
    }
    None
}

pub fn save(c: &AppConfig) {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join("config.json.tmp");
    let dst = dir.join("config.json");
    let Ok(s) = serde_json::to_string_pretty(c) else {
        return;
    };
    // 先写临时文件再 rename：掉电/崩溃不会留下半截 JSON
    if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, &dst).is_err() {
        log_line("config rename failed");
    }
}

/// 追加一行到 %AppData%\Multipane\error.log（超过 256 KB 先截断）。
pub fn log_line(msg: &str) {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join("error.log");
    if std::fs::metadata(&p).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&p);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}
