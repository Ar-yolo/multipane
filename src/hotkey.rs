// 全局热键：跑在一条专用消息循环线程上。
//
// 为什么不用托盘隐藏窗口的 HWND：那个窗口属于 winit，WM_HOTKEY 会被 winit 的消息泵
// 取走，我们没法插进去。改成**线程级注册**（RegisterHotKey 的 hwnd 传 NULL），
// 消息直接投递到本线程队列，自己 GetMessage 就能收到。不碰别人的窗口过程，
// 也不用装钩子；空闲时线程阻塞在 GetMessage 上，CPU 占用为 0。
//
// 内存成本：一条线程约 8 KB 内核对象 + 4 KB 栈提交，比常驻一个隐藏窗口便宜。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY,
};

const HOTKEY_ID: i32 = 0x5C0;
const WM_RELOAD: u32 = WM_APP + 17;

/// 一个按键组合。`mods` 只放 Ctrl/Alt/Shift/Win 四位，NOREPEAT 在注册时才补。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Combo {
    pub mods: u32,
    pub vk: u32,
}

impl Combo {
    /// 解析 "Ctrl+Alt+Space" 这类写法。大小写不敏感，分隔符接受 `+` 与空格。
    pub fn parse(s: &str) -> Result<Combo, String> {
        let raw = s.trim();
        if raw.is_empty() {
            return Err("快捷键不能为空".into());
        }
        let mut mods = 0u32;
        let mut vk: Option<u32> = None;
        for part in raw.split(['+', ' ']).filter(|p| !p.is_empty()) {
            let p = part.trim().to_ascii_lowercase();
            match p.as_str() {
                "ctrl" | "control" => mods |= MOD_CONTROL.0,
                "alt" => mods |= MOD_ALT.0,
                "shift" => mods |= MOD_SHIFT.0,
                "win" | "meta" | "cmd" => mods |= MOD_WIN.0,
                other => {
                    if vk.is_some() {
                        return Err(format!("「{part}」多余：一个组合只能有一个主键"));
                    }
                    vk = Some(main_key(other).ok_or_else(|| format!("不认识的按键「{part}」"))?);
                }
            }
        }
        let Some(vk) = vk else {
            return Err("缺少主键，例如 Ctrl+Alt+Space 里的 Space".into());
        };
        if mods == 0 {
            return Err("至少需要一个修饰键（Ctrl / Alt / Shift / Win）".into());
        }
        Ok(Combo { mods, vk })
    }

    /// 规范写法，用于显示与写回配置
    pub fn label(&self) -> String {
        let mut out: Vec<String> = Vec::new();
        if self.mods & MOD_CONTROL.0 != 0 {
            out.push("Ctrl".into());
        }
        if self.mods & MOD_ALT.0 != 0 {
            out.push("Alt".into());
        }
        if self.mods & MOD_SHIFT.0 != 0 {
            out.push("Shift".into());
        }
        if self.mods & MOD_WIN.0 != 0 {
            out.push("Win".into());
        }
        out.push(main_key_name(self.vk));
        out.join("+")
    }
}

/// 主键名 → 虚拟键码（只收常用键，够覆盖分屏场景）
fn main_key(s: &str) -> Option<u32> {
    let mut chars = s.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let up = c.to_ascii_uppercase();
        if up.is_ascii_alphanumeric() {
            return Some(up as u32);
        }
    }
    Some(match s {
        "space" => 0x20,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "backspace" => 0x08,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        _ => {
            if let Some(n) = s.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
                if (1..=24).contains(&n) {
                    return Some(0x70 + n - 1);
                }
            }
            return None;
        }
    })
}

fn main_key_name(vk: u32) -> String {
    match vk {
        0x20 => "Space".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x1B => "Esc".into(),
        0x08 => "Backspace".into(),
        0x26 => "Up".into(),
        0x28 => "Down".into(),
        0x25 => "Left".into(),
        0x27 => "Right".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 | 0x41..=0x5A => {
            char::from_u32(vk).map(|c| c.to_string()).unwrap_or_else(|| "Key".into())
        }
        _ => "Key".into(),
    }
}

struct Shared {
    combo: Mutex<Combo>,
    /// 改键请求的回执通道：线程重注册完把结果塞回来，主线程同步等
    answer: Mutex<Option<mpsc::Sender<Result<(), String>>>>,
    /// 当前是否真的占着一个组合。注册失败时是 false ——
    /// 靠它区分"没变化不用动"和"上次就没注册上，得重试"。
    held: AtomicBool,
}

/// 热键句柄。丢掉它不会注销热键（进程退出时由系统回收），
/// 但改键必须走 [`Handle::set`]，因为 UnregisterHotKey 只能在注册它的线程里调用。
///
/// 实现 Clone 是为了让后台重试线程也能拿着它换键（内部是 `Arc` + 线程 id，克隆很便宜）。
#[derive(Clone)]
pub struct Handle {
    tid: u32,
    shared: Arc<Shared>,
}

impl Handle {
    /// 当前是否真的占着组合（启动注册失败时为 false）。
    pub fn held(&self) -> bool {
        self.shared.held.load(Ordering::Relaxed)
    }

