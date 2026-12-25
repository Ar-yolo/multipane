// 分屏选择层：常驻窗口、热键唤起、点卡片把目标窗口摆到某个区域。
//
// v0.4.2 从 main.rs 搬到独立模块。搬之前 main.rs 有 2035 行，CLI 分支、托盘菜单、
// 设置界面、选择层四摊子混在一起，改选择层得在两千行里翻。选择层的状态机
// （唤醒 → 分配 → 收起）是一个内聚的整体，边界单独切出来之后两边都好维护。
//
// 与 picker.rs 的分工：picker.rs 只回答"有哪些窗口、怎么抓一张图"，
// 本模块管"什么时候显示、怎么摆、什么时候自动收起"。

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};
use windows::Win32::Foundation::{HWND, LRESULT, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect, IsHungAppWindow};

use crate::p_hotkey_label;
use crate::{
    display, elevate, layout, picker, window, winutil, PickerCard, PickerWindow, ZoneRow,
};

/// 选择层标题。定位自己的窗口靠「标题 + pid」，见 [`window::find_own_window`]。
/// 与 ui/picker.slint 的 `title` 保持一致。
pub(crate) const PICKER_TITLE: &str = "分屏管理";

/// 每页最多列多少张卡片（3 列 × 2 行）。窗口数超过这个值就分页，
/// 不再截断丢弃：翻页保留紧凑的固定尺寸面板，不必改成滚动列表。
pub(crate) const PICKER_PAGE_SIZE: usize = 6;

/// 界面尺寸（逻辑像素）。必须与 ui/picker.slint 的 width / height 同步 ——
/// 这里既用来算居中位置，也用来校正被系统压小的窗口。
/// 宽 = 1000（卡片网格）+ 两侧各 16；高随当前页卡片行数变化：单行 372、两行 634（含底栏 48）。
const PICKER_W: f32 = 1032.0;
const PICKER_H_ONE_ROW: f32 = 372.0;
/// 每多一行卡片（248 高 + 14 间距）窗口增加的高度。
const PICKER_H_PER_ROW: f32 = 262.0;
/// 底栏（34 高 + 上方 14 间距）占的高度：只有状态文本非空或多页需要翻页时才出现，
/// 空闲时整行不参与布局，窗口少 48px（与 picker.slint 的 `has-footer ? 110 : 62` 同步）。
const PICKER_FOOTER_H: f32 = 48.0;
/// 选择层窗口外框圆角（逻辑像素）。与 ui/picker.slint 根 Rectangle 的
/// `border-radius: 12px` 以及卡片圆角 12px 保持一致；物理半径按窗口 DPI 缩放。
pub(crate) const PICKER_RADIUS: f32 = 12.0;

/// 选择层窗口要摘掉的系统帧样式位：标题栏/边框/系统菜单/最小化/最大化。
///
/// winit 0.30 对 `no-frame` 窗口仍下发 `WS_CAPTION | WS_BORDER | WS_SYSMENU`
/// （靠 WM_NCCALCSIZE 把客户区铺满来“藏”标题栏）。一旦 DWM 走经典非客户区
/// 渲染（锁屏/远程/基础主题回退），系统会把「分屏管理」原生标题条画在客户区
/// 顶部，盖住头部文案 —— 就是 v0.5.5 截图里的“标题栏有问题”。选择层固定尺寸、
/// 不需要 Aero Snap / 系统菜单，直接摘掉帧样式位最稳。
const PICKER_FRAME_BITS: u32 = windows::Win32::UI::WindowsAndMessaging::WS_CAPTION.0
    | windows::Win32::UI::WindowsAndMessaging::WS_THICKFRAME.0
    | windows::Win32::UI::WindowsAndMessaging::WS_SYSMENU.0
    | windows::Win32::UI::WindowsAndMessaging::WS_MINIMIZEBOX.0
    | windows::Win32::UI::WindowsAndMessaging::WS_MAXIMIZEBOX.0;

/// winit 原始窗口过程。winit 每次改窗口 flag（hide/show/置顶/焦点）都会重新
/// `SetWindowLongW(GWL_STYLE, …)` 把 WS_CAPTION 写回来，所以必须用子类在
/// WM_STYLECHANGING 里过滤掉，单次 SetWindowLong 只是治标。
static PICKER_ORIG_PROC: AtomicIsize = AtomicIsize::new(0);

/// 摘掉选择层的系统帧样式并安装 STYLECHANGING 过滤（幂等，可重复调用）。
fn strip_picker_frame(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_STYLE, GWLP_WNDPROC,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    };
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        let ours = picker_frame_proc as *const () as isize;
        if cur != 0 && cur != ours {
            PICKER_ORIG_PROC.store(cur, Ordering::Relaxed);
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ours);
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let stripped = style & !PICKER_FRAME_BITS;
        if stripped != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, stripped as isize);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

