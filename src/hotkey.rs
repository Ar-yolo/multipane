// 全局热键：跑在一条专用消息循环线程上。
//
// 为什么不用托盘隐藏窗口的 HWND：那个窗口属于 winit，消息会被 winit 的消息泵
// 取走，我们没法插进去。改成本线程的线程级注册（RegisterHotKey 的 hwnd 传 NULL），
// 消息直接投递到本线程队列，自己 GetMessage 就能收到。不碰别人的窗口过程，
// 空闲时线程阻塞在 GetMessage 上，CPU 占用为 0。
//
// 内存成本：一条线程约 8 KB 内核对象 + 4 KB 栈提交，比常驻一个隐藏窗口便宜。
//
// 鼠标按键（中键 / 侧键 X1 X2）没法用 RegisterHotKey，Windows 也没有对应的
// "占位式"全局热键接口；只有**真的把配置换成鼠标组合**时，才在同一条热键线程里
// 惰性创建一个消息专用隐藏窗口并注册 Raw Input（RIDEV_INPUTSINK）。默认键盘
// 热键下不建窗口、不注册 Raw Input、不装钩子，和以前完全一样。
// Raw Input 只做被动监听，不会拦截原按键（侧键在浏览器里的后退/前进照常发生）。

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MBUTTON, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowLongPtrW,
    PeekMessageW, PostThreadMessageW, SetWindowLongPtrW, GWLP_USERDATA, GWLP_WNDPROC,
    HWND_MESSAGE, MSG, PM_NOREMOVE, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_5_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, WM_APP, WM_HOTKEY, WM_INPUT, WINDOW_EX_STYLE, WS_POPUP,
};

const HOTKEY_ID: i32 = 0x5C0;
const WM_RELOAD: u32 = WM_APP + 17;
const WM_MOUSE_FIRE: u32 = WM_APP + 18;

/// 鼠标主键：中键、侧键一（通常"后退"）、侧键二（通常"前进"）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseBtn {
    Middle,
    X1,
    X2,
}

impl MouseBtn {
    /// 配置里的规范名字（保留英文，配置文本稳定）
    fn name(self) -> &'static str {
        match self {
            MouseBtn::Middle => "Middle",
            MouseBtn::X1 => "Mouse4",
            MouseBtn::X2 => "Mouse5",
        }
    }

    /// 解析别名。除英文常见写法外，也认「中键 / 侧键1 / 侧键2」。
    fn from_token(s: &str) -> Option<Self> {
        match s {
            "middle" | "mouse3" | "m3" | "mmb" | "中键" => Some(MouseBtn::Middle),
            "mouse4" | "x1" | "xbutton1" | "side1" | "m4" | "侧键1" => Some(MouseBtn::X1),
            "mouse5" | "x2" | "xbutton2" | "side2" | "m5" | "侧键2" => Some(MouseBtn::X2),
            _ => None,
        }
    }

    /// 对应 GetAsyncKeyState 能查询的虚拟键码（给选择层"点外面收起"排除热键自身用）
    fn vk(self) -> u32 {
        match self {
            MouseBtn::Middle => VK_MBUTTON.0 as u32,
            MouseBtn::X1 => VK_XBUTTON1.0 as u32,
            MouseBtn::X2 => VK_XBUTTON2.0 as u32,
        }
    }
}

/// 当前生效的鼠标热键对应的虚拟键码；键盘热键或未注册时为 None。
/// 选择层的外部点击监听要跳过这颗键：它按下时由热键自己决定开关，不能被当成
/// "点了外面"先收起、再被热键切换重新打开。
static MOUSE_TRIGGER_VK: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

pub fn mouse_trigger_vk() -> Option<u32> {
    match MOUSE_TRIGGER_VK.load(Ordering::Relaxed) {
        0 => None,
        v => Some(v),
    }
}

/// 组合里的主键：键盘虚拟键码或鼠标按键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Vk(u32),
    Mouse(MouseBtn),
}

/// 一个按键组合。`mods` 只放 Ctrl/Alt/Shift/Win 四位，NOREPEAT 在注册时才补。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Combo {
    pub mods: u32,
    pub key: Key,
}

impl Combo {
    /// 由修饰键与主键构造并校验规则：
    /// - 键盘键：必须至少带一个修饰键（与旧版一致）；
    /// - 鼠标中键：必须带修饰键（裸中键被大量程序用于滚动 / 新标签，容易误触）；
    /// - 鼠标侧键：允许单按，也允许搭配修饰键。
    pub fn new(mods: u32, key: Key) -> Result<Combo, String> {
        let mods = mods & (MOD_CONTROL.0 | MOD_ALT.0 | MOD_SHIFT.0 | MOD_WIN.0);
        match key {
            Key::Vk(vk) => {
                if !is_supported_vk(vk) {
                    return Err("不支持的按键，请换一个主键".into());
                }
                if mods == 0 {
                    return Err("键盘快捷键至少需要一个修饰键（Ctrl / Alt / Shift / Win）".into());
                }
            }
            Key::Mouse(MouseBtn::Middle) => {
                if mods == 0 {
                    return Err("鼠标中键需搭配 Ctrl / Alt / Shift / Win 使用".into());
                }
            }
            Key::Mouse(_) => {}
        }
        Ok(Combo { mods, key })
    }