    /// 换一个组合。会先注销旧的再注册新的，失败时旧的可能已经没了，
    /// 所以调用方要把错误提示出来，而不是静默。
    pub fn set(&self, combo: Combo) -> Result<(), String> {
        let cur = self.shared.combo.lock().map(|c| *c).ok();
        // 没变化且确实占着 → 直接算成功。不早退的话，探测会撞上"自己已注册"
        // 而被 Windows 判成占用（同一组合不能注册两次），改成自己顶掉自己就失联了。
        if cur == Some(combo) && self.held() {
            return Ok(());
        }
        // **先探后换**：新手势先拿临时 ID 试注册。失败就原样返回错误，
        // 旧热键一个字节都没动 —— 用户试错时不会把能用的热键弄丢。
        if !probe(combo) {
            return Err(format!("{} 已被别的程序占用", combo.label()));
        }
        let (tx, rx) = mpsc::channel();
        if let Ok(mut a) = self.shared.answer.lock() {
            *a = Some(tx);
        }
        if let Ok(mut c) = self.shared.combo.lock() {
            *c = combo;
        }
        unsafe { PostThreadMessageW(self.tid, WM_RELOAD, WPARAM(0), LPARAM(0)) }
            .map_err(|e| format!("唤醒热键线程失败: {e}"))?;
        match rx.recv_timeout(Duration::from_millis(600)) {
            Ok(r) => r,
            Err(_) => Err("热键线程无响应".into()),
        }
    }

    /// 自检用：直接往热键线程投递一条 `WM_HOTKEY`。
    ///
    /// 走的是和真实按键**完全相同**的路径（线程消息队列 → 分支 → on_fire），
    /// 只跳过"系统检测按键"这一步。键盘注入被安全策略拦掉时，这是唯一能
    /// 自动验证"按了之后到底发不发声"的办法。
    pub fn fire_for_test(&self) {
        unsafe {
            let _ = PostThreadMessageW(
                self.tid,
                WM_HOTKEY,
                WPARAM(HOTKEY_ID as usize),
                LPARAM(0),
            );
        }
    }
}

/// 启动热键线程并完成首次注册。返回值里的 `Result` 是**首次注册**的结果：
/// 为 Err 时线程仍在跑（可以靠 `Handle::set` 换键），只是当前没占住任何组合。
pub fn start(combo: Combo, on_fire: Box<dyn Fn() + Send + 'static>) -> (Handle, Result<(), String>) {
    let shared = Arc::new(Shared {
        combo: Mutex::new(combo),
        answer: Mutex::new(None),
        held: AtomicBool::new(false),
    });
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (tid_tx, tid_rx) = mpsc::channel::<u32>();

    let shared_thread = shared.clone();
    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || {
            // 先碰一次消息队列：没有队列时 RegisterHotKey 会失败
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let _ = tid_tx.send(windows::Win32::System::Threading::GetCurrentThreadId());
            }

            let first = unsafe { register(combo) };
            let _ = shared_thread.held.swap(first.is_ok(), Ordering::Relaxed);
            let _ = ready_tx.send(first);

            loop {
                let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if r.0 <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY {
                    on_fire();
                } else if msg.message == WM_RELOAD {
                    unsafe {
                        let _ = UnregisterHotKey(None, HOTKEY_ID);
                    }
                    let combo = shared_thread.combo.lock().map(|c| *c).unwrap_or(combo);
                    let res = unsafe { register(combo) };
                    let _ = shared_thread.held.swap(res.is_ok(), Ordering::Relaxed);
                    if let Ok(mut a) = shared_thread.answer.lock() {
                        if let Some(tx) = a.take() {
                            let _ = tx.send(res);
                        }
                    }
                }
            }
        })
        .expect("热键线程创建失败");

    let tid = tid_rx.recv_timeout(Duration::from_millis(600)).unwrap_or(0);
    let first = ready_rx
        .recv_timeout(Duration::from_millis(600))
        .unwrap_or_else(|_| Err("热键线程启动超时".into()));
    (Handle { tid, shared }, first)
}

unsafe fn register(c: Combo) -> Result<(), String> {
    let mods = HOT_KEY_MODIFIERS(c.mods | MOD_NOREPEAT.0);
    match unsafe { RegisterHotKey(None, HOTKEY_ID, mods, c.vk) } {
        Ok(()) => Ok(()),
        Err(_) => Err(format!(
            "{} 已被别的程序占用，或系统不允许该组合",
            c.label()
        )),
    }
}

/// 试注册用的临时 ID。与 [`HOTKEY_ID`] 岔开，所以能在**旧热键仍然生效**的前提下
/// 探测新组合是否可用 —— 这就是"改键失败不至于把能用的热键弄丢"的关键。
const PROBE_ID: i32 = HOTKEY_ID + 1;

/// 探测某个组合现在能否占住。成功会立刻注销，不留痕迹。
///
/// `RegisterHotKey(None, ...)` 要求调用线程有消息队列，否则直接失败；
/// 用一次 `PeekMessage` 兜底建队列（已经存在时是空操作）。
pub fn probe(c: Combo) -> bool {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let mods = HOT_KEY_MODIFIERS(c.mods | MOD_NOREPEAT.0);
        if RegisterHotKey(None, PROBE_ID, mods, c.vk).is_ok() {
            let _ = UnregisterHotKey(None, PROBE_ID);
            true
        } else {
            false
        }
    }
}

/// 候选组合，冲突时按顺序挑第一个能占住的推荐给用户。
const FALLBACKS: [&str; 5] = [
    "Ctrl+Alt+S",
    "Ctrl+Alt+W",
    "Ctrl+Shift+Space",
    "Ctrl+Alt+D",
    "Win+Alt+Space",
];

/// 给一个当前空闲的备选组合。全都被占时返回 `None`（那就让用户自己填）。
pub fn suggest_free(current: Combo) -> Option<Combo> {
    FALLBACKS
        .iter()
        .filter_map(|s| Combo::parse(s).ok())
        .find(|c| *c != current && probe(*c))
}