unsafe extern "system" fn picker_frame_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    mut lparam: LPARAM,
) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, STYLESTRUCT, WM_NCACTIVATE, WM_NCPAINT,
        WM_STYLECHANGING, WNDPROC,
    };
    // 在样式真正写入前把标题栏位改掉：winit 的 SetWindowLongW 也会经过这里
    if msg == WM_STYLECHANGING && lparam.0 != 0 {
        let ss = lparam.0 as *mut STYLESTRUCT;
        unsafe { (*ss).styleNew &= !PICKER_FRAME_BITS };
    }
    // 点击区域按钮会激活被摆放的目标窗口，选择层随之失焦。此时 DefWindowProc
    // 处理 WM_NCACTIVATE 会按 DWM 缓存的旧帧把顶部「分屏管理」白色标题条重绘
    // 出来（样式里已经没有 WS_CAPTION，但系统仍会画）。lParam=-1 明确要求跳过
    // 这次非客户区重绘；焦点状态仍交给 winit 正常更新。
    if msg == WM_NCACTIVATE {
        lparam = LPARAM(-1);
    }
    // 非客户区一律不画：无边框圆角由 Slint 自绘，系统标题栏/边框都是多余残留。
    if msg == WM_NCPAINT {
        return LRESULT(0);
    }
    let orig = PICKER_ORIG_PROC.load(Ordering::Relaxed);
    if orig != 0 {
        let f: WNDPROC = unsafe { std::mem::transmute(orig) };
        return unsafe { CallWindowProcW(f, hwnd, msg, wparam, lparam) };
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 选择层逻辑高度：按当前页实际卡片数算行数（至少 1 行，空列表也不塌）。
/// 与 picker.slint 的 `height: (has-footer ? 110 : 62) + 262 * rows` 同步：
/// 底栏只在「状态文本非空」或「多页翻页」时存在，空闲时窗口少 48px。
fn picker_logical_height(p: &PickerWindow, st: &Rc<PickerState>) -> f32 {
    let total = st.targets.borrow().len();
    let base = st.page.get().min(page_count_of(total) - 1) * PICKER_PAGE_SIZE;
    let on_page = total.saturating_sub(base).min(PICKER_PAGE_SIZE);
    let rows = on_page.div_ceil(3).max(1);
    let h = PICKER_H_ONE_ROW + (rows - 1) as f32 * PICKER_H_PER_ROW;
    if !p.get_status().is_empty() || p.get_page_count() > 1 {
        h
    } else {
        h - PICKER_FOOTER_H
    }
}

/// "已摆过几个不同窗口"兜底收起的阈值。与旧版 FORMAL_ZONES 保持相同的节奏：
/// 候选 ≥3 个时摆满 3 个不同窗口自动收起；不足 3 个则全部摆完就收。
const FORMAL_PLACED: usize = 3;

/// 一个区域按钮对应的动作。区域号 = 它在 Vec 里的下标；
/// 每块屏连续三个：全屏、第一半（左/上）、第二半（右/下）。
#[derive(Clone, Debug)]
pub(crate) struct ZoneAction {
    /// 对应 `display::enumerate()` 里的 `Monitor::index`
    pub monitor: usize,
    pub slot: layout::Slot,
    /// 按钮与状态栏里显示的名字，如「主屏左屏」「副屏上半」
    pub label: String,
    pub primary: bool,
}

/// 选择层的运行时状态。
///
/// 卡片顺序与 `targets` 一一对应：Slint 那边只有标题和缩略图，
/// 真正的 HWND 留在这里，点按钮时按 index 取。
pub(crate) struct PickerState {
    /// 本会话枚举到的全部候选窗口（不再截断）。卡片下标 = `page * PICKER_PAGE_SIZE + 页内下标`。
    pub(crate) targets: RefCell<Vec<window::WinInfo>>,
    /// 当前页码（0 起）。翻页只换卡片模型，不改变这一份全量列表。
    pub(crate) page: Cell<usize>,
    /// 选择层窗口句柄。用原子量而不是 `Cell`：点外部关闭的轮询在独立线程里跑，
    /// 它每一拍都要读这个句柄做命中测试。
    pub(crate) hwnd: Arc<AtomicIsize>,
    pub(crate) open: Cell<bool>,
    /// 本次会话的区域定义（按屏顺序：每屏全屏、第一半、第二半）。
    /// 方向在唤起时按各屏 work 宽高算好：横屏左右、竖屏上下。
    pub(crate) zone_actions: RefCell<Vec<ZoneAction>>,
    /// 本次会话已经分配过的区域（下标与 `zone_actions` 一一对应）。
    ///
    /// 收起条件之一"区域齐套"依赖它，而不是"点了三次"——后者把同一个窗口
    /// 连摆两次也会算两格，用户明明还有窗口没安排就被收走了。
    pub(crate) zones: RefCell<Vec<bool>>,
    /// 本次会话摆过的窗口（按 HWND 去重）。候选不足三块时用它兜底收尾，
    /// 否则界面上根本凑不满三块，选择层永远关不掉。
    pub(crate) placed: RefCell<Vec<isize>>,
    /// 第几次唤起。延时收起靠它作废：收起后马上重开，上一轮的定时器
    /// 不能把新一轮收掉。
    pub(crate) session: Cell<u64>,
    /// 当前页的卡片模型。留着这份引用是为了「关掉一张卡」时能就地 `remove` 那一行，
    /// 其余卡片的缩略图不丢不重抓；翻页 / 重渲染时整体替换，收起时置空。
    cards: RefCell<Option<Rc<VecModel<PickerCard>>>>,
    /// 点外部关闭的轮询线程的存活开关。收起时置 false，线程下一拍自行退出。
    ///
    /// 为什么不用 Slint 的 `Timer`：实测（v0.4.3 同界面无轮询 = 0 CPU，v0.4.4
    /// 有轮询 = 40~58ms/秒）证明成本不在轮询本身 —— `GetAsyncKeyState` 是用户态
    /// 读共享内存，亚微秒级；贵的是 `Timer` 每拍唤醒事件循环并触发一整帧重绘
    /// （femtovg + 模糊背景约 1.5~2.3ms）。挪到独立线程后 UI 线程完全不被唤醒。
    watch_alive: RefCell<Arc<AtomicBool>>,
    /// 轮询会话代际号。上一轮的信号若迟到了（收起又重开之间），靠它作废。
    watch_gen: Cell<u64>,
    /// 是否正有一次按需提权在等用户确认 UAC。等的时候再点别的提权窗口不重复拉起副本。
    pub(crate) elevating: Cell<bool>,
    /// 本次选择层的 DPI 缩放系数（1.0 / 1.25 / 1.5…）。抓缩略图时按它把
    /// 卡片图区（逻辑 304×188）换算成物理像素，保证位图与显示 1:1、不被放大发虚。
    thumb_scale: Cell<f32>,
    /// 收起后的回调。常驻模式（[`PickerHost`]）用它摘掉窗口强引用，让 Slint/winit
    /// 连同原生窗口和渲染表面一起释放；自检入口不设，保持隐藏常驻。
    on_hide: RefCell<Option<Rc<dyn Fn()>>>,
    /// 「换壁纸」按钮的动作，由主程序注入（返回 `Ok` 表示已提交切换，`Err` 为展示给用户的
    /// 拒绝原因）。选择层本身不该知道调度器/配置，所以走回调注入；未注入时视为不可用。
    next_wallpaper: RefCell<Option<Rc<dyn Fn() -> Result<(), String>>>>,
    /// 上次点「换壁纸」的时刻，用于 300ms 连点节流（防止一次误触连切多张）。
    next_click_last: Cell<Option<Instant>>,
}

impl PickerState {
    pub(crate) fn new() -> Self {
        Self {
            targets: RefCell::new(Vec::new()),
            page: Cell::new(0),
            hwnd: Arc::new(AtomicIsize::new(0)),
            open: Cell::new(false),
            zone_actions: RefCell::new(Vec::new()),
            zones: RefCell::new(Vec::new()),
            placed: RefCell::new(Vec::new()),
            session: Cell::new(0),
            cards: RefCell::new(None),
            watch_alive: RefCell::new(Arc::new(AtomicBool::new(false))),
            watch_gen: Cell::new(0),
            elevating: Cell::new(false),
            thumb_scale: Cell::new(1.0),
            on_hide: RefCell::new(None),
            next_wallpaper: RefCell::new(None),
            next_click_last: Cell::new(None),
        }
    }

    /// 注入「换壁纸」的具体动作（返回 `Ok` 表示已提交切换，`Err` 为展示原因）。
    pub(crate) fn set_next_wallpaper(&self, cb: Rc<dyn Fn() -> Result<(), String>>) {
        *self.next_wallpaper.borrow_mut() = Some(cb);
    }

    /// 安装本次会话的区域定义（唤起 / 自检各调一次）。必须先于 `reset`。
    pub(crate) fn set_zone_actions(&self, actions: Vec<ZoneAction>) {
        *self.zone_actions.borrow_mut() = actions;
    }

    /// 清空本轮进度。唤起、收起、自检各走一遍。
    pub(crate) fn reset(&self) {
        let n = self.zone_actions.borrow().len();
        *self.zones.borrow_mut() = vec![false; n];
        self.placed.borrow_mut().clear();
    }

    /// 本轮是否该收起了。三条判据任一成立即可：
    /// 1. 主屏两半（按该屏方向切）都分配过，且其它每块屏都至少分配过一个区；
    /// 2. 已经摆过 3 个不同窗口（点卡片本体走主屏全屏时也能攒够）；
    /// 3. 候选窗口不足 3 个时，全部摆过一遍就收。
    pub(crate) fn picker_done(&self) -> bool {
        let total = self.targets.borrow().len();
        let placed = self.placed.borrow().len();
        if total > 0 && placed >= total.min(FORMAL_PLACED) {
            return true;
        }
        // 区域齐套：按屏分组判断（每屏固定占连续 3 个动作）
        let actions = self.zone_actions.borrow();
        let zones = self.zones.borrow();
        if actions.is_empty() || zones.len() != actions.len() {
            return false;
        }
        let mut ok = true;
        let mut has_primary = false;
        for (base, act) in actions.iter().enumerate().step_by(3) {
            let half_a = zones.get(base + 1).copied().unwrap_or(false);
            let half_b = zones.get(base + 2).copied().unwrap_or(false);
            if act.primary {
                has_primary = true;
                if !(half_a && half_b) {
                    ok = false;
                }
            } else {
                let any = (base..base + 3).any(|i| zones.get(i).copied().unwrap_or(false));
                if !any {
                    ok = false;
                }
            }
        }
        ok && has_primary
    }

    /// 已分配过的区域数（状态栏/自检用）
    pub(crate) fn zones_done(&self) -> usize {
        self.zones.borrow().iter().filter(|v| **v).count()
    }

    /// 主屏全屏在本轮区域表里的下标（点卡片本体的默认动作）。
    pub(crate) fn default_zone(&self) -> i32 {
        self.zone_actions
            .borrow()
            .iter()
            .position(|a| a.primary && a.slot == layout::Slot::Full)
            .unwrap_or(0) as i32
    }
}

/// 按当前显示器枚举生成区域表：每屏三块 = 全屏 + 两半。
/// 横屏两半是左/右，竖屏两半是上/下；主屏与所有副屏都生成。
pub(crate) fn build_zone_actions() -> Vec<ZoneAction> {
    let mons = display::enumerate();
    let sec_total = mons.iter().filter(|m| !m.primary).count();
    let mut sec_seen = 0usize;
    let mut out = Vec::with_capacity(mons.len() * 3);
    for m in &mons {
        let name = if m.primary {
            "主屏".to_string()
        } else {
            sec_seen += 1;
            if sec_total <= 1 {
                "副屏".to_string()
            } else {
                format!("副屏{sec_seen}")
            }
        };
        let (half_a, label_a, half_b, label_b): (layout::Slot, &str, layout::Slot, &str) =
            if m.landscape() {
                (layout::Slot::Left, "左屏", layout::Slot::Right, "右屏")
            } else {
                (layout::Slot::Top, "上半", layout::Slot::Bottom, "下半")
            };
        out.push(ZoneAction {
            monitor: m.index,
            slot: layout::Slot::Full,
            label: format!("{name}全屏"),
            primary: m.primary,
        });
        out.push(ZoneAction {
            monitor: m.index,
            slot: half_a,
            label: format!("{name}{label_a}"),
            primary: m.primary,
        });
        out.push(ZoneAction {
            monitor: m.index,
            slot: half_b,
            label: format!("{name}{label_b}"),
            primary: m.primary,
        });
    }
    out
}

/// 把区域表按"每屏一行"打包给 Slint。
pub(crate) fn zone_rows_of(actions: &[ZoneAction]) -> Vec<ZoneRow> {
    actions
        .chunks(3)
        .enumerate()
        .filter(|(_, ch)| ch.len() == 3)
        .map(|(i, ch)| ZoneRow {
            l0: ch[0].label.clone().into(),
            l1: ch[1].label.clone().into(),
            l2: ch[2].label.clone().into(),
            base: (i * 3) as i32,
        })
        .collect()
}

/// 后台抓一张缩略图的任务（只装 Send 数据：句柄以 isize 传递）。
#[derive(Clone, Copy)]
struct ThumbJob {
    /// 发起时的会话号：收起再重开后会变，回传结果按它作废。
    session: u64,
    /// 发起时的页码：翻页后旧结果作废。
    page: usize,
    hwnd: isize,
    scale: f32,
}

/// 抓图线程池的投递端，首次唤起选择层时才启动（两条线程，平时阻塞等活、零唤醒）。
static THUMB_TX: OnceLock<mpsc::Sender<ThumbJob>> = OnceLock::new();

/// 为什么把抓图挪到后台线程：`PrintWindow` 是同步跨进程调用，目标窗口卡死或响应慢时，
/// 会把整个 UI 线程钉在里面 —— 这时「点外面收起」的回调虽然已经投递到事件循环，
/// 却排不上队执行（实测遇到无响应窗口时，点任务栏后要等它退出才关得掉，可拖住 7 秒
/// 甚至无限期），表现就是点了外面/任务栏关不掉。抓图慢只该让某张卡晚点出图，
/// 不该冻住整个界面。两条线程分担：一张卡住时另一条还能继续补其它缩略图。
fn thumb_sender() -> &'static mpsc::Sender<ThumbJob> {
    THUMB_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ThumbJob>();
        let rx = Arc::new(std::sync::Mutex::new(rx));
        for n in 0..2 {
            let rx = rx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("thumb-worker-{n}"))
                .spawn(move || loop {
                    // 只在取任务时持锁；抓图（可能卡住）必须在锁外
                    let job = {
                        let Ok(g) = rx.lock() else { return };
                        match g.recv() {
                            Ok(j) => j,
                            Err(_) => return,
                        }
                    };
                    let thumb = unsafe {
                        let hwnd = HWND(job.hwnd as *mut core::ffi::c_void);
                        // 已经无响应的窗口直接跳过：抓也抓不到，还可能把线程一直卡住
                        if IsHungAppWindow(hwnd).as_bool() {
                            None
                        } else {
                            picker::snapshot(hwnd, job.scale)
                        }
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        THUMB_DONE.with(|f| {
                            if let Some(cb) = f.borrow().as_ref() {
                                let cb = cb.clone();
                                cb(job, thumb);
                            }
                        });
                    });
                });
        }
        tx
    })
}

thread_local! {
    /// 抓图线程把结果投递回 UI 线程后，在这里执行真正的卡片更新。
    /// 参数：(任务, 缩略图)。任务自带会话号/页码/句柄，过期结果由回调自行丢弃。
    static THUMB_DONE: RefCell<
        Option<Rc<dyn Fn(ThumbJob, Option<SharedPixelBuffer<Rgba8Pixel>>)>>,
    > = const { RefCell::new(None) };
    /// 热键线程不能直接碰 Slint 组件（不是 Send），所以回调里只做一件事：
    /// 投递一个**空闭包**到事件循环，真正的工作在这里注册的回调上执行。
    static PICKER_FIRE: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// 轮询线程判到"点在选择层外面"时，在 UI 线程执行这里注册的动作。
    ///
    /// 参数是发起这次判定的会话代际号：信号从线程投递到事件循环之间，用户可能
    /// 已经收起又重开了一轮。代际号对不上就丢弃，免得上一轮的迟到信号把新一轮
    /// 刚打开的界面关掉。
    static OUTSIDE_HIT: RefCell<Option<Rc<dyn Fn(u64)>>> = const { RefCell::new(None) };
    /// 按需提权副本在后台线程跑完后，把结果投递回 UI 线程执行这里注册的回调。
    /// 参数：(会话代际号, 卡片下标, 区域号, 副本结果)。和上面同理：线程里只传 Send 的
    /// 原始数据，Slint 组件与 Rc 状态只活在 UI 线程的闭包中。
    static ELEV_DONE: RefCell<Option<Rc<dyn Fn(u64, usize, i32, elevate::Outcome)>>> =
        const { RefCell::new(None) };
    /// 「关闭」动作的按需提权副本在后台线程跑完后，把结果投递回 UI 线程执行这里注册的回调。
    /// 参数：(会话代际号, 卡片全量下标, 副本结果)。与 ELEV_DONE 分开是因为收尾逻辑不同：
    /// 摆放要记账/判自动收起，关闭要发请求并复核窗口是否真的没了。
    static CLOSE_DONE: RefCell<Option<Rc<dyn Fn(u64, usize, elevate::Outcome)>>> =
        const { RefCell::new(None) };
    /// 「结束进程」的按需提权副本跑完后的投递回调。参数：(会话代际号, 卡片全量下标, 副本结果)。
    static KILL_DONE: RefCell<Option<Rc<dyn Fn(u64, usize, elevate::Outcome)>>> =
        const { RefCell::new(None) };
}

