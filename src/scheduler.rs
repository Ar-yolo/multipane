// 轮播调度：单 std::thread + recv_timeout（不引入 async 运行时）。
// 所有 COM 操作只投递到 STA 线程，本线程不做任何 COM 调用。

use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::AppConfig;
use crate::scanner;
use crate::sta::StaWorker;

/// 成功切换后的回调（在 STA 线程里调用，实现方需自行切回 UI 线程）
pub type AppliedFn = Arc<dyn Fn(String) + Send + Sync>;

enum Cmd {
    Next,
    /// 手动「下一张」：暂停轮播时也允许换图（只受总开关约束）
    NextManual,
    Apply(PathBuf),
    Pause(bool),
    /// 总开关切换后的计时重置（开关值本身由调用方写入 cfg）
    Enabled,
    Interval(u64),
    Reload,
}

pub struct Scheduler {
    tx: Mutex<Sender<Cmd>>,
}

impl Scheduler {
    pub fn start(cfg: Arc<Mutex<AppConfig>>, worker: Arc<StaWorker>, on_applied: AppliedFn) -> Self {
        let (tx, rx) = channel::<Cmd>();
        thread::Builder::new()
            .name("scheduler".into())
            .spawn(move || {
                let mut interval = interval_of(&cfg);
                let mut deadline = Instant::now() + interval;
                loop {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait) {
                        Ok(Cmd::Next) => {
                            fire(&cfg, &worker, &on_applied, false);
                            deadline = Instant::now() + interval;
                        }
                        Ok(Cmd::NextManual) => {
                            fire(&cfg, &worker, &on_applied, true);
                            deadline = Instant::now() + interval;
                        }
                        Ok(Cmd::Apply(p)) => {
                            apply_one(&cfg, &worker, &on_applied, p);
                            deadline = Instant::now() + interval;
                        }
                        Ok(Cmd::Pause(p)) => {
                            if let Ok(mut c) = cfg.lock() {
                                c.paused = p;
                            }
                            deadline = Instant::now() + interval;
                        }
                        Ok(Cmd::Enabled) => {
                            // 开关本身由调用方写进 cfg；这里只需要重置计时：
                            // 重新启用后从下一个完整间隔开始，不会立刻切图。
                            deadline = Instant::now() + interval;
                        }
                        Ok(Cmd::Interval(min)) => {
                            interval = Duration::from_secs(min.clamp(1, 1440) * 60);
                            deadline = Instant::now() + interval;
                        }
                        Ok(Cmd::Reload) => {
                            interval = interval_of(&cfg);
                            deadline = Instant::now() + interval;
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            fire(&cfg, &worker, &on_applied, false);
                            deadline = Instant::now() + interval;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("无法创建调度线程");
        Self {
            tx: Mutex::new(tx),
        }
    }

    fn send(&self, c: Cmd) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(c);
        }
    }

    pub fn next_now(&self) {
        self.send(Cmd::Next);
    }

    /// 手动切换下一张：定时轮播暂停时仍然生效，只受「启用壁纸」总开关约束。
    pub fn next_manual(&self) {
        self.send(Cmd::NextManual);
    }

    pub fn apply_specific(&self, path: PathBuf) {
        self.send(Cmd::Apply(path));
    }

    pub fn set_paused(&self, paused: bool) {
        self.send(Cmd::Pause(paused));
    }

    pub fn set_enabled(&self, _enabled: bool) {
        self.send(Cmd::Enabled);
    }

    pub fn set_interval(&self, minutes: u64) {
        self.send(Cmd::Interval(minutes));
    }

    pub fn reload(&self) {
        self.send(Cmd::Reload);
    }
}

fn interval_of(cfg: &Arc<Mutex<AppConfig>>) -> Duration {
    let minutes = cfg.lock().map(|c| c.interval_minutes).unwrap_or(30);
    Duration::from_secs(minutes.clamp(1, 1440) * 60)
}

fn fire(cfg: &Arc<Mutex<AppConfig>>, worker: &Arc<StaWorker>, on_applied: &AppliedFn, manual: bool) {
    let snap = {
        let Ok(c) = cfg.lock() else { return };
        (
            c.folder.clone(),
            c.recursive,
            c.shuffle,
            c.paused,
            c.last_file.clone(),
            c.wallpaper_enabled,
        )
    };
    // 暂停 / 总开关关闭：定时轮播不动作；手动入口只看总开关（apply_one 里还有兜底）。
    if (!manual && snap.3) || !snap.5 {
        return;
    }
    let files = scanner::scan(&snap.0, snap.1);
    let Some(pick) = pick(&files, snap.2, &snap.4) else {
        return;
    };
    apply_one(cfg, worker, on_applied, pick);
}

fn apply_one(
    cfg: &Arc<Mutex<AppConfig>>,
    worker: &Arc<StaWorker>,
    on_applied: &AppliedFn,
    pick: PathBuf,
) {
    // 防御性兜底：总开关关闭时任何路径（缩略图点击 / 定时 / 立即切换）都不许动壁纸。
    // UI 那层也会拦并提示，这里保证即使漏网关也不会把动态壁纸顶掉。
    let (enabled, sync_lock) = {
        let Ok(c) = cfg.lock() else { return };
        (c.wallpaper_enabled, c.sync_lock_screen)
    };
    if !enabled {
        return;
    }
    let path_str = pick.to_string_lossy().to_string();
    if let Ok(mut c) = cfg.lock() {
        c.last_file = path_str.clone();
        crate::config::save(&c);
    }
    // 锁屏同步失败不能影响桌面壁纸：壁纸成功后单独试，失败只写日志
    let on_applied = on_applied.clone();
    worker.post(move || match crate::wallpaper::apply_same_wallpaper(&path_str) {
        Ok(_) => {
            if sync_lock {
                if let Err(e) = crate::lockscreen::set_image(&path_str) {
                    crate::config::log_line(&format!("lock screen failed ({path_str}): {e}"));
                }
            }
            on_applied(path_str)
        }
        Err(e) => crate::config::log_line(&format!("apply failed ({path_str}): {e}")),
    });
}

/// 顺序模式从 last_file 的下一个继续；随机模式避开上一次的文件。
fn pick(files: &[PathBuf], shuffle: bool, last: &str) -> Option<PathBuf> {
    if files.is_empty() {
        return None;
    }
    if files.len() == 1 {
        return Some(files[0].clone());
    }
    if shuffle {
        let mut rng = Rng::new();
        for _ in 0..16 {
            let i = rng.below(files.len());
            if files[i].to_string_lossy().as_ref() != last {
                return Some(files[i].clone());
            }
        }
        Some(files[rng.below(files.len())].clone())
    } else {
        let next = match files.iter().position(|p| p.to_string_lossy().as_ref() == last) {
            Some(i) => (i + 1) % files.len(),
            None => 0,
        };
        Some(files[next].clone())
    }
}

/// 极简 xorshift64*，避免为一次随机引入 rand 依赖
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Self((nanos ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }
}
