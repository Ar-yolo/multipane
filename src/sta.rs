// 专用 STA 线程：所有 COM 调用都排到这里执行，避免 APARTMENT 冲突。

use std::sync::mpsc::{channel, Sender};
use std::thread;

type Job = Box<dyn FnOnce() + Send>;

pub struct StaWorker {
    tx: Sender<Job>,
}

impl StaWorker {
    pub fn new() -> Self {
        let (tx, rx) = channel::<Job>();
        thread::Builder::new()
            .name("wallpaper-sta".into())
            .spawn(move || {
                crate::wallpaper::init_sta();
                for job in rx {
                    job();
                }
                crate::wallpaper::uninit();
            })
            .expect("无法创建 STA 线程");
        Self { tx }
    }

    pub fn post(&self, f: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Box::new(f));
    }
}