/// 点击轮询间隔（毫秒）。
///
/// 轮询本身只是一次 `GetAsyncKeyState`（用户态读共享内存，亚微秒级），所以间隔
/// 只关系到两件事：感知延迟、以及每秒把 CPU 从低功耗状态唤醒多少次。15ms 下
/// 按下到收起几乎无感，又没有快到每秒上千次空转。
const OUTSIDE_POLL_MS: u64 = 15;

/// 左键或右键此刻是否处于按下状态。
///
/// 用 `GetAsyncKeyState` 而不是 `WH_MOUSE_LL` 全局钩子：钩子要在安装线程跑消息泵、
/// 每次鼠标移动都会回调进来，杀软敏感；这里只需要"按下那一刻光标在哪"，轮询足够。
fn any_button_down(ignore_vk: Option<u32>) -> bool {
    // 高字节位 = 此刻按着；低字节位 = 自上次调用以来按下过（锁存，调用即清）。
    // 只查高字节位会漏掉两次轮询之间的短点击：极快的一下（鼠标微动/触摸板轻点，
    // 可能只有 3~8ms）可能整段落在 15ms 轮询间隔里，任务栏那一下就被吞掉、
    // 界面关不掉。带锁存后只要中间按下过，这一拍必定看到，点得再快也关得掉。
    // 左右键之外中键/侧键也算「点外面」；按住不放时高字节位持续为真，
    // 下降沿判定由调用方负责，不会反复触发。
    // `ignore_vk` 是当前生效的鼠标热键：按它由热键自己切换开关，不能同时被
    // 当成「点了外面」先收起、再被热键回调重新打开。
    unsafe {
        [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
            .iter()
            .any(|vk| {
                Some(vk.0 as u32) != ignore_vk
                    && (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8001) != 0
            })
    }
}

/// 光标此刻是否落在选择层窗口内。
///
/// 句柄还没落定（Slint 在 `show()` 之后的下一个事件循环才建原生窗口）或句柄已失效时
/// 一律按「不在里面」处理：那时屏幕上根本还没有可点的选择层，此刻的点击只可能落在外部，
/// 应该把刚打开的界面收掉。以前这里返回 `true`，快速重开时窗口刚映射那几十毫秒内
/// 点任务栏会被当成「点在界面内」吞掉，表现为点任务栏关不掉。
fn cursor_inside_picker(raw: isize) -> bool {
    if raw == 0 {
        return false;
    }
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return true;
        }
        let mut r = RECT::default();
        if GetWindowRect(HWND(raw as *mut core::ffi::c_void), &mut r).is_err() {
            return false;
        }
        pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
    }
}

/// 把 `PickerState::hwnd` 对齐到当前 Slint 窗口实例的真实 HWND。
///
/// 必须每次向 Slint 的 Window 要句柄：常驻宿主在收起时会销毁旧窗口、下次唤起重建，
/// 快速重开时 `show()` 后原生窗口还没建出来，句柄会晚一两拍才出现；同时按标题
/// `FindWindow` 又可能撞上正在销毁的旧窗口。这里只在 Slint 给出的句柄非空时更新，
/// 不退回按标题查找（那正是旧窗口错位的来源）。返回当前可用的句柄（0 表示还没有）。
fn sync_picker_hwnd(p: &PickerWindow, st: &Rc<PickerState>) -> isize {
    let Some(h) = window::slint_window_hwnd(&p.window()) else {
        return st.hwnd.load(Ordering::Relaxed);
    };
    let raw = h.0 as isize;
    if st.hwnd.load(Ordering::Relaxed) != raw {
        st.hwnd.store(raw, Ordering::Relaxed);
    }
    raw
}

/// 开始监听"点击选择层外面"。
///
/// **为什么不用 `WM_ACTIVATE` 失活通知**：实测选择层的 `SetForegroundWindow` 常被系统
/// 拒绝（本进程不是前台时不获授权），窗口压根拿不到激活状态，失活通知也就永远不来；
/// 更糟的是用户点它内部时反而会先来一次"激活→立即失活"，把界面误关掉。
/// 轮询按键 + 命中测试不依赖焦点，行为稳定。
///
/// **为什么用独立线程而不是 `slint::Timer`**：定时器每拍都会唤醒 UI 事件循环并
/// 触发一整帧重绘，实测 1.5~2.3ms/次、20 次/秒约等于 4~6% 单核。轮询这件事跟
/// 界面状态毫无关系，没必要占着 UI 线程 —— 挪出去之后 UI 只在真正要收起时醒一次。
///
/// **下降沿判点击**：只在"上一拍没按、这一拍按下"时判定，按住拖拽不会反复触发。
/// 开跑前把上一拍设成当前状态，避免"从托盘点起来时手指还按着"被当成一次外部点击。
fn start_outside_watch(st: &Rc<PickerState>) {
    // 上一轮的线程可能还在（收起后 15ms 内又唤起）。先让它看到存活位为假自行退出。
    st.watch_alive.borrow().store(false, Ordering::Relaxed);

    let epoch = st.watch_gen.get() + 1;
    st.watch_gen.set(epoch);
    let alive = Arc::new(AtomicBool::new(true));
    st.watch_alive.replace(alive.clone());

    let hwnd = st.hwnd.clone();
    // 当前生效的鼠标热键按键要跳过，否则按它时会被当成外部点击而不是热键切换。
    let ignore_vk = crate::hotkey::mouse_trigger_vk();
    // 在 spawn 之前读：代表"唤起这一刻"的按键状态。放到线程里读也行，但那样会
    // 漏掉 spawn 到首次执行之间松开的那一次（概率极低，这里取更保守的口径）
    let mut down_prev = any_button_down(ignore_vk);

    let spawned = std::thread::Builder::new()
        .name("outside-watch".into())
        .spawn(move || {
            while alive.load(Ordering::Relaxed) {
                let down = any_button_down(ignore_vk);
                if down && !down_prev {
                    let raw = hwnd.load(Ordering::Relaxed);
                    if !cursor_inside_picker(raw) {
                        // 投递到 UI 线程收起。这里不能直接 picker_hide：
                        // Slint 组件不是 Send，而且要在 UI 线程上动窗口
                        let _ = slint::invoke_from_event_loop(move || {
                            OUTSIDE_HIT.with(|f| {
                                if let Some(cb) = f.borrow().as_ref() {
                                    let cb = cb.clone();
                                    cb(epoch);
                                }
                            });
                        });
                        // 一次点击只投一次：不退出的话按住不放会连投上百个闭包
                        alive.store(false, Ordering::Relaxed);
                        break;
                    }
                }
                down_prev = down;
                std::thread::sleep(Duration::from_millis(OUTSIDE_POLL_MS));
            }
        });

    if spawned.is_err() {
        // 极端情况（句柄耗尽）起不了线程：退化成不响应外部点击，
        // Esc / 热键 / 关闭按钮仍然能收起，功能不至于完全不可用
    }
}

/// 供热键线程调用：把"开/关选择层"这件事挪到 UI 线程执行。
pub(crate) fn fire_from_other_thread() {
    let _ = slint::invoke_from_event_loop(|| {
        PICKER_FIRE.with(|f| {
            if let Some(cb) = f.borrow().as_ref() {
                cb();
            }
        });
    });
}

/// 注册"热键按下后做什么"。放在函数里而不是直接暴露 thread_local，
/// 是为了让调用方不必知道 `PICKER_FIRE` 的存在。
pub(crate) fn set_fire_callback(cb: Rc<dyn Fn()>) {
    PICKER_FIRE.with(|f| *f.borrow_mut() = Some(cb));
}

