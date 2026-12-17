// 缩略图服务：单后台线程顺序解码，带小容量 LRU 缓存；结果以原始 RGBA 交回，由主线程转成 slint::Image。
// 关键：界面里的 model 本身就是一份缓存（可见行才持有图片），所以这里只保留很小的热窗口，
// 避免同一张图在内存里存两份、并让长时间滚动后内存不会一路涨。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::thread;

pub const THUMB_W: u32 = 192;
pub const THUMB_H: u32 = 108;

/// 热缓存条数。网格一屏 3×3=9 格，32 条足够覆盖两次来回滚动；
/// 再大的话收益很低：model 已持有可见图片，缓存只是加速重复解码。
const CACHE_MAX: usize = 32;

/// 单张图解码上限（像素数）。超过直接跳过并记日志，避免超大拼接图把进程撑爆。
const MAX_PIXELS: u64 = 60_000_000;

enum Cmd {
    Load(PathBuf),
    Clear,
}

#[derive(Clone)]
pub struct Thumb {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// 回调：路径 + 结果（解码失败为 None，下游需标记 loaded 以免无限重试）
/// 只在缩略图线程内调用，因此只需 Send，不需要 Sync
pub type ReadyFn = Box<dyn Fn(PathBuf, Option<Thumb>) + Send>;

pub struct ThumbService {
    tx: Mutex<Sender<Cmd>>,
}

impl ThumbService {
    pub fn start(on_ready: ReadyFn) -> Self {
        let (tx, rx) = channel::<Cmd>();
        thread::Builder::new()
            .name("thumbs".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let mut cache: std::collections::HashMap<PathBuf, Thumb> =
                    std::collections::HashMap::new();
                let mut order: VecDeque<PathBuf> = VecDeque::new();
                for cmd in rx {
                    let req = match cmd {
                        Cmd::Clear => {
                            cache.clear();
                            order.clear();
                            continue;
                        }
                        Cmd::Load(p) => p,
                    };
                    if let Some(t) = cache.get(&req) {
                        on_ready(req, Some(t.clone()));
                        continue;
                    }
                    let res = load(&req);
                    if let Some(t) = &res {
                        cache.insert(req.clone(), t.clone());
                        order.push_back(req.clone());
                        while order.len() > CACHE_MAX {
                            if let Some(old) = order.pop_front() {
                                cache.remove(&old);
                            }
                        }
                    } else {
                        crate::config::log_line(&format!("thumb decode failed: {}", req.display()));
                    }
                    on_ready(req, res);
                }
            })
            .expect("无法创建缩略图线程");
        Self {
            tx: Mutex::new(tx),
        }
    }

    pub fn request(&self, path: PathBuf) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(Cmd::Load(path));
        }
    }

    /// 清空热缓存。窗口收进托盘后调用，把这几 MB 还给系统；
    /// 可见行的图片仍在 model 里（约 1 MB），重开窗口不会闪烁。
    pub fn clear(&self) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(Cmd::Clear);
        }
    }
}

/// 等比缩放到覆盖目标尺寸后居中裁剪，避免拉伸变形。
fn load(path: &Path) -> Option<Thumb> {
    // 先只读头部尺寸，超大图直接放弃，不做一次几十 MB 的解码
    if let Ok((w, h)) = image::image_dimensions(path) {
        if (w as u64) * (h as u64) > MAX_PIXELS {
            crate::config::log_line(&format!(
                "thumb skipped (too large {}x{}): {}",
                w,
                h,
                path.display()
            ));
            return None;
        }
    }

    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let img = reader.decode().ok()?;
    let (iw, ih) = (img.width().max(1), img.height().max(1));
    let scale = (THUMB_W as f32 / iw as f32).max(THUMB_H as f32 / ih as f32);
    let nw = ((iw as f32 * scale).round() as u32).max(THUMB_W);
    let nh = ((ih as f32 * scale).round() as u32).max(THUMB_H);
    let resized = img.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
    let cropped = image::imageops::crop_imm(
        &resized,
        (nw - THUMB_W) / 2,
        (nh - THUMB_H) / 2,
        THUMB_W,
        THUMB_H,
    )
    .to_image();
    Some(Thumb {
        w: THUMB_W,
        h: THUMB_H,
        rgba: cropped.into_raw(),
    })
}