    /// 解析 "Ctrl+Alt+Space" 这类写法。大小写不敏感，分隔符接受 `+` 与空格。
    /// 鼠标主键写法：Middle / Mouse4 / Mouse5（别名见 MouseBtn::from_token）。
    pub fn parse(s: &str) -> Result<Combo, String> {
        let raw = s.trim();
        if raw.is_empty() {
            return Err("快捷键不能为空".into());
        }
        let mut mods = 0u32;
        let mut key: Option<Key> = None;
        for part in raw.split(['+', ' ']).filter(|p| !p.is_empty()) {
            let p = part.trim().to_ascii_lowercase();
            match p.as_str() {
                "ctrl" | "control" => mods |= MOD_CONTROL.0,
                "alt" => mods |= MOD_ALT.0,
                "shift" => mods |= MOD_SHIFT.0,
                "win" | "meta" | "cmd" => mods |= MOD_WIN.0,
                other => {
                    if key.is_some() {
                        return Err(format!("「{part}」多余：一个组合只能有一个主键"));
                    }
                    if let Some(btn) = MouseBtn::from_token(other) {
                        key = Some(Key::Mouse(btn));
                    } else {
                        let vk = main_key(other)
                            .ok_or_else(|| format!("不认识的按键「{part}」"))?;
                        key = Some(Key::Vk(vk));
                    }
                }
            }
        }
        let Some(key) = key else {
            return Err("缺少主键，例如 Ctrl+Alt+Space 里的 Space".into());
        };
        Combo::new(mods, key)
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
        out.push(match self.key {
            Key::Vk(vk) => main_key_name(vk),
            Key::Mouse(btn) => btn.name().into(),
        });
        out.join("+")
    }

    pub fn is_mouse(&self) -> bool {
        matches!(self.key, Key::Mouse(_))
    }
}

/// 当前按下的修饰键（Ctrl/Alt/Shift/Win，左右任一）。录制与鼠标触发都用它。
///
/// 用 `GetAsyncKeyState` 而不是自己维护按键状态：鼠标事件与键盘钩子回调里都能
/// 直接拿到当时的物理状态，不用额外装键盘监听。
pub fn current_mods() -> u32 {
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) < 0 };
    let mut mods = 0u32;
    if down(VK_LCONTROL) || down(VK_RCONTROL) {
        mods |= MOD_CONTROL.0;
    }
    if down(VK_LMENU) || down(VK_RMENU) {
        mods |= MOD_ALT.0;
    }
    if down(VK_LSHIFT) || down(VK_RSHIFT) {
        mods |= MOD_SHIFT.0;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        mods |= MOD_WIN.0;
    }
    mods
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

/// 录制/解析都会走到这里：只有能写回配置并被 `parse` 重新认识的键才算支持。
fn is_supported_vk(vk: u32) -> bool {
    main_key_name(vk) != "Key"
}

struct Shared {
    combo: Mutex<Combo>,
    /// 改键请求的回执通道：线程重注册完把结果塞回来，主线程同步等
    answer: Mutex<Option<mpsc::Sender<Result<(), String>>>>,
    /// 当前是否真的占着一个组合（或鼠标监听是否已激活）。启动注册失败时是 false ——
    /// 靠它区分"没变化不用动"和"上次就没注册上，得重试"。
    held: AtomicBool,
    /// 录制快捷键期间暂时屏蔽触发（不注销注册，也不拆鼠标监听）
    paused: AtomicBool,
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

    /// 录制期间暂停触发：注册与鼠标监听原样保留，只是不再响应按下。
    pub fn pause(&self) {
        self.shared.paused.store(true, Ordering::SeqCst);
    }