pub(crate) fn wire_picker(p: &PickerWindow, st: Rc<PickerState>) {
    // 尽早记下真实 HWND 并摘掉系统标题栏样式。Slint 的窗口按需创建：刚 new 出来时
    // 还没有原生 HWND（要等到 show 之后的下一次事件循环），这时留空，由 picker_open
    // 的快速重试在句柄出现的第一拍补上。不要按标题找：重建期间会撞上尚未销毁的旧窗口。
    if sync_picker_hwnd(p, &st) != 0 {
        if let Some(h) = window::slint_window_hwnd(&p.window()) {
            strip_picker_frame(h);
        }
    }
    // 关窗只隐藏不销毁：下次唤起省掉重建窗口的开销
    p.window()
        .on_close_requested(|| slint::CloseRequestResponse::HideWindow);

    {
        // 底栏（状态文本 / 多页翻页）出现或消失 → 窗口高度改变，原地向下伸缩保持顶部不动
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_footer_changed(move || {
            if let Some(g) = p_w.upgrade() {
                refit_picker_height(&g, &st_c);
            }
        });
    }
    {
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_place(move |index, zone| {
            if let Some(g) = p_w.upgrade() {
                picker_place(&g, &st_c, index.max(0) as usize, zone);
            }
        });
    }
    {
        // 点卡片本体 = 默认动作，当前主屏全屏（区域表里主屏全屏那一项）。
        // 与"点区域按钮"走同一个 picker_place，进度统计和收起条件只有一套逻辑。
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_pick_default(move |index| {
            if let Some(g) = p_w.upgrade() {
                let zone = st_c.default_zone();
                picker_place(&g, &st_c, index.max(0) as usize, zone);
            }
        });
    }
    {
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_cancel(move || {
            if let Some(g) = p_w.upgrade() {
                picker_hide(&g, &st_c);
            }
        });
    }
    {
        // 卡片右上角 ×：关闭这张卡对应的窗口。与 place 一样传进来的是页内下标，
        // 在 picker_close 入口换算成全量下标。
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_close_card(move |index| {
            if !st_c.open.get() {
                return;
            }
            if let Some(g) = p_w.upgrade() {
                picker_close(&g, &st_c, index.max(0) as usize);
            }
        });
    }
    {
        // 翻页：只换当前页的卡片切片并重抓缩略图，全量 targets 与已分配进度不动。
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_page_step(move |delta| {
            if !st_c.open.get() {
                return;
            }
            let Some(g) = p_w.upgrade() else { return };
            let pages = page_count_of(st_c.targets.borrow().len()) as i64;
            let cur = st_c.page.get() as i64;
            let want = (cur + delta as i64).clamp(0, pages - 1);
            if want == cur {
                return;
            }
            st_c.page.set(want as usize);
            render_page(&g, &st_c);
            // 最后一页可能只有一行卡片：窗口高度跟着行数变，翻页后重新居中
            fit_picker_to_monitor(&g, &st_c);
        });
    }
    {
        // 「换壁纸」按钮：切换下一张壁纸，选择层保持打开
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_next_wallpaper(move || {
            if !st_c.open.get() {
                return;
            }
            if let Some(g) = p_w.upgrade() {
                picker_next_wallpaper(&g, &st_c);
            }
        });
    }
    {
        // 后台抓图线程回填缩略图：收起/翻页后的迟到结果由 apply_thumb_result 按
        // open / session / page 与句柄核对后丢弃，这里不需要再持有窗口组件
        let st_c = st.clone();
        THUMB_DONE.with(|f| {
            *f.borrow_mut() = Some(Rc::new(
                move |job: ThumbJob, thumb: Option<SharedPixelBuffer<Rgba8Pixel>>| {
                    apply_thumb_result(&st_c, job, thumb);
                },
            ));
        });
    }
    {
        // 轮询线程投递过来的"点在外面"。代际号对不上说明是上一轮的迟到信号：
        // 用户收起后又重开了一轮，这个信号不能把新一轮的界面关掉。
        let p_w = p.as_weak();
        let st_c = st.clone();
        OUTSIDE_HIT.with(|f| {
            *f.borrow_mut() = Some(Rc::new(move |epoch: u64| {
                if epoch != st_c.watch_gen.get() {
                    return;
                }
                if let Some(g) = p_w.upgrade() {
                    picker_hide(&g, &st_c);
                }
            }));
        });
    }
    {
        // 按需提权副本完成（或取消/失败）的回调，同样通过 thread_local 回到 UI 线程
        let p_w = p.as_weak();
        let st_c = st.clone();
        ELEV_DONE.with(|f| {
            *f.borrow_mut() = Some(Rc::new(
                move |sess: u64, idx: usize, zone: i32, res: elevate::Outcome| {
                    // 上一轮的迟到结果：不作数（新一轮的 elevating 标志不能被它清掉）
                    if st_c.session.get() != sess {
                        return;
                    }
                    st_c.elevating.set(false);
                    if !st_c.open.get() {
                        return;
                    }
                    let Some(g) = p_w.upgrade() else { return };
                    finish_elevated(&g, &st_c, idx, zone, res);
                },
            ));
        });
    }
    {
        // 关闭动作的按需提权结果，同样经 thread_local 回到 UI 线程
        let p_w = p.as_weak();
        let st_c = st.clone();
        CLOSE_DONE.with(|f| {
            *f.borrow_mut() = Some(Rc::new(move |sess: u64, idx: usize, res: elevate::Outcome| {
                // 上一轮的迟到结果不作数（新一轮的 elevating 标志不能被它清掉）
                if st_c.session.get() != sess {
                    return;
                }
                st_c.elevating.set(false);
                if !st_c.open.get() {
                    return;
                }
                let Some(g) = p_w.upgrade() else { return };
                finish_close_elevated(&g, &st_c, idx, res);
            }));
        });
    }
    {
        // 卡片悬停出现的电源按钮 / 右键卡片：请求打开结束进程的二次确认层
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_ask_kill(move |index| {
            if !st_c.open.get() {
                return;
            }
            if let Some(g) = p_w.upgrade() {
                picker_ask_kill(&g, &st_c, index.max(0) as usize);
            }
        });
    }
    {
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_kill_cancel(move || {
            if !st_c.open.get() {
                return;
            }
            if let Some(g) = p_w.upgrade() {
                picker_kill_cancel(&g);
            }
        });
    }
    {
        let p_w = p.as_weak();
        let st_c = st.clone();
        p.on_kill_confirm(move |index| {
            if !st_c.open.get() {
                return;
            }
            if let Some(g) = p_w.upgrade() {
                picker_kill_confirm(&g, &st_c, index.max(0) as usize);
            }
        });
    }
    {
        // 结束进程的按需提权结果，同样经 thread_local 回到 UI 线程
        let p_w = p.as_weak();
        let st_c = st.clone();
        KILL_DONE.with(|f| {
            *f.borrow_mut() = Some(Rc::new(move |sess: u64, idx: usize, res: elevate::Outcome| {
                if st_c.session.get() != sess {
                    return;
                }
                st_c.elevating.set(false);
                if !st_c.open.get() {
                    return;
                }
                let Some(g) = p_w.upgrade() else { return };
                finish_kill_elevated(&g, &st_c, idx, res);
            }));
        });
    }
}

/// 唤起 / 收起。热键按一次开，再按一次关。
pub(crate) fn picker_toggle(p: &PickerWindow, st: &Rc<PickerState>) {
    if st.open.get() {
        picker_hide(p, st);
        return;
    }
    picker_open(p, st);
}

/// 总页数。空列表也按 1 页算，界面显示「1 / 1」比「1 / 0」自然。
fn page_count_of(total: usize) -> usize {
    total.div_ceil(PICKER_PAGE_SIZE).max(1)
}

/// 把当前页的卡片骨架交给 Slint，并重启分帧抓图。
///
/// `targets` 始终是全量列表，Slint 只拿到 `page * PICKER_PAGE_SIZE` 起到本页末尾
/// 的切片；卡片上的回调传回的是**页内下标**，在 [`picker_place`] 入口再换算成全量下标。
fn render_page(p: &PickerWindow, st: &Rc<PickerState>) {
    let total = st.targets.borrow().len();
    let pages = page_count_of(total);
    let page = st.page.get().min(pages - 1);
    st.page.set(page);
    let base = page * PICKER_PAGE_SIZE;
    let end = (base + PICKER_PAGE_SIZE).min(total);
    let rows: Vec<PickerCard> = {
        let targets = st.targets.borrow();
        // 每个 pid 在本次会话里一共有几张卡：确认层据此提示「同进程还有 N 个窗口」。
        // 按全量列表统计（不只当前页），结束进程会把整个应用的卡片一起移除。
        let mut pid_counts = std::collections::HashMap::<u32, usize>::new();
        for t in targets.iter() {
            *pid_counts.entry(t.pid).or_insert(0) += 1;
        }
        targets[base..end]
            .iter()
            .map(|info| {
                let siblings = pid_counts.get(&info.pid).copied().unwrap_or(1).saturating_sub(1);
                make_row(info, None, true, siblings as i32)
            })
            .collect()
    };

    let model = Rc::new(VecModel::from(rows));
    p.set_cards(model.clone().into());
    *st.cards.borrow_mut() = Some(model);
    p.set_selected(0);
    p.set_confirm_index(-1);
    p.set_page(page as i32);
    p.set_page_count(pages as i32);
    p.set_total_windows(total as i32);
    if end > base {
        start_thumb_fill(p, st);
    }
}

pub(crate) fn picker_open(p: &PickerWindow, st: &Rc<PickerState>) {
    // 先枚举（毫秒级）把骨架画出来，再逐帧补缩略图。
    //
    // v0.4.1 及以前是先 `collect`（六次同步 PrintWindow）再 `show`，热键按下去
    // 要 100~300ms 才见界面 —— 注释里写着"先显示，缩略图随后填"，代码是反的。
    // 现在首帧只剩枚举成本，缩略图由后台抓图线程随后补齐。
    //
    // 枚举**不截断**：超过一页（6 张）的窗口通过翻页查看，不再丢弃。
    let targets = picker::list_targets(usize::MAX);
    let total = targets.len();

    // 区域按钮按当前显示器方向现场生成：横屏左/右、竖屏上/下，主屏副屏都有
    let actions = build_zone_actions();
    let rows_slint = zone_rows_of(&actions);
    st.set_zone_actions(actions);

    *st.targets.borrow_mut() = targets;
    st.page.set(0);
    st.reset();
    st.elevating.set(false);
    p.set_confirm_index(-1);
    p.set_next_flash(false);
    st.next_click_last.set(None);
    st.session.set(st.session.get() + 1);

    p.set_zone_rows(ModelRc::new(VecModel::from(rows_slint)));
    // 渲染第 1 页（同时设置 page / page_count / total_windows 并启动缩略图填充）
    render_page(p, st);
    // 每次唤起都从第一张开始：上次收起时停在第几张属于"上一次的心事"，
    // 保留它只会让键盘 1/2/3 打到一个用户没预期的窗口上
    p.set_hotkey_label(p_hotkey_label().into());
    if total == 0 {
        p.set_status("没有可摆放的窗口：先把目标程序打开，再按热键".into());
        p.set_status_error(true);
    } else {
        // 空闲时不写说明文案（操作规则统一收在窗口数胶囊展开的操作提示里），底栏整行不出现；
        // 出错/授权/已摆放等运行反馈仍会通过 set_status 临时把底栏顶出来。
        p.set_status("".into());
        p.set_status_error(false);
    }

    // 先把隐藏窗口挪到目标位置并剥掉帧样式：Slint 的 show() 会先预渲染首帧再映射窗口，
    // 等 show 之后再 SetWindowPos 会让窗口先在默认级联位置闪一帧（实测十几毫秒）。
    let raw = sync_picker_hwnd(p, st);
    if raw != 0 {
        strip_picker_frame(windows::Win32::Foundation::HWND(
            raw as *mut core::ffi::c_void,
        ));
    }
    if let Ok(mon) = display::pick("cursor").or_else(|_| display::pick("primary")) {
        let (x, y) = picker_origin(p, st, &mon);
        p.window().set_position(slint::PhysicalPosition::new(x, y));
    }
    let _ = p.show();
    st.open.set(true);
    fit_picker_to_monitor(p, st);
    // 句柄已存在（窗口预先建好了）就直接置前；句柄晚一拍才出现的快路径由
    // fit_picker_to_monitor 的重试在拿到句柄后补置前，不走按标题 FindWindow +
    // ShowWindow(SW_SHOWNORMAL) 那条路（会把被系统压小的窗口还原成错误尺寸）。
    let raw = st.hwnd.load(Ordering::Relaxed);
    if raw != 0 {
        winutil::bring_hwnd_to_front(windows::Win32::Foundation::HWND(
            raw as *mut core::ffi::c_void,
        ));
    }
    // 打开即开始监听"点外面关闭"。放在置前之后：句柄由 fit_picker_to_monitor 落定，
    // 早于它开监听会让命中测试拿到 0 号句柄（那一路按"在里面"处理，等于不生效）。
    start_outside_watch(st);
}

/// 把当前页缺缩略图的卡片投递给后台抓图线程，结果由 [`THUMB_DONE`] 异步回填。
///
/// 以前是在 UI 线程里开 16ms 节拍器每拍同步抓两张（`PrintWindow`），目标窗口一卡，
/// 整个界面连同「点外面收起」一起被冻住；现在 UI 线程只投任务，不再被任何抓图拖住。
/// 最小化窗口没有画面，直接落成「已最小化」，不占后台线程。
fn start_thumb_fill(_p: &PickerWindow, st: &Rc<PickerState>) {
    let sess = st.session.get();
    let page = st.page.get();
    let base = page * PICKER_PAGE_SIZE;
    let scale = st.thumb_scale.get();
    let Some(cards) = st.cards.borrow().clone() else {
        return;
    };
    let tx = thumb_sender();
    let count = cards.row_count().min(PICKER_PAGE_SIZE);
    for i in 0..count {
        // 已有图或已有提示（无预览/需管理员/已最小化…）的不重复抓
        let attempted = cards
            .row_data(i)
            .map(|c| c.has_thumb || !c.note.is_empty())
            .unwrap_or(true);
        if attempted {
            continue;
        }
        let info = {
            let targets = st.targets.borrow();
            match targets.get(base + i) {
                Some(t) => t.clone(),
                None => continue,
            }
        };
        if info.iconic {
            let siblings = cards.row_data(i).map(|c| c.siblings).unwrap_or(0);
            cards.set_row_data(i, make_row(&info, None, false, siblings));
            continue;
        }
        let _ = tx.send(ThumbJob {
            session: sess,
            page,
            hwnd: info.hwnd.0 as isize,
            scale,
        });
    }
}

