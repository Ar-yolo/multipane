// 快捷键录制：只在点「录制」后的几秒内安装全局低级钩子，捕获第一个有效组合
// （键盘键或鼠标中键 / 侧键）后立即卸载钩子、退出线程。
//
// 为什么录制用临时低级钩子而不是 Slint 的键盘事件：
// - 鼠标中键 / 侧键（X1/X2）在窗口内未必能拿到，低级鼠标钩子能统一捕获；
// - 录制时需要吞掉按键，避免 Win+L、Alt+Tab 等系统组合在录制途中生效；
// - 钩子只在录制期间存在，平时零钩子、零线程、零 CPU。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, PostQuitMessage,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, MSG, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_APP, WM_KEYDOWN, WM_KEYUP, WM_MBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
};

use crate::hotkey::{self, Combo, Key, MouseBtn};

const WM_REC_CANCEL: u32 = WM_APP + 19;
/// 线程自投的"消息泵已就绪"哨兵：确认录制线程真的进入 GetMessage 循环后才返回成功，
/// 否则紧接着注入的按键会落在钩子尚未开始派发的空档里。
const WM_REC_READY: u32 = WM_APP + 20;

/// 录制结束的原因（回调在主线程事件循环里处理）。
#[derive(Debug)]
pub enum RecordEnd {
    Captured(Combo),
    Cancelled,
    Error(String),
}

/// 钩子回调内部先记下结果，再由线程循环统一取出。
enum HookEnd {
    Captured(Combo),
    Error(String),
}

static HOOK_END: Mutex<Option<HookEnd>> = Mutex::new(None);
/// 录制期间按下的修饰键。键盘钩子吞掉了事件，不能保证 GetAsyncKeyState 同步可见，
/// 因此自己记；开始时用当前物理状态初始化一次（防止开始前就按着修饰键）。
static MODS: AtomicU32 = AtomicU32::new(0);
/// 同一时刻只允许一个录制会话。
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn finish(end: HookEnd) {
    if let Ok(mut g) = HOOK_END.lock() {
        if g.is_none() {
            *g = Some(end);
            // 钩子回调跑在录制线程消息泵里，投递 WM_QUIT 让循环退出后统一卸载
            unsafe { PostQuitMessage(0) };
        }
    }
}

fn cancel_now() {
    unsafe { PostQuitMessage(0) };
}

/// 修饰键 → 位。中英文键盘的左右键都映射到同一个逻辑修饰位。
fn mod_bit(vk: u32) -> Option<u32> {
    match vk {
        0x10 | 0xA0 | 0xA1 => Some(MOD_SHIFT.0),   // Shift / LShift / RShift
        0x11 | 0xA2 | 0xA3 => Some(MOD_CONTROL.0), // Ctrl / LCtrl / RCtrl
        0x12 | 0xA4 | 0xA5 => Some(MOD_ALT.0),     // Alt / LAlt / RAlt
        0x5B | 0x5C => Some(MOD_WIN.0),            // LWin / RWin
        _ => None,
    }
}

unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let msg = wparam.0 as u32;
    let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let vk = kb.vkCode;
    if let Some(bit) = mod_bit(vk) {
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            MODS.fetch_or(bit, Ordering::Relaxed);
        } else if msg == WM_KEYUP || msg == WM_SYSKEYUP {
            MODS.fetch_and(!bit, Ordering::Relaxed);
        }
        return LRESULT(1);
    }
    if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
        let mods = MODS.load(Ordering::Relaxed);
        if vk == VK_ESCAPE.0 as u32 && mods == 0 {
            cancel_now();
            return LRESULT(1);
        }
        match Combo::new(mods, Key::Vk(vk)) {
            Ok(c) => finish(HookEnd::Captured(c)),
            Err(e) => finish(HookEnd::Error(e)),
        }
    }
    // 录制期间吞掉全部键盘事件，避免 Win / Alt 组合在录制途中触发系统动作
    LRESULT(1)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let msg = wparam.0 as u32;
    let btn = match msg {
        WM_MBUTTONDOWN => Some(MouseBtn::Middle),
        WM_XBUTTONDOWN => {
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            match (ms.mouseData >> 16) & 0xFFFF {
                1 => Some(MouseBtn::X1),
                2 => Some(MouseBtn::X2),
                _ => None,
            }
        }
        _ => None,
    };
    if let Some(btn) = btn {
        let mods = MODS.load(Ordering::Relaxed);
        match Combo::new(mods, Key::Mouse(btn)) {
            Ok(c) => finish(HookEnd::Captured(c)),
            Err(e) => finish(HookEnd::Error(e)),
        }
        // 吞掉本次按键，避免侧键同时触发浏览器的后退/前进
        return LRESULT(1);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 正在进行的录制会话。drop 时自动取消（例如设置窗口被关掉）。
pub struct Recording {
    tid: u32,
}

impl Recording {
    /// 取消录制；可重复调用，重复调用无害。
    pub fn cancel(&self) {
        if self.tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.tid, WM_REC_CANCEL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// 开始录制。`on_end` 在录制线程卸载钩子后调用（主程序里记得转投事件循环）。
pub fn start<F>(on_end: F) -> Result<Recording, String>
where
    F: FnOnce(RecordEnd) + Send + 'static,
{
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return Err("已经在录制中".into());
    }
    if let Ok(mut g) = HOOK_END.lock() {
        *g = None;
    }
    MODS.store(hotkey::current_mods(), Ordering::SeqCst);

    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
    let spawned = std::thread::Builder::new()
        .name("hotkey-record".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let installed = unsafe { install_hooks() };
            let (kb, mouse) = match installed {
                Ok(h) => h,
                Err(e) => {
                    ACTIVE.store(false, Ordering::SeqCst);
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
            // 先投一条哨兵消息，等消息泵真的转起来再通知调用方
            unsafe {
                let _ = PostThreadMessageW(tid, WM_REC_READY, WPARAM(0), LPARAM(0));
            }

            let mut msg = MSG::default();
            loop {
                let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if r.0 <= 0 {
                    break;
                }
                if msg.message == WM_REC_READY {
                    let _ = ready_tx.send(Ok(tid));
                } else if msg.message == WM_REC_CANCEL {
                    break;
                }
            }
            unsafe {
                let _ = UnhookWindowsHookEx(kb);
                let _ = UnhookWindowsHookEx(mouse);
            }
            let end = HOOK_END.lock().ok().and_then(|mut g| g.take());
            let result = match end {
                Some(HookEnd::Captured(c)) => RecordEnd::Captured(c),
                Some(HookEnd::Error(e)) => RecordEnd::Error(e),
                None => RecordEnd::Cancelled,
            };
            ACTIVE.store(false, Ordering::SeqCst);
            on_end(result);
        });
    if let Err(e) = spawned {
        ACTIVE.store(false, Ordering::SeqCst);
        return Err(format!("创建录制线程失败：{e}"));
    }

    match ready_rx.recv_timeout(Duration::from_millis(800)) {
        Ok(Ok(tid)) => Ok(Recording { tid }),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            ACTIVE.store(false, Ordering::SeqCst);
            Err("录制线程启动超时".into())
        }
    }
}

unsafe fn install_hooks(
) -> Result<
    (
        windows::Win32::UI::WindowsAndMessaging::HHOOK,
        windows::Win32::UI::WindowsAndMessaging::HHOOK,
    ),
    String,
> {
    let hmod = unsafe { GetModuleHandleW(None) }
        .map(|m| HINSTANCE(m.0))
        .map_err(|e| format!("获取模块句柄失败：{e}"))?;
    let kb = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), Some(hmod), 0) }
        .map_err(|e| format!("安装键盘钩子失败：{e}"))?;
    match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hmod), 0) } {
        Ok(mouse) => Ok((kb, mouse)),
        Err(e) => {
            unsafe {
                let _ = UnhookWindowsHookEx(kb);
            }
            Err(format!("安装鼠标钩子失败：{e}"))
        }
    }
}