    /// 结束录制后恢复触发。
    pub fn resume(&self) {
        self.shared.paused.store(false, Ordering::SeqCst);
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
        // **先探后换**：键盘新手势先拿临时 ID 试注册。失败就原样返回错误，
        // 旧热键一个字节都没动 —— 用户试错时不会把能用的热键弄丢。
        // 鼠标热键是被动监听，不占位也无需探测。
        if !combo.is_mouse() && !probe(combo) {
            return Err(format!("{} 已被别的程序占用", combo.label()));
        }
        let (tx, rx) = mpsc::channel();
        if let Ok(mut a) = self.shared.answer.lock() {
            *a = Some(tx);
        }
        if let Ok(mut c) = self.shared.combo.lock() {
            *c = combo;
        }
        if let Err(e) = unsafe { PostThreadMessageW(self.tid, WM_RELOAD, WPARAM(0), LPARAM(0)) } {
            if let Some(old) = cur {
                if let Ok(mut c) = self.shared.combo.lock() {
                    *c = old;
                }
            }
            return Err(format!("唤醒热键线程失败: {e}"));
        }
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

/// 热键线程内维护的实际生效状态（与配置里的目标组合分开，失败时才能回退）。
struct ThreadState {
    applied: Combo,
    kb_active: bool,
    mouse_active: bool,
    hwnd: Option<HWND>,
}

/// 启动热键线程并完成首次注册。返回值里的 `Result` 是**首次注册**的结果：
/// 为 Err 时线程仍在跑（可以靠 `Handle::set` 换键），只是当前没占住任何组合。
pub fn start(combo: Combo, on_fire: Box<dyn Fn() + Send + 'static>) -> (Handle, Result<(), String>) {
    let shared = Arc::new(Shared {
        combo: Mutex::new(combo),
        answer: Mutex::new(None),
        held: AtomicBool::new(false),
        paused: AtomicBool::new(false),
    });
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (tid_tx, tid_rx) = mpsc::channel::<u32>();

    let shared_thread = shared.clone();
    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || {
            // 先碰一次消息队列：没有队列时 RegisterHotKey / PostThreadMessage 会失败
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let _ = tid_tx.send(windows::Win32::System::Threading::GetCurrentThreadId());
            }

            let mut state = ThreadState {
                applied: combo,
                kb_active: false,
                mouse_active: false,
                hwnd: None,
            };
            let first = switch_to(combo, &mut state, &shared_thread);
            sync_mouse_trigger(&state);
            let _ = shared_thread
                .held
                .store(state.kb_active || state.mouse_active, Ordering::Relaxed);
            let _ = ready_tx.send(first);

            loop {
                let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if r.0 <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY || msg.message == WM_MOUSE_FIRE {
                    if !shared_thread.paused.load(Ordering::Relaxed) {
                        on_fire();
                    }
                } else if msg.message == WM_RELOAD {
                    let new = shared_thread
                        .combo
                        .lock()
                        .map(|c| *c)
                        .unwrap_or(state.applied);
                    let res = switch_to(new, &mut state, &shared_thread);
                    if res.is_err() {
                        // 新组合没生效：把目标恢复成仍在生效的旧组合，
                        // 调用方随后按“旧热键还在”提示即可。
                        if let Ok(mut c) = shared_thread.combo.lock() {
                            *c = state.applied;
                        }
                    }
                    let _ = shared_thread
                        .held
                        .store(state.kb_active || state.mouse_active, Ordering::Relaxed);
                    sync_mouse_trigger(&state);
                    if let Ok(mut a) = shared_thread.answer.lock() {
                        if let Some(tx) = a.take() {
                            let _ = tx.send(res);
                        }
                    }
                } else {
                    // 鼠标监听窗口的 WM_INPUT 等窗口消息必须经 DispatchMessage 才会进 WndProc
                    unsafe {
                        DispatchMessageW(&msg);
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

/// 把当前生效的鼠标热键同步给选择层外部点击监听（0 = 当前是键盘热键）。
fn sync_mouse_trigger(state: &ThreadState) {
    let vk = match state.applied.key {
        Key::Mouse(btn) if state.mouse_active => btn.vk(),
        _ => 0,
    };
    MOUSE_TRIGGER_VK.store(vk, Ordering::Relaxed);
}

/// 把线程状态切到 `new`：键盘走 RegisterHotKey、鼠标走 Raw Input 惰性监听。
/// 先让新方式就绪再撤旧方式；失败时尽量把旧方式恢复，保持"旧热键仍可用"。
fn switch_to(new: Combo, state: &mut ThreadState, shared: &Arc<Shared>) -> Result<(), String> {
    if state.applied == new && (state.kb_active || state.mouse_active) {
        return Ok(());
    }
    let old = state.applied;
    let old_kb = state.kb_active;
    match new.key {
        Key::Vk(_) => {
            if state.kb_active {
                unsafe {
                    let _ = UnregisterHotKey(None, HOTKEY_ID);
                }
                state.kb_active = false;
            }
            match unsafe { register(new) } {
                Ok(()) => {
                    state.kb_active = true;
                    if state.mouse_active {
                        unsafe { unregister_mouse_raw() };
                        state.mouse_active = false;
                    }
                    state.applied = new;
                    Ok(())
                }
                Err(e) => {
                    // 旧的是键盘且刚被我们注销：尝试原样装回去
                    if old_kb && !old.is_mouse() {
                        if unsafe { register(old) }.is_ok() {
                            state.kb_active = true;
                        }
                    }
                    Err(e)
                }
            }
        }
        Key::Mouse(_) => {
            let hwnd = match state.hwnd {
                Some(h) => h,
                None => {
                    let h = unsafe { create_mouse_window(shared) }?;
                    state.hwnd = Some(h);
                    h
                }
            };
            if !state.mouse_active {
                unsafe { register_mouse_raw(hwnd) }?;
                state.mouse_active = true;
            }
            if state.kb_active {
                unsafe {
                    let _ = UnregisterHotKey(None, HOTKEY_ID);
                }
                state.kb_active = false;
            }
            state.applied = new;
            Ok(())
        }
    }
}

unsafe fn register(c: Combo) -> Result<(), String> {
    let Key::Vk(vk) = c.key else {
        return Err("鼠标热键不走 RegisterHotKey".into());
    };
    let mods = HOT_KEY_MODIFIERS(c.mods | MOD_NOREPEAT.0);
    match unsafe { RegisterHotKey(None, HOTKEY_ID, mods, vk) } {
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
/// 鼠标组合不占位，恒可"通过"。
pub fn probe(c: Combo) -> bool {
    let Key::Vk(vk) = c.key else {
        return true;
    };
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let mods = HOT_KEY_MODIFIERS(c.mods | MOD_NOREPEAT.0);
        if RegisterHotKey(None, PROBE_ID, mods, vk).is_ok() {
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

// ---------- 鼠标按键监听（仅鼠标热键启用） ----------

/// 消息专用隐藏窗口里只处理 WM_INPUT：不用另注册窗口类，直接子类化内建 STATIC。
unsafe extern "system" fn mouse_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Shared;
        if !ptr.is_null() {
            unsafe { handle_raw_mouse(&*ptr, lparam) };
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 在热键线程里创建一次消息专用窗口（只在首次切到鼠标组合时调用）。
unsafe fn create_mouse_window(shared: &Arc<Shared>) -> Result<HWND, String> {
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("multipane-hotkey-mouse"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .map_err(|e| format!("创建鼠标监听窗口失败：{e}"))?;
    // 窗口活在热键线程里直到进程退出；USERDATA 指向的 Arc 只有这一份引用，
    // 刻意不释放（一条额外强引用，几十字节），避免窗口销毁时出现悬垂指针。
    let ptr = Arc::into_raw(shared.clone());
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            mouse_wndproc as *const () as usize as isize,
        );
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
    }
    Ok(hwnd)
}

unsafe fn register_mouse_raw(hwnd: HWND) -> Result<(), String> {
    let dev = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop
        usUsage: 0x02,     // Mouse
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    unsafe { RegisterRawInputDevices(&[dev], size_of::<RAWINPUTDEVICE>() as u32) }
        .map_err(|e| format!("注册鼠标热键监听失败：{e}"))
}

unsafe fn unregister_mouse_raw() {
    let dev = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    unsafe {
        let _ = RegisterRawInputDevices(&[dev], size_of::<RAWINPUTDEVICE>() as u32);
    }
}

/// 从 WM_INPUT 的 lParam 里取出鼠标按钮事件：只关心中键 / 侧键按下，移动直接放过。
unsafe fn handle_raw_mouse(shared: &Shared, lparam: LPARAM) {
    if shared.paused.load(Ordering::Relaxed) {
        return;
    }
    let hraw = HRAWINPUT(lparam.0 as *mut c_void);
    let header = size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0u32;
    let probe = unsafe { GetRawInputData(hraw, RID_INPUT, None, &mut size, header) };
    if probe == u32::MAX || size == 0 || size as usize > 512 {
        return;
    }
    // u64 数组保证 8 字节对齐（RAWINPUT 里含指针 / u64 字段）
    let mut buf = [0u64; 64];
    let mut sz = size;
    let got = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut sz,
            header,
        )
    };
    if got == u32::MAX {
        return;
    }
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }
    let flags = unsafe { raw.data.mouse.Anonymous.Anonymous.usButtonFlags } as u32;
    let btn = if flags & RI_MOUSE_MIDDLE_BUTTON_DOWN != 0 {
        MouseBtn::Middle
    } else if flags & RI_MOUSE_BUTTON_4_DOWN != 0 {
        MouseBtn::X1
    } else if flags & RI_MOUSE_BUTTON_5_DOWN != 0 {
        MouseBtn::X2
    } else {
        return;
    };
    let combo = match shared.combo.lock() {
        Ok(c) => *c,
        Err(_) => return,
    };
    if combo.key != Key::Mouse(btn) || combo.mods != current_mods() {
        return;
    }
    unsafe {
        let _ = PostThreadMessageW(GetCurrentThreadId(), WM_MOUSE_FIRE, WPARAM(0), LPARAM(0));
    }
}