/// 抓图结果回到 UI 线程：按会话/页码/句柄核对后写进对应卡片。
///
/// 抓图期间可能翻过页、收起重开、或（从卡片 × 关了别的窗口导致行挪位，
/// 所以用句柄在当前页里重新定位，下标对不上就丢弃；已有结果的卡不覆盖。
fn apply_thumb_result(
    st: &Rc<PickerState>,
    job: ThumbJob,
    thumb: Option<SharedPixelBuffer<Rgba8Pixel>>,
) {
    if !st.open.get() || st.session.get() != job.session || st.page.get() != job.page {
        return;
    }
    let base = job.page * PICKER_PAGE_SIZE;
    let (i, info) = {
        let targets = st.targets.borrow();
        let end = (base + PICKER_PAGE_SIZE).min(targets.len());
        if base >= end {
            return;
        }
        match targets[base..end]
            .iter()
            .position(|t| t.hwnd.0 as isize == job.hwnd)
        {
            Some(i) => (i, targets[base + i].clone()),
            None => return,
        }
    };
    let Some(cards) = st.cards.borrow().clone() else {
        return;
    };
    if i >= cards.row_count() {
        return;
    }
    // 已有结果（抓图/提示）就不覆盖，防止重复投递或关闭卡片后的迟到结果把
    // 已回填好的行改回占位
    let attempted = cards
        .row_data(i)
        .map(|c| c.has_thumb || !c.note.is_empty())
        .unwrap_or(true);
    if attempted {
        return;
    }
    let siblings = cards.row_data(i).map(|c| c.siblings).unwrap_or(0);
    cards.set_row_data(i, make_row(&info, thumb, false, siblings));
}

pub(crate) fn picker_hide(p: &PickerWindow, st: &Rc<PickerState>) {
    if !st.open.get() {
        return;
    }
    st.open.set(false);
    st.elevating.set(false);
    p.set_confirm_index(-1);
    // 轮询线程不 join：它在 UI 线程上等，要白卡满一个 15ms 周期才回来。
    // 存活位置假之后线程下一拍自己退出，那条线程此时最多再跑一次 sleep。
    st.watch_alive.borrow().store(false, Ordering::Relaxed);
    let _ = p.hide();
    // 缩略图按 DPI 贴图区生成（约 0.23~0.51 MB 一张），收起后立刻还回去
    p.set_cards(ModelRc::new(VecModel::from(Vec::<PickerCard>::new())));
    *st.cards.borrow_mut() = None;
    st.targets.borrow_mut().clear();
    st.page.set(0);
    st.zone_actions.borrow_mut().clear();
    st.reset();
    // 句柄属于这一次的窗口实例；宿主释放窗口后下次唤起是新窗口新句柄
    st.hwnd.store(0, Ordering::Relaxed);
    // 通知宿主摘掉强引用：最后一个 PickerWindow 释放时，Slint/winit 会销毁原生窗口，
    // 连 softbuffer 表面和软件渲染器的局部渲染缓存一起还给系统（实测约 7 MB）。
    let hook = st.on_hide.borrow().clone();
    if let Some(f) = hook {
        f();
    }
}

/// 点「换壁纸」：切换下一张壁纸，选择层保持打开。
///
/// 确认层打开或正在等 UAC 授权时不响应（与其它操作按钮同一套屏蔽口径）；
/// 300ms 节流防止手抖连点一次切过多张。成功时按钮短暂高亮「已换」约 0.8 秒，
/// 失败（壁纸总开关关闭/未选文件夹）把原因写进状态栏。
fn picker_next_wallpaper(p: &PickerWindow, st: &Rc<PickerState>) {
    if st.elevating.get() || p.get_confirm_index() >= 0 {
        return;
    }
    let now = Instant::now();
    if let Some(last) = st.next_click_last.get() {
        if now.duration_since(last) < Duration::from_millis(300) {
            return;
        }
    }
    st.next_click_last.set(Some(now));

    let res = match st.next_wallpaper.borrow().as_ref() {
        Some(cb) => cb(),
        None => Err("壁纸切换暂不可用".to_string()),
    };
    match res {
        Ok(()) => {
            p.set_next_flash(true);
            let p_w = p.as_weak();
            let st_c = st.clone();
            let sess = st.session.get();
            slint::Timer::single_shot(Duration::from_millis(800), move || {
                if st_c.session.get() != sess {
                    return;
                }
                if let Some(g) = p_w.upgrade() {
                    g.set_next_flash(false);
                }
            });
        }
        Err(msg) => {
            p.set_next_flash(false);
            p.set_status_error(true);
            p.set_status(msg.into());
        }
    }
}

/// 常驻模式的选择层宿主：唤起时才创建窗口，收起后整块释放。
///
/// 为什么不再"启动时建好、收起只 hide"：v0.5.7 实测常驻进程启动 5.7 MB、唤出选择层
/// 14.6 MB、收起后仍停在 14.6 MB 不回落。业务缓存（缩略图、cards model）在
/// [`picker_hide`] 里已经清空，占着不放的是 Slint winit 软件渲染器的 softbuffer 表面
/// （1032×634@125% ≈ 4 MB）和局部渲染缓存（≈ 4 MB）—— 窗口只隐藏不销毁，它们就一直在。
/// 改成收起即释放后，静止回落到约 7 MB；代价是下次唤起现建窗口（几十毫秒），
/// 换来常驻内存稳定减半。
pub(crate) struct PickerHost {
    state: Rc<PickerState>,
    window: RefCell<Option<Rc<PickerWindow>>>,
}

impl PickerHost {
    pub(crate) fn new() -> Rc<Self> {
        let state = Rc::new(PickerState::new());
        let host = Rc::new(Self {
            state: state.clone(),
            window: RefCell::new(None),
        });
        let weak = Rc::downgrade(&host);
        *state.on_hide.borrow_mut() = Some(Rc::new(move || {
            if let Some(h) = weak.upgrade() {
                // 先摘掉宿主这份强引用；旧窗口的最后一个强引用在触发收起的事件回调
                // 返回后释放，原生窗口与软缓冲表面随之销毁。
                let _ = h.window.borrow_mut().take();
                let weak2 = Rc::downgrade(&h);
                // 下一拍（回调已返回、旧窗口已销毁）预建一个**隐藏**的备用窗口：
                // 隐藏窗口不显示不渲染，不占软缓冲表面（那 ~4 MB 只在首次画出来后才有），
                // 但原生 HWND 已带着剥好的帧样式和标题就位 —— 下次唤起 p.show() 直接复用，
                // 位置在首帧前由 apply_picker_rect 落定，不会先闪一下左上角再挪回来。
                slint::Timer::single_shot(Duration::from_millis(0), move || {
                    if let Some(h) = weak2.upgrade() {
                        if !h.state.open.get() && h.window.borrow().is_none() {
                            if let Err(e) = h.ensure() {
                                crate::config::log_line(&format!(
                                    "选择层备用窗口重建失败：{e}"
                                ));
                            }
                        }
                    }
                });
            }
        }));
        // 启动时先建一个隐藏的备用窗口：事件循环起来后原生 HWND 就带着标题就位，
        // 首次唤起也能在 show 前剥掉帧样式/摆好位置，不出现「先露一下原生标题栏」。
        // 隐藏窗口不渲染，不占软缓冲表面，内存与未建时几乎一样。
        if let Err(e) = host.ensure() {
            crate::config::log_line(&format!("选择层备用窗口创建失败：{e}"));
        }
        host
    }

    fn ensure(&self) -> Result<Rc<PickerWindow>, slint::PlatformError> {
        let existing = self.window.borrow().as_ref().map(Rc::clone);
        if let Some(p) = existing {
            return Ok(p);
        }
        let p = Rc::new(PickerWindow::new()?);
        wire_picker(&p, self.state.clone());
        *self.window.borrow_mut() = Some(Rc::clone(&p));
        Ok(p)
    }

    pub(crate) fn toggle(&self) {
        if self.state.open.get() {
            self.hide();
        } else {
            self.open();
        }
    }

    /// 注入「换壁纸」的具体动作（主程序在创建宿主后调用一次）。
    pub(crate) fn set_next_wallpaper(&self, cb: Rc<dyn Fn() -> Result<(), String>>) {
        self.state.set_next_wallpaper(cb);
    }

    pub(crate) fn open(&self) {
        match self.ensure() {
            Ok(p) => picker_open(&p, &self.state),
            Err(e) => crate::config::log_line(&format!("选择层窗口创建失败：{e}")),
        }
    }

    pub(crate) fn hide(&self) {
        let cur = self.window.borrow().as_ref().map(Rc::clone);
        if let Some(p) = cur {
            // picker_hide 里的 on_hide 会清掉 host.window；本函数返回时 p 是最后一个
            // 强引用，随之释放，原生窗口和软缓冲表面一起销毁。
            picker_hide(&p, &self.state);
        }
    }
}

/// 把选择层居中摆到光标所在那块屏。
///
/// 窗口尺寸是 ui/picker.slint 里写死的 1080×720（逻辑像素），这里**只移动不改尺寸**。
/// 原因：Slint 的 set_size 在无边框窗口上不生效 —— 物理窗口被 SetWindowPos 放大后，
/// Slint 仍按旧尺寸绘制，只有左上角一小块有内容。既然按"性能优先"选了固定尺寸，
/// 就干脆让 Slint 独占尺寸控制权，Rust 只负责找个好位置。
fn fit_picker_to_monitor(p: &PickerWindow, st: &Rc<PickerState>) {
    let mon = match display::pick("cursor") {
        Ok(m) => m,
        Err(_) => match display::pick("primary") {
            Ok(m) => m,
            Err(_) => return,
        },
    };
    let ready = apply_picker_rect(p, st, &mon);
    // Native window is created lazily by Slint/winit on the next event-loop turn after
    // show(), so the HWND can be missing right now. Retry every 4ms until it appears
    // (strip frame + position + bring to front immediately), then do one final pass
    // 60ms later to counter Slint restoring its preferred position on the first frame.
    // 初始就绪时这一拍直接作为 60ms 后的收尾检查；否则先以 4ms 重试直到建窗
    schedule_picker_rect(p, st, mon, if ready { 60 } else { 4 }, ready, 0);
}

/// 安排一次选择层矩形校正。
///
/// * `final_pass` 为真表示这是句柄就绪后的收尾检查（Slint 首帧归位后兜底），做完就停；
/// * 否则若句柄仍未出现（原生窗口还没建好），继续以 4ms 间隔重试，最多等 240ms；
/// * 句柄一出现立刻剥帧样式并补一次置前（快速重开时 picker_open 里还拿不到句柄）。
fn schedule_picker_rect(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    mon: display::Monitor,
    delay_ms: u64,
    final_pass: bool,
    elapsed_ms: u64,
) {
    let p_w = p.as_weak();
    let st_c = st.clone();
    slint::Timer::single_shot(Duration::from_millis(delay_ms), move || {
        if !st_c.open.get() {
            return;
        }
        let Some(g) = p_w.upgrade() else { return };
        let had_hwnd = st_c.hwnd.load(Ordering::Relaxed) != 0;
        let ready = apply_picker_rect(&g, &st_c, &mon);
        let raw = st_c.hwnd.load(Ordering::Relaxed);
        if ready && raw != 0 && !had_hwnd {
            // 句柄是这一拍才出现的：窗口刚被建出来，补一次置前（不按标题查找，
            // 避免抓到正在销毁的旧窗口）
            winutil::bring_hwnd_to_front(HWND(raw as *mut core::ffi::c_void));
        }
        if final_pass {
            return;
        }
        let next_elapsed = elapsed_ms + delay_ms;
        if ready {
            // 句柄已就绪：60ms 后再做一次收尾检查（Slint 首帧归位后兜底）
            schedule_picker_rect(&g, &st_c, mon, 60, true, next_elapsed);
        } else if next_elapsed < 240 {
            // 原生窗口还没建出来：4ms 后重试
            schedule_picker_rect(&g, &st_c, mon, 4, false, next_elapsed);
        }
    });
}

/// 计算选择层在给定屏上的居中左上角（物理像素）。窗口比整块工作区还大时退回主屏。
fn picker_origin(p: &PickerWindow, st: &Rc<PickerState>, mon: &display::Monitor) -> (i32, i32) {
    let _ = p;
    // 逻辑尺寸 1080×720 的物理尺寸随屏幕 DPI 变：主屏 125% 是 1350×900，
    // 副屏 250% 就是 2700×1800 —— 后者比副屏 1920 还宽。
    // 放不下就退回主屏居中，宁可窗口"不在光标那块屏"，也别让它一半跑到屏幕外。
    let mut mon = mon.clone();
    let mut scale = (mon.dpi as f32 / 96.0).max(1.0);
    let logical_h = picker_logical_height(p, st);
    let mut ww = (PICKER_W * scale).round() as i32;
    let mut wh = (logical_h * scale).round() as i32;
    if ww > mon.work.right - mon.work.left || wh > mon.work.bottom - mon.work.top {
        if let Ok(pm) = display::pick("primary") {
            scale = (pm.dpi as f32 / 96.0).max(1.0);
            ww = (PICKER_W * scale).round() as i32;
            wh = (logical_h * scale).round() as i32;
            mon = pm;
        }
    }
    let work_w = mon.work.right - mon.work.left;
    let work_h = mon.work.bottom - mon.work.top;
    (
        mon.work.left + ((work_w - ww) / 2).max(0),
        mon.work.top + ((work_h - wh) / 2).max(0),
    )
}

fn apply_picker_rect(p: &PickerWindow, st: &Rc<PickerState>, mon: &display::Monitor) -> bool {
    // 每次都向 Slint 窗口确认当前真实 HWND（重建后会变），不能用旧值凑合
    let live = window::slint_window_hwnd(&p.window());
    let ready = live.is_some();
    let raw = sync_picker_hwnd(p, st);
    if raw == 0 {
        return false;
    }
    let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
    // 每次定位前确保系统标题栏样式已摘掉：winit 会在 hide/show/flag 变化时
    // 把 WS_CAPTION 写回来，子类过滤之外这里再兜一层，避免首次显示闪一下标题条。
    strip_picker_frame(hwnd);

    let logical_h = picker_logical_height(p, st);
    let (x, y) = picker_origin(p, st, mon);

    // 尺寸校正：常驻实例里选择层窗口可能被系统压成最小窗口（实测 199×34，界面上
    // 只剩左上角一小块）。这里每次定位前核对 Slint 侧的物理尺寸，不对就走 Slint
    // 自己的 set_size —— 真窗口和渲染表面一起变，渲染内容才不会只画一角。
    let win = p.window();
    let cur = win.size();
    let sf = win.scale_factor();
    st.thumb_scale.set(sf);
    let want_w = (PICKER_W * sf).round() as u32;
    let want_h = (logical_h * sf).round() as u32;
    if cur.width.abs_diff(want_w) > 2 || cur.height.abs_diff(want_h) > 2 {
        win.set_size(slint::LogicalSize::new(PICKER_W, logical_h));
    }

    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW,
        };
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    // 定位/改高之后按实际物理尺寸重设圆角区域：翻页改高、跨屏 DPI 变化、
    // 首次显示都走这里；60ms 重试会再补一次，避免 set_size 尚未生效时算错半径。
    apply_picker_region(hwnd);
    ready
}

/// 底栏出现/消失导致高度变化时的原地伸缩：只改高度、保持窗口顶部位置不动
/// （不重新居中，避免错误/授权提示冒出时窗口上下乱跳）。宽度固定且水平居中，x 不变。
fn refit_picker_height(p: &PickerWindow, st: &Rc<PickerState>) {
    let _ = sync_picker_hwnd(p, st);
    let logical_h = picker_logical_height(p, st);
    let win = p.window();
    let sf = win.scale_factor();
    let want_h = (logical_h * sf).round() as u32;
    if win.size().height.abs_diff(want_h) <= 2 {
        return;
    }
    win.set_size(slint::LogicalSize::new(PICKER_W, logical_h));
    let raw = st.hwnd.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    apply_picker_region(hwnd);
    // set_size 的生效可能晚一帧：60ms 后按实际窗口尺寸再补一次圆角区域
    let p_w = p.as_weak();
    let st_c = st.clone();
    slint::Timer::single_shot(Duration::from_millis(60), move || {
        if p_w.upgrade().is_some() {
            let raw = st_c.hwnd.load(Ordering::Relaxed);
            if raw != 0 {
                let hwnd = HWND(raw as *mut core::ffi::c_void);
                apply_picker_region(hwnd);
            }
        }
    });
}

/// 给选择层窗口套圆角（Win32 窗口区域），让无边框窗口的四角真正圆起来。
///
/// 为什么不用 DWM 圆角：`DWMWA_WINDOW_CORNER_PREFERENCE` 主要对带非客户区的
/// 顶层窗口生效，`no-frame` 的 WS_POPUP 上不保证有效；透明窗口 + GPU 合成能做出
/// 抗锯齿圆角，但会把私有内存从 ~10 MB 拉到 ~93 MB（已有实测）。`SetWindowRgn`
/// 是纯 GDI region 裁剪：不透明渲染路径完全不变，零内存增长，代价只是 1px 硬边。
///
/// 半径用窗口自己的 DPI 缩放（主屏 125% → 20px，副屏 250% → 40px），
/// 与 Slint 侧 12px 逻辑圆角重合。区域裁掉的部分也不可命中，正好和圆角一致。
fn apply_picker_region(hwnd: HWND) {
    use windows::Win32::Graphics::Gdi::{
        CreateRoundRectRgn, DeleteObject, SetWindowRgn,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return;
        }
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w <= 0 || h <= 0 {
            return;
        }
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
        let rad = ((PICKER_RADIUS * scale).round() as i32).clamp(2, w.min(h) / 2);
        // 右下坐标 +1：圆角矩形覆盖 [0, w) × [0, h) 全部像素；椭圆直径 = 2 × 半径
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, rad * 2, rad * 2);
        if rgn.is_invalid() {
            return;
        }
        // SetWindowRgn 成功后区域归系统所有；失败时自己释放，避免 GDI 句柄泄漏
        if SetWindowRgn(hwnd, Some(rgn), true) == 0 {
            let _ = DeleteObject(rgn.into());
        }
    }
}

/// 点卡片上的区域按钮（区域号 = `zone_actions` 下标）。
///
/// 每块屏三块区域：全屏 + 两半。两半的切法在唤起时按该屏方向定好：
/// 横屏左/右、竖屏上/下；主屏与所有副屏都有自己的一组。
///
/// **收起时机**：区域齐套（主屏两半都分配过且每块副屏至少用过一次）或
/// 摆够 3 个不同窗口时自动收起；否则留在原地等用户继续点。
pub(crate) fn picker_place(p: &PickerWindow, st: &Rc<PickerState>, idx: usize, zone: i32) {
    // 卡片回调传回的是当前页的页内下标，这里先换算成全量列表下标。
    // 之后（包括异步提权回调）一律用全量下标：翻页也不影响已经点下去的目标。
    let idx = st.page.get() * PICKER_PAGE_SIZE + idx;
    // 整个 WinInfo clone 一份就走，随后 set_status 会回调进 Slint，
    // 持着 borrow 不放容易和 timer 那边撞上
    let Some(w) = st.targets.borrow().get(idx).cloned() else {
        p.set_status_error(true);
        p.set_status("这张卡片已经失效，重新按热键刷新一次".into());
        return;
    };
    let Some(action) = st
        .zone_actions
        .borrow()
        .get(zone.max(0) as usize)
        .cloned()
    else {
        p.set_status_error(true);
        p.set_status("这块区域已经失效，重新按热键刷新一次".into());
        return;
    };
    if !window::alive(w.hwnd) {
        p.set_status_error(true);
        p.set_status(
            format!(
                "{} 的窗口已经关闭",
                if w.exe.is_empty() { "目标" } else { w.exe.as_str() }
            )
            .into(),
        );
        return;
    }

    // 区域表是唤起时按显示器枚举生成的；点击时重新枚举按 index 取回当前几何，
    // 避免打开期间改分辨率/拔屏后仍用旧坐标。
    let mon = match display::enumerate().into_iter().find(|m| m.index == action.monitor) {
        Some(m) => m,
        None => {
            p.set_status_error(true);
            p.set_status("目标显示器已断开，重新按热键刷新一次".into());
            return;
        }
    };
    let slot = action.slot;
    let label = action.label.clone();
    let name = if w.exe.is_empty() { "窗口" } else { w.exe.as_str() };

    // 提权窗口：主程序是普通权限时，走按需提权 —— 拉起自身高权限副本代为摆放。
    // 每次操作一次 UAC；不常驻高权限。副本在后台线程跑，避免 UAC 弹窗卡住界面。
    if w.elevated && !window::self_elevated() {
        if st.elevating.get() {
            p.set_status("正在等待管理员授权，请先在系统弹窗中确认…".into());
            return;
        }
        st.elevating.set(true);
        p.set_status_error(false);
        p.set_status(
            format!("{name} 需要管理员权限，正在请求授权（请确认系统弹窗）…").into(),
        );

        let hwnd_raw = w.hwnd.0 as isize;
        let monitor = mon.index;
        let slot_s = slot.as_str();
        let sess = st.session.get();
        let spawn = std::thread::Builder::new()
            .name("elevate-place".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let res = elevate::place_via_uac(hwnd_raw, monitor, slot_s);
                let _ = slint::invoke_from_event_loop(move || {
                    ELEV_DONE.with(|f| {
                        if let Some(cb) = f.borrow().as_ref() {
                            let cb = cb.clone();
                            cb(sess, idx, zone, res);
                        }
                    });
                });
            });
        if spawn.is_err() {
            st.elevating.set(false);
            p.set_status_error(true);
            p.set_status("无法启动管理员授权线程，请重试".into());
        }
        return;
    }

    let z = layout::zone(mon.work, slot);
    match window::place(&w, z, slot == layout::Slot::Full, mon.dpi) {
        Ok((_, after)) => place_succeeded(p, st, &w, zone, &label, after),
        Err(e) => {
            p.set_status_error(true);
            p.set_status(e.into());
        }
    }
}

/// 高权限副本返回后的收尾：成功则按正常流程记账/提示，失败/取消只更新状态栏。
///
/// `idx` / `zone` 都是 [`picker_place`] 换算过的**全量下标**，与当前页无关 ——
/// 等待授权期间用户翻页也不会摆错窗口。
fn finish_elevated(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    idx: usize,
    zone: i32,
    res: elevate::Outcome,
) {
    match res {
        elevate::Outcome::Ok => {
            // 副本已摆完退出；主程序是普通权限，但读提权窗口的矩形不受 UIPI 限制
            let Some(w) = st.targets.borrow().get(idx).cloned() else {
                p.set_status_error(true);
                p.set_status("这张卡片已经失效，重新按热键刷新一次".into());
                return;
            };
            let Some(action) = st
                .zone_actions
                .borrow()
                .get(zone.max(0) as usize)
                .cloned()
            else {
                p.set_status_error(true);
                p.set_status("这块区域已经失效，重新按热键刷新一次".into());
                return;
            };
            if !window::alive(w.hwnd) {
                p.set_status_error(true);
                p.set_status("目标窗口在授权期间已经关闭".into());
                return;
            }
            let after = window::visible_rect(w.hwnd);
            place_succeeded(p, st, &w, zone, &action.label, after);
        }
        elevate::Outcome::Cancelled => {
            p.set_status_error(true);
            p.set_status("已取消管理员授权，窗口未移动".into());
        }
        elevate::Outcome::Failed(msg) => {
            p.set_status_error(true);
            p.set_status(msg.into());
        }
    }
}

/// 摆放成功后的统一收尾（普通直接摆与按需提权副本摆完共用一套）。
fn place_succeeded(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    w: &window::WinInfo,
    zone: i32,
    label: &str,
    after: RECT,
) {
    // 摆完把目标叫到前面：哪怕选择层还没收，用户也能看到窗口已经就位。
    //
    // 不把焦点抢回选择层：点外部关闭靠轮询按键 + 命中测试，不依赖焦点；
    // 抢回来反而打断用户对刚就位窗口的操作。
    window::activate(w.hwnd);

    let zi = zone.max(0) as usize;
    {
        let mut zones = st.zones.borrow_mut();
        if zi < zones.len() {
            zones[zi] = true;
        }
    }
    {
        let key = w.hwnd.0 as isize;
        let mut placed = st.placed.borrow_mut();
        if !placed.contains(&key) {
            placed.push(key);
        }
    }

    let name = if w.exe.is_empty() { "窗口" } else { w.exe.as_str() };
    p.set_status_error(false);
    if st.picker_done() {
        p.set_status(format!("{name} 已摆到 {label}，区域分配完成，自动收起").into());
        // 留一小段时间让用户看清结果（也留出"点错了还想改"的余地）
        hide_after(p, st, 520);
    } else {
        let placed_n = st.placed.borrow().len();
        let need = st.targets.borrow().len().min(FORMAL_PLACED);
        p.set_status(
            format!(
                "{name} 已摆到 {label}（{}）· 已摆 {placed_n}/{need} 个窗口，继续点其它窗口",
                layout::describe(after)
            )
            .into(),
        );
    }
}

/// 延时收起。用 session 作废上一轮的定时器：收起后立刻重开，
/// 上一轮排的"520ms 后关闭"不能把新一轮的选择层关掉。
fn hide_after(p: &PickerWindow, st: &Rc<PickerState>, delay_ms: u64) {
    let p_w = p.as_weak();
    let st_c = st.clone();
    let sess = st.session.get();
    slint::Timer::single_shot(Duration::from_millis(delay_ms), move || {
        if st_c.session.get() != sess || !st_c.open.get() {
            return;
        }
        if let Some(g) = p_w.upgrade() {
            picker_hide(&g, &st_c);
        }
    });
}

// ---------- 卡片关闭（右上角 ×） ----------
//
// 语义是「点该窗口右上角 ×」：只向这张卡对应的顶层窗口发 WM_CLOSE，不杀进程。
// - 单窗口程序 → 程序自己退出
// - 多窗口程序（资源管理器 / Office）→ 只关这一张卡对应的窗口，进程还在
// - 浏览器 → 关掉这个浏览器窗口（一期不做标签页级关闭）
// 有未保存内容时由程序自己弹确认框；这里只复核窗口最终有没有消失。

/// 关闭请求发出后的复核节奏（毫秒）：200ms 时多数程序已销毁窗口；还在就再等
/// 350ms、500ms，最后仍可见才认定「没有退出」。三次单次定时器即可，不做循环轮询。
const CLOSE_CHECK_MS: [u64; 3] = [200, 350, 400];

/// 关闭一张卡对应的窗口（`page_i` 是页内下标，与 place 一致）。
fn picker_close(p: &PickerWindow, st: &Rc<PickerState>, page_i: usize) {
    let idx = st.page.get() * PICKER_PAGE_SIZE + page_i;
    let Some(w) = st.targets.borrow().get(idx).cloned() else {
        p.set_status_error(true);
        p.set_status("这张卡片已经失效，重新按热键刷新一次".into());
        return;
    };
    let title = card_title(&w);
    let name = target_name(&w);
    if !window::alive(w.hwnd) {
        // 列表打开之后窗口已经自己没了：直接从列表移除，不用再发请求
        remove_target(p, st, idx);
        p.set_status_error(false);
        p.set_status(format!("「{title}」已经不存在，已从列表移除").into());
        return;
    }
    // 提权窗口：普通权限 PostMessage 会被 UIPI 拒绝，走按需提权副本（弹一次 UAC）
    if w.elevated && !window::self_elevated() {
        if st.elevating.get() {
            p.set_status("正在等待管理员授权，请先在系统弹窗中确认…".into());
            return;
        }
        st.elevating.set(true);
        p.set_status_error(false);
        p.set_status(format!("关闭 {name} 需要管理员权限，正在请求授权（请确认系统弹窗）…").into());
        let hwnd_raw = w.hwnd.0 as isize;
        let sess = st.session.get();
        let spawn = std::thread::Builder::new()
            .name("elevate-close".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let res = elevate::close_via_uac(hwnd_raw);
                let _ = slint::invoke_from_event_loop(move || {
                    CLOSE_DONE.with(|f| {
                        if let Some(cb) = f.borrow().as_ref() {
                            let cb = cb.clone();
                            cb(sess, idx, res);
                        }
                    });
                });
            });
        if spawn.is_err() {
            st.elevating.set(false);
            p.set_status_error(true);
            p.set_status("无法启动管理员授权线程，请重试".into());
        }
        return;
    }
    send_close(p, st, &w, &title, &name);
}

/// 高权限副本返回后的收尾：成功说明副本已经替我们发出 WM_CLOSE，直接进入复核；
/// 取消 / 失败只更新状态栏。
fn finish_close_elevated(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    _idx: usize,
    res: elevate::Outcome,
) {
    match res {
        elevate::Outcome::Ok => {
            let Some(w) = st.targets.borrow().get(_idx).cloned() else {
                p.set_status_error(true);
                p.set_status("这张卡片已经失效，重新按热键刷新一次".into());
                return;
            };
            let title = card_title(&w);
            let name = target_name(&w);
            // 副本返回时目标可能已经被它发出的 WM_CLOSE 关掉了：高权限副本发完就退，
            // 回调投递到 UI 线程要等下一拍事件循环，这点空档足够窗口销毁。
            // 所以统一交给 watch_close —— 首轮复核发现窗口已消失就走 finish_closed，
            // 状态栏仍写「已关闭 xxx 的窗口…还剩 N 个」，不会误报成「在授权期间已关闭」。
            begin_close_watch(p, st, w.hwnd.0 as isize, &title, &name);
        }
        elevate::Outcome::Cancelled => {
            p.set_status_error(true);
            p.set_status("已取消管理员授权，窗口未关闭".into());
        }
        elevate::Outcome::Failed(msg) => {
            p.set_status_error(true);
            p.set_status(msg.into());
        }
    }
}

/// 发送 WM_CLOSE 并进入「窗口是否真的消失」的复核（普通权限路径）。
fn send_close(p: &PickerWindow, st: &Rc<PickerState>, w: &window::WinInfo, title: &str, name: &str) {
    match window::request_close(w.hwnd) {
        Ok(()) => begin_close_watch(p, st, w.hwnd.0 as isize, title, name),
        Err(e) => {
            p.set_status_error(true);
            p.set_status(e.into());
        }
    }
}

fn begin_close_watch(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    hwnd_raw: isize,
    title: &str,
    name: &str,
) {
    p.set_status_error(false);
    p.set_status(format!("正在关闭 {name}「{title}」…").into());
    watch_close(p, st, hwnd_raw, title.to_string(), name.to_string(), 0);
}

/// 分三次复核窗口是否已消失（销毁或隐藏）。收起 / 换了会话就直接放弃 ——
/// 下一轮唤起会重新枚举窗口，不会留下失效卡片。
fn watch_close(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    hwnd_raw: isize,
    title: String,
    name: String,
    step: usize,
) {
    let delay = CLOSE_CHECK_MS.get(step).copied().unwrap_or(400);
    let sess = st.session.get();
    let p_w = p.as_weak();
    let st_c = st.clone();
    slint::Timer::single_shot(Duration::from_millis(delay), move || {
        if st_c.session.get() != sess || !st_c.open.get() {
            return;
        }
        let Some(g) = p_w.upgrade() else { return };
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        if window::close_finished(hwnd) {
            finish_closed(&g, &st_c, hwnd_raw, &name, &title);
            return;
        }
        if step + 1 < CLOSE_CHECK_MS.len() {
            watch_close(&g, &st_c, hwnd_raw, title, name, step + 1);
        } else {
            g.set_status_error(true);
            g.set_status(
                format!(
                    "已向 {name} 发送关闭请求，但「{title}」仍在运行：可能在等待确认，或程序忽略了关闭"
                )
                .into(),
            );
        }
    });
}

/// 窗口确认已经关闭：按句柄找回当前列表里的位置并移除卡片。
/// 按句柄找而不是记下标：复核是异步的，期间用户可能又关了别张卡或翻了页。
fn finish_closed(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    hwnd_raw: isize,
    name: &str,
    title: &str,
) {
    let idx = st
        .targets
        .borrow()
        .iter()
        .position(|w| w.hwnd.0 as isize == hwnd_raw);
    let Some(idx) = idx else {
        // 已经不在列表里（例如同一张卡被连点两次 ×）：只更新状态栏
        p.set_status_error(false);
        p.set_status(format!("已关闭「{title}」").into());
        return;
    };
    remove_target(p, st, idx);
    let left = st.targets.borrow().len();
    p.set_status_error(false);
    if left == 0 {
        p.set_status(format!("已关闭 {name} 的窗口「{title}」，列表里没有可摆放的窗口了").into());
    } else {
        p.set_status(
            format!(
                "已关闭 {name} 的窗口「{title}」 · 还剩 {left} 个窗口，继续悬停卡片摆放，点外面收起"
            )
            .into(),
        );
    }
}

// 结束进程（强制）：与"关闭窗口"是两套语义 —— `×` 发 WM_CLOSE（程序可弹保存框），
// 这里 `TerminateProcess` 不可拦截、未保存内容直接丢。所以必须经过卡片内二次确认，
// 且系统关键进程（explorer/dwm/csrss…）直接拒绝，连确认层都不弹。

/// 打开结束进程的二次确认层（悬停电源按钮点击 / 右键卡片）。
fn picker_ask_kill(p: &PickerWindow, st: &Rc<PickerState>, page_i: usize) {
    if st.elevating.get() {
        p.set_status_error(false);
        p.set_status("正在等待管理员授权，请先在系统弹窗中确认…".into());
        return;
    }
    let idx = st.page.get() * PICKER_PAGE_SIZE + page_i;
    let Some(w) = st.targets.borrow().get(idx).cloned() else {
        p.set_confirm_index(-1);
        p.set_status_error(true);
        p.set_status("这张卡片已经失效，重新按热键刷新一次".into());
        return;
    };
    if !window::alive(w.hwnd) {
        remove_target(p, st, idx);
        p.set_status_error(false);
        p.set_status(format!("「{}」已经不存在，已从列表移除", card_title(&w)).into());
        return;
    }
    if let Some(reason) = window::kill_blocked_reason(&w) {
        p.set_confirm_index(-1);
        p.set_status_error(true);
        p.set_status(reason.into());
        return;
    }
    p.set_confirm_index(page_i as i32);
    p.set_status_error(false);
    p.set_status("".into());
}

/// 取消二次确认：只收起确认层，不碰目标进程。
fn picker_kill_cancel(p: &PickerWindow) {
    p.set_confirm_index(-1);
    p.set_status_error(false);
    p.set_status("".into());
}

/// 确认结束进程：复核目标后 TerminateProcess（提权窗口走按需提权副本）。
fn picker_kill_confirm(p: &PickerWindow, st: &Rc<PickerState>, page_i: usize) {
    // 只接受"当前正在确认的那张卡"：防止确认层被关掉后迟到的点击
    if p.get_confirm_index() != page_i as i32 {
        return;
    }
    p.set_confirm_index(-1);
    let idx = st.page.get() * PICKER_PAGE_SIZE + page_i;
    let Some(w) = st.targets.borrow().get(idx).cloned() else {
        p.set_status_error(true);
        p.set_status("这张卡片已经失效，重新按热键刷新一次".into());
        return;
    };
    let title = card_title(&w);
    let name = target_name(&w);
    if let Some(reason) = window::kill_blocked_reason(&w) {
        p.set_status_error(true);
        p.set_status(reason.into());
        return;
    }
    if !window::alive(w.hwnd) {
        remove_target(p, st, idx);
        p.set_status_error(false);
        p.set_status(format!("「{title}」已经不存在，已从列表移除").into());
        return;
    }
    // 提权进程：普通权限 OpenProcess(PROCESS_TERMINATE) 会被拒绝，走按需提权副本
    if w.elevated && !window::self_elevated() {
        if st.elevating.get() {
            p.set_status("正在等待管理员授权，请先在系统弹窗中确认…".into());
            return;
        }
        st.elevating.set(true);
        p.set_status_error(false);
        p.set_status(format!("结束 {name} 需要管理员权限，正在请求授权（请确认系统弹窗）…").into());
        let hwnd_raw = w.hwnd.0 as isize;
        let sess = st.session.get();
        let spawn = std::thread::Builder::new()
            .name("elevate-kill".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let res = elevate::kill_via_uac(hwnd_raw);
                let _ = slint::invoke_from_event_loop(move || {
                    KILL_DONE.with(|f| {
                        if let Some(cb) = f.borrow().as_ref() {
                            let cb = cb.clone();
                            cb(sess, idx, res);
                        }
                    });
                });
            });
        if spawn.is_err() {
            st.elevating.set(false);
            p.set_status_error(true);
            p.set_status("无法启动管理员授权线程，请重试".into());
        }
        return;
    }
    match window::kill_process(&w) {
        Ok(()) => finish_killed(p, st, w.pid, &title, &name),
        Err(e) => {
            p.set_status_error(true);
            p.set_status(e.into());
        }
    }
}

/// 高权限副本返回后的收尾。成功说明目标进程已被副本结束；
/// 取消 / 失败只更新状态栏（进程未受影响）。
fn finish_kill_elevated(
    p: &PickerWindow,
    st: &Rc<PickerState>,
    idx: usize,
    res: elevate::Outcome,
) {
    match res {
        elevate::Outcome::Ok => {
            // 副本期间列表可能被改过（关掉别的卡/翻页），按下标取不到就只提示
            let w = st.targets.borrow().get(idx).cloned();
            match w {
                Some(w) => {
                    let title = card_title(&w);
                    let name = target_name(&w);
                    finish_killed(p, st, w.pid, &title, &name);
                }
                None => {
                    p.set_status_error(false);
                    p.set_status("已结束目标进程".into());
                }
            }
        }
        elevate::Outcome::Cancelled => {
            p.set_status_error(true);
            p.set_status("已取消管理员授权，进程未结束".into());
        }
        elevate::Outcome::Failed(msg) => {
            p.set_status_error(true);
            p.set_status(msg.into());
        }
    }
}

/// 进程已结束：把同一 pid 的所有卡片一并移除（同一进程的多个窗口已全部关闭），
/// 并写状态栏结果。`removed > 1` 时明确告知一并移除了几张卡。
fn finish_killed(p: &PickerWindow, st: &Rc<PickerState>, pid: u32, title: &str, name: &str) {
    let removed = remove_pid_targets(p, st, pid);
    let left = st.targets.borrow().len();
    p.set_confirm_index(-1);
    p.set_status_error(false);
    let mut msg = format!("已结束 {name} 的进程「{title}」");
    if removed > 1 {
        msg.push_str(&format!("（同一进程的 {removed} 个窗口卡片一并移除）"));
    }
    if left == 0 {
        msg.push_str("，列表里没有可摆放的窗口了");
    } else {
        msg.push_str(&format!(" · 还剩 {left} 个窗口，继续悬停卡片摆放，点外面收起"));
    }
    p.set_status(msg.into());
}

/// 移除全量列表里所有属于 `pid` 的卡片，返回移除张数。
fn remove_pid_targets(p: &PickerWindow, st: &Rc<PickerState>, pid: u32) -> usize {
    let mut removed = 0usize;
    loop {
        let pos = st.targets.borrow().iter().position(|w| w.pid == pid);
        let Some(idx) = pos else { break };
        remove_target(p, st, idx);
        removed += 1;
    }
    removed
}

/// 从全量列表与当前页 model 里移除一张卡，并修正页码 / 高度 / 选中项。
/// `idx` 是全量下标（已含页偏移）。
///
/// 只在被删的卡位于当前页时动 model 的那一行（其余卡片保留已有缩略图，
/// 重新投递抓图后只补还没抓到的）；整页清空或页码越界才整页重渲染。
/// 窗口高度可能从两行变一行，所以最后统一重新居中一次。
fn remove_target(p: &PickerWindow, st: &Rc<PickerState>, idx: usize) {
    let page = st.page.get();
    let base = page * PICKER_PAGE_SIZE;
    if idx < st.targets.borrow().len() {
        st.targets.borrow_mut().remove(idx);
    }
    let total = st.targets.borrow().len();
    let pages = page_count_of(total);
    let cur = page.min(pages - 1);
    let mut need_render = cur != page;
    let mut row_removed = false;
    let model = st.cards.borrow().clone();
    let mut rows_now = model.as_ref().map(|m| m.row_count()).unwrap_or(0);
    if idx >= base {
        if let Some(m) = model {
            let page_i = idx - base;
            if page_i < m.row_count() {
                m.remove(page_i);
                row_removed = true;
            }
            rows_now = m.row_count();
        }
        if rows_now == 0 {
            need_render = true;
        }
    }
    if need_render {
        st.page.set(cur);
        render_page(p, st);
    } else {
        p.set_page_count(pages as i32);
        p.set_total_windows(total as i32);
        let sel = p.get_selected().min(rows_now as i32 - 1).max(0);
        p.set_selected(sel);
        if row_removed {
            start_thumb_fill(p, st);
        }
    }
    fit_picker_to_monitor(p, st);
}

/// 卡片 / 状态栏里显示的窗口名：空标题用 exe 名兜底，过长截断。
fn card_title(info: &window::WinInfo) -> String {
    if info.title.is_empty() {
        let base = info.exe.strip_suffix(".exe").unwrap_or(&info.exe);
        if base.is_empty() {
            "(无标题窗口)".to_string()
        } else {
            clip(base, 60)
        }
    } else {
        clip(&info.title, 60)
    }
}

fn target_name(info: &window::WinInfo) -> String {
    if info.exe.is_empty() {
        "窗口".to_string()
    } else {
        info.exe.clone()
    }
}

/// 一张卡片的数据。`pending = true` 表示缩略图还没轮到抓，先把占位画出来 ——
/// 这时候不能写"无预览"，否则用户会以为这个窗口抓不到画面。
fn make_row(
    info: &window::WinInfo,
    thumb: Option<SharedPixelBuffer<Rgba8Pixel>>,
    pending: bool,
    siblings: i32,
) -> PickerCard {
    let has_thumb = thumb.is_some();
    let note = if pending {
        ""
    } else if info.elevated {
        if window::self_elevated() {
            "管理员"
        } else {
            "需管理员"
        }
    } else if info.iconic {
        "已最小化"
    } else if !has_thumb {
        "无预览"
    } else {
        ""
    };
    // 无标题窗口（部分桌面端应用标题为空）用进程名兜底，总比一排"(无标题窗口)"好认
    let title = card_title(info);
    PickerCard {
        title: title.into(),
        exe: if info.exe.is_empty() {
            "?".into()
        } else {
            info.exe.clone().into()
        },
        mono: mono_of(&info.exe).into(),
        thumb: thumb.map(Image::from_rgba8).unwrap_or_default(),
        has_thumb,
        note: note.into(),
        // 提权窗口也可点：普通权限下点击会走按需提权（弹一次 UAC）
        ready: window::alive(info.hwnd),
        // 同 pid 的其它窗口数（确认层提示「该进程还有 N 个窗口，将一并关闭」）
        siblings,
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// 卡片左上角的小方块里放一个字母，缩略图抓不到时也能一眼分辨是哪个程序
fn mono_of(exe: &str) -> String {
    exe.chars()
        .next()
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}
