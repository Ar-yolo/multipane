#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod display;
mod elevate;
mod hotkey;
mod hotkey_record;
mod layout;
mod lockscreen;
mod panel;
mod picker;
mod scanner;
mod scheduler;
mod screen;
mod single_instance;
mod sta;
mod thumbs;
mod tray_menu;
mod update;
mod wallpaper;
mod window;
mod winutil;

slint::include_modules!();

use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::AppConfig;
use sta::StaWorker;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 崩溃取证：Cargo.toml 里设了 panic = "abort"，任何线程 panic 都会直接终止整个
    // 进程，而 Windows 默认的 WER 记录并不可靠（被关掉时完全静默）。hook 在 abort
    // 之前执行，能把位置和消息写进 error.log —— 否则事后只能看到"软件自己没了"。
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "?".into());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown".into());
        config::log_line(&format!("PANIC at {loc} :: {msg}"));
    }));

    // 固化软件渲染器。默认的 femtovg/OpenGL 后端会把常驻私有内存从 ~4MB 抬到 ~65MB，
    // 而这个界面只有静态控件，完全不需要 GPU 合成。
    if std::env::var_os("SLINT_BACKEND").is_none() {
        // SAFETY: 在任何线程/组件创建之前调用，此时进程仍是单线程
        unsafe { std::env::set_var("SLINT_BACKEND", "winit-software") };
    }

    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        // 按需提权的高权限副本入口。必须排在所有单实例/UI 分支之前：
        // 它是一次性干活的，不能去碰用户已运行主程序的单实例互斥量。
        Some("--elevated-place") => {
            let code = elevate::run_helper(&args[1..]);
            std::process::exit(code);
        }
        // 按需提权的关闭副本：只认「窗口句柄」一个参数，校验目标后发 WM_CLOSE 即退。
        Some("--elevated-close") => {
            let code = elevate::run_close_helper(&args[1..]);
            std::process::exit(code);
        }
        // 按需提权的结束进程副本：只认「窗口句柄」一个参数，校验目标后强制结束其所属进程。
        Some("--elevated-kill") => {
            let code = elevate::run_kill_helper(&args[1..]);
            std::process::exit(code);
        }
        // 自替换更新接力（新版本 exe 由更新流程拉起，见 update::run_apply_update）
        Some("--apply-update") => {
            let code = update::run_apply_update(&args[1..]);
            std::process::exit(code);
        }
        // 检查更新自检：`--check-update [manifest_url]`
        Some("--check-update") => {
            let code = update::cli_check(args.get(1).map(String::as_str));
            std::process::exit(code);
        }
        // 更新全链路自检：元数据 → 下载 → 校验 → 解压 → 接力覆盖（不重启）
        Some("--e2e-update") => {
            let code = update::e2e_update();
            std::process::exit(code);
        }
        Some("--token-assets") => {
            gen_assets()?;
            return Ok(());
        }
        Some("--shot") => {
            screen::make_dpi_aware();
            let out = args.get(1).cloned().unwrap_or_else(|| "shot.png".into());
            let (w, h) = screen::capture_virtual_screen(&out)?;
            println!("saved {out} ({w}x{h})");
            return Ok(());
        }
        Some("--shot-win") => {
            screen::make_dpi_aware();
            let title = args.get(1).cloned().unwrap_or_else(|| APP_TITLE.into());
            let out = args
                .get(2)
                .cloned()
                .unwrap_or_else(|| "window.png".into());
            let (w, h) = screen::capture_window(&title, &out)?;
            println!("saved {out} ({w}x{h})");
            return Ok(());
        }
        Some("--icon-picker") => {
            // 开发工具：同一批图标按 72/24/16 px 展示，挑完把选中的 svg 覆盖成 assets/tray.svg
            let picker = IconPicker::new()?;
            picker.show()?;
            slint::run_event_loop()?;
            return Ok(());
        }
        Some("--menu-shot") => {
            // 自测：走和真实右键完全相同的链路（投递 WM_APP+1 到托盘隐藏窗口），
            // 菜单开起来后按窗口矩形抓屏，用来确认圆角、深色和文字渲染。
            screen::make_dpi_aware();
            let out = args.get(1).cloned().unwrap_or_else(|| "menu.png".into());
            let menu = TrayMenu::new()?;
            sync_menu(&menu, false, true);
            // 可选第二参数 "update"：模拟检查到新版本，验证顶部「发现新版本」入口布局
            if args.get(2).map(|s| s == "update").unwrap_or(false) {
                menu.set_has_update(true);
                menu.set_update_label("发现新版本 v1.3.6…".into());
            }
            let st = Rc::new(MenuState {
                hwnd: Cell::new(0),
                open: Cell::new(false),
                timer: slint::Timer::default(),
                keep_open: false,
            });

            let tray = AppTray::new()?;
            tray.show()?;

            // hook 装好之后才投递模拟右键，然后等菜单入场动画走完再抓屏
            let st_c = st.clone();
            let out_c = out.clone();
            let then: Rc<dyn Fn()> = Rc::new(move || {
                println!("hook installed = true");
                match tray_menu::tray_window() {
                    Some(h) => println!("fake right click = {}", tray_menu::post_fake_right_click(h)),
                    None => println!("托盘隐藏窗口没找到"),
                }
                let st_c = st_c.clone();
                let out_s = out_c.clone();
                slint::Timer::single_shot(Duration::from_millis(700), move || {
                    let raw = st_c.hwnd.get();
                    if raw != 0 {
                        let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
                        let (x, y, w, h) = tray_menu::window_rect(hwnd);
                        println!("menu rect = {x},{y} {w}x{h}");
                        let pad = 14;
                        match screen::capture_region(
                            x - pad,
                            y - pad,
                            w + pad * 2,
                            h + pad * 2,
                            &out_s,
                        ) {
                            Ok((cw, ch)) => println!("saved {out_s} ({cw}x{ch})"),
                            Err(e) => println!("capture failed: {e}"),
                        }
                        // 把光标挪到第二行上，验证悬停高亮 + 过渡动画的终态
                        tray_menu::move_cursor(x + w / 2, y + (h as f32 * 0.34) as i32);
                        let hover_out = out_s.replace(".png", "-hover.png");
                        slint::Timer::single_shot(Duration::from_millis(260), move || {
                            match screen::capture_region(
                                x - pad,
                                y - pad,
                                w + pad * 2,
                                h + pad * 2,
                                &hover_out,
                            ) {
                                Ok((cw, ch)) => println!("saved {hover_out} ({cw}x{ch})"),
                                Err(e) => println!("hover capture failed: {e}"),
                            }
                            // 失焦自动收起：让出前台窗口，看轮询是否把菜单关掉
                            tray_menu::focus_desktop();
                            let closed_out = hover_out.replace("-hover.png", "-closed.png");
                            slint::Timer::single_shot(Duration::from_millis(500), move || {
                                match screen::capture_region(
                                    x - pad,
                                    y - pad,
                                    w + pad * 2,
                                    h + pad * 2,
                                    &closed_out,
                                ) {
                                    Ok((cw, ch)) => println!("saved {closed_out} ({cw}x{ch})"),
                                    Err(e) => println!("closed capture failed: {e}"),
                                }
                                let _ = slint::quit_event_loop();
                            });
                        });
                    } else {
                        println!("菜单没有打开");
                        let _ = slint::quit_event_loop();
                    }
                });
            });
            arm_hook(menu.as_weak(), st.clone(), Some(then), 40);
            slint::run_event_loop()?;
            return Ok(());
        }
        Some("--menu-open") => {
            // 开发/度量子命令：把菜单直接摊开并常驻，用来测「菜单打开时」的内存占用，
            // 也可以用来手动点菜单项（点击链路和真实右键完全一样）。
            let menu = TrayMenu::new()?;
            sync_menu(&menu, false, true);
            let st = Rc::new(MenuState {
                hwnd: Cell::new(0),
                open: Cell::new(false),
                timer: slint::Timer::default(),
                keep_open: false,
            });
            let tray = AppTray::new()?;
            tray.show()?;
            let then: Rc<dyn Fn()> = Rc::new(|| {
                if let Some(h) = tray_menu::tray_window() {
                    println!("fake right click = {}", tray_menu::post_fake_right_click(h));
                }
            });
            arm_hook(menu.as_weak(), st.clone(), Some(then), 40);
            println!("menu 打开中，Ctrl+C 或结束进程退出");
            slint::run_event_loop()?;
            return Ok(());
        }
        Some("--windows") => {
            // 分屏管理的开发视图：列出所有"可管理"的顶层窗口
            screen::make_dpi_aware();
            println!("self elevated = {}", window::self_elevated());
            println!("displays: {}", display::describe_all());
            for w in window::list() {
                println!(
                    "pid={:<6} {:<22} {:>10}  {}{}",
                    w.pid,
                    if w.exe.is_empty() { "?" } else { w.exe.as_str() },
                    layout::describe(w.rect),
                    w.title.chars().take(50).collect::<String>(),
                    if w.elevated { "  [提权]" } else { "" }
                );
            }
            return Ok(());
        }
        Some("--place") => {
            // 阶段 1 的验证入口：不开 UI，直接把某个进程的窗口摆到指定屏的指定槽位。
            //   --place <exe|pid> [secondary|primary|cursor] [full|left|right|top|bottom]
            screen::make_dpi_aware();
            let target = args.get(1).cloned().unwrap_or_default();
            if target.is_empty() {
                println!("用法: --place <exe|pid> [secondary|primary|cursor] [full|left|right|top|bottom]");
                return Ok(());
            }
            let sel = args.get(2).cloned().unwrap_or_else(|| "secondary".into());
            let slot_s = args.get(3).cloned().unwrap_or_else(|| "full".into());
            let Some(slot) = layout::Slot::parse(&slot_s) else {
                println!("slot 只能是 full / left / right / top / bottom，收到「{slot_s}」");
                return Ok(());
            };

            println!("displays: {}", display::describe_all());
            println!("dpi awareness = {}", screen::dpi_awareness());
            let mon = match display::pick(&sel) {
                Ok(m) => m,
                Err(e) => {
                    println!("取屏失败: {e}");
                    return Ok(());
                }
            };
            let zone = layout::zone(mon.work, slot);
            println!(
                "screen = {}{} work={}",
                mon.device,
                if mon.primary { " (主屏)" } else { " (副屏)" },
                layout::describe(mon.work)
            );
            println!("zone[{}] = {}", slot.as_str(), layout::describe(zone));

            let wins = window::find(&target);
            if wins.is_empty() {
                println!("没找到匹配「{target}」的可见窗口（--windows 可先看列表）");
                return Ok(());
            }
            for w in &wins {
                println!(
                    "→ pid={} {} 「{}」 before={} dpi_ctx={}",
                    w.pid,
                    w.exe,
                    w.title.chars().take(40).collect::<String>(),
                    layout::describe(w.rect),
                    window::awareness_raw(w.hwnd)
                );
                // 提权目标：普通权限直接 SetWindowPos 会被 UIPI 拒绝，改走按需提权副本
                if w.elevated && !window::self_elevated() {
                    println!("  （目标提权，改走管理员授权）");
                    match elevate::place_via_uac(w.hwnd.0 as isize, mon.index, slot.as_str()) {
                        elevate::Outcome::Ok => {
                            let after = window::visible_rect(w.hwnd);
                            println!("  placed -> {}  OK(via elevate)", layout::describe(after));
                        }
                        elevate::Outcome::Cancelled => println!("  failed: 已取消管理员授权"),
                        elevate::Outcome::Failed(msg) => println!("  failed: {msg}"),
                    }
                    continue;
                }
                match window::place(w, zone, slot == layout::Slot::Full, mon.dpi) {
                    Ok((_, after)) => {
                        let verdict = if slot == layout::Slot::Full {
                            // 最大化后矩形会比屏幕大一圈（DWM 不可见边框），所以判据是
                            // "已最大化 + 窗口中心落在目标屏内"，不是矩形完全包含
                            let cx = (after.left + after.right) / 2;
                            let cy = (after.top + after.bottom) / 2;
                            let inside = cx >= mon.full.left
                                && cx < mon.full.right
                                && cy >= mon.full.top
                                && cy < mon.full.bottom;
                            if inside && window::is_zoomed(w.hwnd) {
                                "OK(最大化在目标屏)"
                            } else if inside {
                                "WARN(未最大化)"
                            } else {
                                "MISMATCH(不在目标屏)"
                            }
                        } else {
                            let d = (after.left - zone.left).abs()
                                + (after.top - zone.top).abs()
                                + ((after.right - after.left) - (zone.right - zone.left)).abs()
                                + ((after.bottom - after.top) - (zone.bottom - zone.top)).abs();
                            if d <= 4 { "OK" } else { "MISMATCH" }
                        };
                        println!("  placed -> {}  {verdict}", layout::describe(after));
                    }
                    Err(e) => println!("  failed: {e}"),
                }
            }
            return Ok(());
        }
        Some("--picker") => {
            // 开发/自测入口：绕过热键直接把选择层摊开，方便截图和手动点。
            // 铺哪块屏跟真实流程一致 —— 光标在哪块屏就铺满哪块。
            //
            // `--picker --acrylic` 是亚克力 A/B 度量用的：
            //   $env:SLINT_BACKEND='winit-femtovg'; Multipane.exe --picker --acrylic
            // 亚克力要求 alpha 表面，软件渲染器给不出，所以必须一起换渲染器；
            // 两个变量各自贡献多少内存，靠"只换渲染器"和"换渲染器+亚克力"两次测量拆开。
            screen::make_dpi_aware();
            let acrylic = args.iter().any(|a| a == "--acrylic");
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            if acrylic {
                p.set_acrylic(true);
            }
            panel::picker_open(&p, &st);
            if acrylic {
                let hwnd = {
                    let raw = st.hwnd.load(std::sync::atomic::Ordering::Relaxed);
                    if raw != 0 {
                        Ok(windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void))
                    } else if let Some(h) = window::slint_window_hwnd(&p.window()) {
                        Ok(h)
                    } else {
                        // 标题 + pid 双条件，同标题的另一个实例不会被误抓
                        window::find_own_window(panel::PICKER_TITLE).ok_or(())
                    }
                };
                match hwnd {
                    Ok(h) => println!("亚克力 = {}", window::apply_backdrop(h, 3)),
                    Err(_) => println!("亚克力 = 拿不到窗口句柄"),
                }
            }
            println!("选择层已打开，Ctrl+C 退出");
            slint::run_event_loop()?;
            return Ok(());
        }
        Some("--picker-test") => {
            // 自动化自检：不弹窗、不点界面，走"枚举 → 抓图 → 按区域摆放"整条链路
            screen::make_dpi_aware();
            println!("displays: {}", display::describe_all());
            // 首帧成本对比：唤起时只做「枚举」（list_targets），缩略图随后分帧补。
            // 这两个数的差就是 v0.4.2 从热键按下到界面出现所省掉的等待。
            let t0 = std::time::Instant::now();
            let listed = picker::list_targets(panel::PICKER_PAGE_SIZE).len();
            println!("仅枚举 {listed} 个窗口：{} ms", t0.elapsed().as_millis());
            let t1 = std::time::Instant::now();
            let cards = picker::collect(panel::PICKER_PAGE_SIZE);
            println!(
                "枚举+抓图 {} 张：{} ms",
                cards.len(),
                t1.elapsed().as_millis()
            );
            println!("可摆放窗口 {} 个", cards.len());
            for (i, c) in cards.iter().enumerate() {
                let thumb = match &c.thumb {
                    Some(b) => format!("{}x{}", b.width(), b.height()),
                    None => "无".into(),
                };
                println!(
                    "  [{i}] {} pid={} 缩略图={thumb} 「{}」",
                    if c.info.exe.is_empty() { "?" } else { c.info.exe.as_str() },
                    c.info.pid,
                    c.info.title
                );
            }
            let Some(_) = cards.first() else {
                println!("没有可摆放的窗口，换个有窗口的场景再试");
                return Ok(());
            };
            // 默认选第一个非提权窗口（提权窗口普通权限摆不动，测不到几何）；
            // 也可在命令后指定 exe 名，如 `--picker-test notepad.exe`，避免动到日常窗口。
            let want = args.get(1).cloned();
            let target_idx = match &want {
                Some(exe) => cards
                    .iter()
                    .position(|c| c.info.exe.eq_ignore_ascii_case(exe))
                    .unwrap_or(0),
                None => cards.iter().position(|c| !c.info.elevated).unwrap_or(0),
            };
            println!(
                "摆放目标: 卡片[{target_idx}] {}「{}」",
                cards[target_idx].info.exe, cards[target_idx].info.title
            );
            let st = Rc::new(panel::PickerState::new());
            *st.targets.borrow_mut() = cards.iter().map(|c| c.info.clone()).collect();
            st.open.set(true);
            let p = PickerWindow::new()?;
            panel::wire_picker(&p, st.clone());

            // 0) 区域表：按显示器方向生成（横屏左/右、竖屏上/下，主副屏各一组）
            let actions = panel::build_zone_actions();
            let rows = panel::zone_rows_of(&actions);
            println!(
                "区域表 {} 行：{}",
                rows.len(),
                rows.iter()
                    .map(|r| format!("[{}, {}, {}]", r.l0, r.l1, r.l2))
                    .collect::<Vec<_>>()
                    .join(" | ")
            );
            st.set_zone_actions(actions.clone());
            st.reset();

            // 1) 区域齐套：主屏两半 + 每块副屏至少一个区。前几次必须不收起，最后一块才该收起
            let mut required: Vec<i32> = Vec::new();
            for (base, act) in actions.iter().enumerate().step_by(3) {
                if act.primary {
                    required.push(base as i32 + 1);
                    required.push(base as i32 + 2);
                } else {
                    required.push(base as i32);
                }
            }
            for (k, zi) in required.iter().enumerate() {
                panel::picker_place(&p, &st, target_idx, *zi);
                println!(
                    "[区域 {zi} {}] done={} 进度={} | {} | 出错={}",
                    actions.get(*zi as usize).map(|a| a.label.as_str()).unwrap_or("?"),
                    st.picker_done(),
                    st.zones_done(),
                    p.get_status(),
                    p.get_status_error()
                );
                if k + 1 < required.len() {
                    // 只打印，不做强断言：候选窗口不足 3 个时"全部摆过"本来就该提前收起
                }
            }
            // 2) 点卡片本体 = 主屏全屏：走 Slint 回调而不是直接调 picker_place，
            //    确认 UI 那根线和 Rust 这头的默认区域号对得上
            st.reset();
            p.invoke_pick_default(target_idx as i32);
            let def = st.default_zone() as usize;
            println!(
                "[点卡片] done={} 主屏全屏(zone {def})={} | {}",
                st.picker_done(),
                st.zones.borrow().get(def).copied().unwrap_or(false),
                p.get_status()
            );
            // 3) 三个不同窗口都点"卡片本体"（都是主屏全屏，区域齐套没动）
            //    也该收起：用户说的是"分配三个窗口"，不是"填满所有格子"。
            //    会真的挪动别人的窗口，所以必须加 `--multi` 才跑（默认只动指定测试窗口）。
            st.reset();
            let plain: Vec<usize> = cards
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.info.elevated)
                .map(|(i, _)| i)
                .collect();
            if !args.iter().any(|a| a == "--multi") {
                println!("[三个不同窗口] 未加 --multi，跳过（避免挪动日常窗口）");
            } else if plain.len() >= 3 {
                for i in &plain[..3] {
                    p.invoke_pick_default(*i as i32);
                }
                println!(
                    "[三个不同窗口] 进度={} placed={} done={}（应 true）| {}",
                    st.zones_done(),
                    st.placed.borrow().len(),
                    st.picker_done(),
                    p.get_status()
                );
            } else {
                println!("[三个不同窗口] 非提权候选不足 3 个（{}），这一项跳过", plain.len());
            }
            let _ = p.hide();
            return Ok(());
        }
        Some("--hotkey-check") => {
            // 只验证"这个组合能不能被系统接受"，不启动界面
            let text = args.get(1).cloned().unwrap_or_else(|| "Ctrl+Alt+Space".into());
            let combo = match hotkey::Combo::parse(&text) {
                Ok(c) => c,
                Err(e) => {
                    println!("解析失败：{e}");
                    return Ok(());
                }
            };
            let (_h, res) = hotkey::start(combo, Box::new(|| {}));
            match res {
                Ok(()) => println!("{} 注册成功", combo.label()),
                Err(e) => println!("{} 注册失败：{e}", combo.label()),
            }
            return Ok(());
        }
        Some("--hotkey-swap-check") => {
            // 验证"改键失败不会把能用的热键弄丢"：先用 Ctrl+Alt+Space 注册成功，
            // 再在**本进程内**用另一个 ID 占住 Ctrl+Alt+S 模拟"被别的程序占了"，
            // 然后尝试改成它 —— 必须失败，且原来的 Space 仍然有效（fire 还能响）。
            let base = hotkey::Combo::parse("Ctrl+Alt+Space")?;
            let taken = hotkey::Combo::parse("Ctrl+Alt+S")?;
            // 不用 Ctrl+Alt+Q：部分机器上会被输入法/聊天软件占住，导致自检误报
            let free = hotkey::Combo::parse("Ctrl+Alt+J")?;

            let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let f = fired.clone();
            let (h, first) = hotkey::start(
                base,
                Box::new(move || {
                    f.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }),
            );
            println!("① 首注册 {} -> {}", base.label(), if first.is_ok() { "成功" } else { "失败" });

            // 本进程另起一个 ID 占住 S，等价于别的程序占用
            let taken_vk = match taken.key {
                hotkey::Key::Vk(vk) => vk,
                _ => unreachable!("测试组合是键盘键"),
            };
            let squatter = unsafe {
                windows::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey(
                    None,
                    0x5CF,
                    windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS(
                        taken.mods | windows::Win32::UI::Input::KeyboardAndMouse::MOD_NOREPEAT.0,
                    ),
                    taken_vk,
                )
            };
            println!("② 模拟占用 {} -> {}", taken.label(), if squatter.is_ok() { "已占住" } else { "占用失败" });

            let r = h.set(taken);
            println!("③ 改成被占用的 {} -> {}（应为失败）", taken.label(), if r.is_err() { "失败 ✓" } else { "意外成功 ✗" });
            println!("④ held() = {}（应为 true，原热键仍在）", h.held());

            h.fire_for_test();
            std::thread::sleep(Duration::from_millis(120));
            let n = fired.load(std::sync::atomic::Ordering::Relaxed);
            println!("⑤ 原热键仍能触发 -> {} 次（应 ≥1）", n);

            if squatter.is_ok() {
                unsafe {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(None, 0x5CF);
                }
            }
            let r2 = h.set(free);
            println!("⑥ 改成空闲的 {} -> {}", free.label(), if r2.is_ok() { "成功 ✓" } else { "失败 ✗" });

            let verdict = first.is_ok() && r.is_err() && h.held() && n >= 1 && r2.is_ok();
            println!("VERDICT {}", if verdict { "PASS" } else { "FAIL" });
            return Ok(());
        }
        Some("--e2e-record") => {
            // 端到端自检：临时钩子录制快捷键（键盘组合 / 鼠标侧键 / 中键校验 / Esc 取消），
            // 录制后自动应用并验证新热键真的能触发；同时验证录制期间暂停触发。
            use std::sync::atomic::{AtomicUsize, Ordering as AOrd};
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                keybd_event, mouse_event, KEYBD_EVENT_FLAGS, MOUSEEVENTF_MIDDLEDOWN,
                MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
            };

            let fired = std::sync::Arc::new(AtomicUsize::new(0));
            let f = fired.clone();
            let base = hotkey::Combo::parse("Ctrl+Alt+Space")?;
            let (h, first) = hotkey::start(
                base,
                Box::new(move || {
                    f.fetch_add(1, AOrd::Relaxed);
                }),
            );
            println!("① 热键线程启动 -> {}", if first.is_ok() { "成功" } else { "失败" });

            let wait_fire = |before: usize, ms: u64| -> usize {
                let mut waited = 0;
                while waited < ms {
                    std::thread::sleep(Duration::from_millis(40));
                    waited += 40;
                    let now = fired.load(AOrd::Relaxed);
                    if now > before {
                        return now - before;
                    }
                }
                0
            };

            let record = |inject: Box<dyn FnOnce() + Send>| -> hotkey_record::RecordEnd {
                let (tx, rx) = std::sync::mpsc::channel();
                // 上一轮录制线程退出是异步的：短暂重试，避免自检里撞上"已经在录制中"
                let mut rec = None;
                for _ in 0..20 {
                    match hotkey_record::start({
                        let tx = tx.clone();
                        move |end| {
                            let _ = tx.send(end);
                        }
                    }) {
                        Ok(r) => {
                            rec = Some(r);
                            break;
                        }
                        Err(e) if e == "已经在录制中" => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        Err(e) => return hotkey_record::RecordEnd::Error(e),
                    }
                }
                let rec = match rec {
                    Some(r) => r,
                    None => return hotkey_record::RecordEnd::Error("录制线程未退出".into()),
                };
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    inject();
                    std::thread::sleep(Duration::from_millis(100));
                });
                let end = rx
                    .recv_timeout(Duration::from_millis(3000))
                    .unwrap_or(hotkey_record::RecordEnd::Cancelled);
                drop(rec);
                end
            };

            let ctrl_alt_s = || unsafe {
                keybd_event(0x11, 0, KEYBD_EVENT_FLAGS(0), 0);
                keybd_event(0x12, 0, KEYBD_EVENT_FLAGS(0), 0);
                keybd_event(0x53, 0, KEYBD_EVENT_FLAGS(0), 0);
                std::thread::sleep(Duration::from_millis(30));
                keybd_event(0x53, 0, KEYBD_EVENT_FLAGS(2), 0);
                keybd_event(0x12, 0, KEYBD_EVENT_FLAGS(2), 0);
                keybd_event(0x11, 0, KEYBD_EVENT_FLAGS(2), 0);
            };
            let x1 = || unsafe {
                mouse_event(MOUSEEVENTF_XDOWN, 0, 0, 1, 0);
                std::thread::sleep(Duration::from_millis(30));
                mouse_event(MOUSEEVENTF_XUP, 0, 0, 1, 0);
            };

            let mut ok = true;

            // 1) 录制键盘组合 Ctrl+Alt+S → 自动应用 → 按新热键触发
            let end = record(Box::new(ctrl_alt_s));
            let got_kb = matches!(&end, hotkey_record::RecordEnd::Captured(c) if c.label() == "Ctrl+Alt+S");
            println!("② 录制键盘组合 -> {:?} {}", end, if got_kb { "✓" } else { "✗" });
            ok &= got_kb;
            if let hotkey_record::RecordEnd::Captured(c) = end {
                let a = h.set(c);
                println!("③ 应用 Ctrl+Alt+S -> {}", if a.is_ok() { "成功 ✓" } else { "失败 ✗" });
                ok &= a.is_ok();
                let before = fired.load(AOrd::Relaxed);
                ctrl_alt_s();
                let n = wait_fire(before, 900);
                println!("④ 按 Ctrl+Alt+S 触发 -> {} 次（应 1）", n);
                ok &= n >= 1;
            } else {
                ok = false;
            }

            // 2) 录制期间暂停：按当前热键不触发；恢复后正常
            h.pause();
            let before = fired.load(AOrd::Relaxed);
            ctrl_alt_s();
            let n_paused = wait_fire(before, 500);
            h.resume();
            println!("⑤ 暂停期间按热键触发 -> {} 次（应 0）", n_paused);
            ok &= n_paused == 0;

            // 3) 录制鼠标侧键一（单按，无需修饰键）→ 自动应用 → 按侧键触发
            let end = record(Box::new(x1));
            let got_m = matches!(&end, hotkey_record::RecordEnd::Captured(c) if c.label() == "Mouse4");
            println!("⑥ 录制鼠标侧键一 -> {:?} {}", end, if got_m { "✓" } else { "✗" });
            ok &= got_m;
            if let hotkey_record::RecordEnd::Captured(c) = end {
                let a = h.set(c);
                println!("⑦ 应用 Mouse4 -> {}", if a.is_ok() { "成功 ✓" } else { "失败 ✗" });
                ok &= a.is_ok();
                let before = fired.load(AOrd::Relaxed);
                x1();
                let n = wait_fire(before, 900);
                println!("⑧ 按侧键一触发 -> {} 次（应 1）", n);
                ok &= n >= 1;
            } else {
                ok = false;
            }

            // 4) Esc 取消
            let end = record(Box::new(|| unsafe {
                keybd_event(0x1B, 0, KEYBD_EVENT_FLAGS(0), 0);
                std::thread::sleep(Duration::from_millis(30));
                keybd_event(0x1B, 0, KEYBD_EVENT_FLAGS(2), 0);
            }));
            let got_cancel = matches!(&end, hotkey_record::RecordEnd::Cancelled);
            println!("⑨ 按 Esc 取消 -> {:?} {}", end, if got_cancel { "✓" } else { "✗" });
            ok &= got_cancel;

            // 5) 中键不带修饰键 → 应给出错误提示
            let end = record(Box::new(|| unsafe {
                mouse_event(MOUSEEVENTF_MIDDLEDOWN, 0, 0, 0, 0);
                std::thread::sleep(Duration::from_millis(30));
                mouse_event(MOUSEEVENTF_MIDDLEUP, 0, 0, 0, 0);
            }));
            let got_err = matches!(&end, hotkey_record::RecordEnd::Error(_));
            println!("⑩ 单按中键 -> {:?} {}", end, if got_err { "✓" } else { "✗" });
            ok &= got_err;

            // 6) Ctrl+中键 → 合法组合
            let end = record(Box::new(|| unsafe {
                keybd_event(0x11, 0, KEYBD_EVENT_FLAGS(0), 0);
                std::thread::sleep(Duration::from_millis(30));
                mouse_event(MOUSEEVENTF_MIDDLEDOWN, 0, 0, 0, 0);
                std::thread::sleep(Duration::from_millis(30));
                mouse_event(MOUSEEVENTF_MIDDLEUP, 0, 0, 0, 0);
                keybd_event(0x11, 0, KEYBD_EVENT_FLAGS(2), 0);
            }));
            let got_mid = matches!(&end, hotkey_record::RecordEnd::Captured(c) if c.label() == "Ctrl+Middle");
            println!("⑪ 录制 Ctrl+中键 -> {:?} {}", end, if got_mid { "✓" } else { "✗" });
            ok &= got_mid;

            println!("VERDICT {}", if ok { "PASS" } else { "FAIL" });
            return Ok(());
        }
        Some("--e2e-close") => {
            // 卡片关闭自检：起一个一次性的演示窗口（PowerShell WinForms，独立进程）→
            // 打开选择层 → 点它卡片右上角 × → 确认窗口消失、卡片被移除、总数与状态栏同步。
            // 只操作自己起的演示窗口，不碰用户已打开的其它程序。
            use std::os::windows::process::CommandExt;
            screen::make_dpi_aware();
            const DEMO_TITLE: &str = "Multipane关闭自检";
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $f = New-Object System.Windows.Forms.Form; \
                 $f.Text = '{DEMO_TITLE}'; \
                 $f.StartPosition = 'Manual'; \
                 $f.Location = New-Object System.Drawing.Point(120, 120); \
                 $f.Width = 380; $f.Height = 240; \
                 $null = $f.ShowDialog()"
            );
            let mut demo = match std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-STA", "-Command", script.as_str()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    println!("FAIL: 启动演示窗口失败: {e}");
                    println!("VERDICT FAIL");
                    return Ok(());
                }
            };
            let mut ready = false;
            for _ in 0..60 {
                std::thread::sleep(Duration::from_millis(150));
                if window::list().iter().any(|w| w.title == DEMO_TITLE) {
                    ready = true;
                    break;
                }
            }
            println!("演示窗口就绪={ready}");
            if !ready {
                let _ = demo.kill();
                let _ = demo.wait();
                println!("VERDICT FAIL");
                return Ok(());
            }

            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            panel::picker_open(&p, &st);

            let phase = Rc::new(Cell::new(0u32)); // 0 = 找卡，1 = 等关闭结果
            let tick = Rc::new(Cell::new(0u32));
            let total_before = Rc::new(Cell::new(0i32));
            let cards_before = Rc::new(Cell::new(0usize));
            let timer = Rc::new(slint::Timer::default());
            let p_w = p.as_weak();
            let st_c = st.clone();
            {
                let timer_c = timer.clone();
                let phase_c = phase.clone();
                let tick_c = tick.clone();
                let total_c = total_before.clone();
                let cards_c = cards_before.clone();
                let mut demo_c = demo;
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(250),
                    move || {
                        let Some(g) = p_w.upgrade() else {
                            timer_c.stop();
                            let _ = slint::quit_event_loop();
                            return;
                        };
                        match phase_c.get() {
                            0 => {
                                let cards = g.get_cards();
                                let found = (0..cards.row_count()).find_map(|i| {
                                    cards
                                        .row_data(i)
                                        .filter(|c| c.title == DEMO_TITLE)
                                        .map(|_| i as i32)
                                });
                                if let Some(i) = found {
                                    total_c.set(g.get_total_windows());
                                    cards_c.set(cards.row_count());
                                    println!(
                                        "定位到演示卡片 idx={i}（当前页 {} 张 / 共 {} 个窗口），触发 ×",
                                        cards.row_count(),
                                        g.get_total_windows()
                                    );
                                    g.invoke_close_card(i);
                                    phase_c.set(1);
                                } else {
                                    let t = tick_c.get();
                                    if t >= 5 {
                                        println!("FAIL: 选择层里没找到演示窗口卡片");
                                        println!("VERDICT FAIL");
                                        let _ = demo_c.kill();
                                        timer_c.stop();
                                        let _ = slint::quit_event_loop();
                                        return;
                                    }
                                    tick_c.set(t + 1);
                                    g.invoke_page_step(1);
                                }
                            }
                            _ => {
                                let t = tick_c.get();
                                tick_c.set(t + 1);
                                // 复核节奏 200+350+400=950ms，1.5s 后取结果
                                if t < 6 {
                                    return;
                                }
                                let window_gone = !window::list().iter().any(|w| w.title == DEMO_TITLE);
                                let cards_now = g.get_cards().row_count();
                                let total_now = g.get_total_windows();
                                let status = g.get_status().to_string();
                                let exited = matches!(demo_c.try_wait(), Ok(Some(_)));
                                let pass = window_gone
                                    && cards_now == cards_c.get() - 1
                                    && total_now == total_c.get() - 1
                                    && status.contains("已关闭")
                                    && exited;
                                println!(
                                    "演示窗口消失={window_gone} 进程退出={exited} 卡片 {}→{} 总数 {}→{} 状态=「{}」",
                                    cards_c.get(),
                                    cards_now,
                                    total_c.get(),
                                    total_now,
                                    status
                                );
                                println!("VERDICT {}", if pass { "PASS" } else { "FAIL" });
                                let _ = demo_c.kill();
                                panel::picker_hide(&g, &st_c);
                                timer_c.stop();
                                let _ = slint::quit_event_loop();
                            }
                        }
                    },
                );
            }
            let _ = slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--e2e-kill") => {
            // 结束进程自检：起一次性演示窗口 → 选择层里对它依次验证
            // ① 保护名单：explorer.exe 的伪造 WinInfo 被直接拒绝（不弹确认、不结束）；
            // ② 请求确认 → 确认层出现 → 取消 → 进程仍活着、确认层收起；
            // ③ 再次请求确认 → 点「结束进程」→ 进程退出、卡片移除、总数与状态同步。
            use std::os::windows::process::CommandExt;
            screen::make_dpi_aware();
            const DEMO_TITLE: &str = "Multipane结束自检";
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $f = New-Object System.Windows.Forms.Form; \
                 $f.Text = '{DEMO_TITLE}'; \
                 $f.StartPosition = 'Manual'; \
                 $f.Location = New-Object System.Drawing.Point(160, 160); \
                 $f.Width = 380; $f.Height = 240; \
                 $null = $f.ShowDialog()"
            );
            let mut demo = match std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-STA", "-Command", script.as_str()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    println!("FAIL: 启动演示窗口失败: {e}");
                    println!("VERDICT FAIL");
                    return Ok(());
                }
            };
            let mut ready = false;
            let mut demo_hwnd = None;
            for _ in 0..60 {
                std::thread::sleep(Duration::from_millis(150));
                if let Some(w) = window::list().into_iter().find(|w| w.title == DEMO_TITLE) {
                    demo_hwnd = Some(w.hwnd);
                    ready = true;
                    break;
                }
            }
            println!("演示窗口就绪={ready}");
            if !ready {
                let _ = demo.kill();
                let _ = demo.wait();
                println!("VERDICT FAIL");
                return Ok(());
            }

            // ① 保护名单：伪造 explorer.exe 的 WinInfo，应被直接拒绝且不碰真实资源管理器
            let fake = window::WinInfo {
                hwnd: demo_hwnd.unwrap(),
                pid: 4,
                title: "伪造资源管理器".into(),
                exe: "explorer.exe".into(),
                rect: windows::Win32::Foundation::RECT::default(),
                elevated: false,
                iconic: false,
            };
            let blocked = window::kill_blocked_reason(&fake).is_some();
            let kill_err = window::kill_process(&fake).is_err();
            println!("保护名单拒绝={blocked} kill_process 拒绝={kill_err}");

            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            panel::picker_open(&p, &st);

            let phase = Rc::new(Cell::new(0u32)); // 0 找卡 / 1 校验确认-取消-再确认 / 2 等结果
            let tick = Rc::new(Cell::new(0u32));
            let total_before = Rc::new(Cell::new(0i32));
            let cards_before = Rc::new(Cell::new(0usize));
            let cancel_ok = Rc::new(Cell::new(false));
            let timer = Rc::new(slint::Timer::default());
            let p_w = p.as_weak();
            let st_c = st.clone();
            {
                let timer_c = timer.clone();
                let phase_c = phase.clone();
                let tick_c = tick.clone();
                let total_c = total_before.clone();
                let cards_c = cards_before.clone();
                let cancel_c = cancel_ok.clone();
                let mut demo_c = demo;
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(250),
                    move || {
                        let Some(g) = p_w.upgrade() else {
                            timer_c.stop();
                            let _ = slint::quit_event_loop();
                            return;
                        };
                        match phase_c.get() {
                            0 => {
                                let cards = g.get_cards();
                                let found = (0..cards.row_count()).find_map(|i| {
                                    cards
                                        .row_data(i)
                                        .filter(|c| c.title == DEMO_TITLE)
                                        .map(|_| i as i32)
                                });
                                if let Some(i) = found {
                                    total_c.set(g.get_total_windows());
                                    cards_c.set(cards.row_count());
                                    println!(
                                        "定位到演示卡片 idx={i}（当前页 {} 张 / 共 {} 个窗口），请求结束确认",
                                        cards.row_count(),
                                        g.get_total_windows()
                                    );
                                    g.invoke_ask_kill(i);
                                    let opened = g.get_confirm_index() == i;
                                    println!("确认层打开={opened} confirm_index={}", g.get_confirm_index());
                                    g.invoke_kill_cancel();
                                    let closed = g.get_confirm_index() == -1;
                                    let still_alive = matches!(demo_c.try_wait(), Ok(None));
                                    cancel_c.set(opened && closed && still_alive);
                                    println!(
                                        "取消确认：确认层收起={closed} 进程仍存活={still_alive}"
                                    );
                                    // 取消后再走一遍完整确认
                                    g.invoke_ask_kill(i);
                                    g.invoke_kill_confirm(i);
                                    phase_c.set(1);
                                } else {
                                    let t = tick_c.get();
                                    if t >= 5 {
                                        println!("FAIL: 选择层里没找到演示窗口卡片");
                                        println!("VERDICT FAIL");
                                        let _ = demo_c.kill();
                                        timer_c.stop();
                                        let _ = slint::quit_event_loop();
                                        return;
                                    }
                                    tick_c.set(t + 1);
                                    g.invoke_page_step(1);
                                }
                            }
                            _ => {
                                let t = tick_c.get();
                                tick_c.set(t + 1);
                                if t < 6 {
                                    return;
                                }
                                let window_gone = !window::list().iter().any(|w| w.title == DEMO_TITLE);
                                let cards_now = g.get_cards().row_count();
                                let total_now = g.get_total_windows();
                                let status = g.get_status().to_string();
                                let exited = matches!(demo_c.try_wait(), Ok(Some(_)));
                                let confirm_closed = g.get_confirm_index() == -1;
                                let pass = blocked
                                    && kill_err
                                    && cancel_c.get()
                                    && window_gone
                                    && exited
                                    && cards_now == cards_c.get() - 1
                                    && total_now == total_c.get() - 1
                                    && status.contains("已结束")
                                    && confirm_closed;
                                println!(
                                    "演示窗口消失={window_gone} 进程退出={exited} 卡片 {}→{} 总数 {}→{} 确认层收起={confirm_closed} 状态=「{}」",
                                    cards_c.get(),
                                    cards_now,
                                    total_c.get(),
                                    total_now,
                                    status
                                );
                                println!("VERDICT {}", if pass { "PASS" } else { "FAIL" });
                                let _ = demo_c.kill();
                                panel::picker_hide(&g, &st_c);
                                timer_c.stop();
                                let _ = slint::quit_event_loop();
                            }
                        }
                    },
                );
            }
            let _ = slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--e2e-close-elevated") => {
            // 提权窗口关闭自检：用管理员身份起系统自带的字符映射表（charmap.exe）当演示窗口 →
            // ① 先确认普通权限直接 PostMessage 关不掉（UIPI 静默丢弃，窗口仍在）
            // ② 再走选择层 ×：经 --elevated-close 高权限副本关闭，卡片与总数同步移除。
            // 只操作自己起的演示窗口，不碰用户已打开的程序。
            // 注意：开着 UAC 提示的机器上，启动演示窗口与副本时会弹授权确认，需要点"是"。
            use windows::Win32::Foundation::{CloseHandle, GetLastError};
            use windows::Win32::System::Threading::{GetProcessId, WaitForSingleObject};
            use windows::Win32::UI::Shell::{
                SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
            };
            use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
            use windows::core::{HSTRING, PCWSTR};

            fn shell_runas(
                exe: &str,
                params: &str,
                show: bool,
            ) -> Result<(windows::Win32::Foundation::HANDLE, u32), String> {
                let file_h = HSTRING::from(exe);
                let verb_h = HSTRING::from("runas");
                let params_h = HSTRING::from(params);
                let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
                info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
                info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
                info.lpVerb = PCWSTR(verb_h.as_ptr());
                info.lpFile = PCWSTR(file_h.as_ptr());
                if !params.is_empty() {
                    info.lpParameters = PCWSTR(params_h.as_ptr());
                }
                info.lpDirectory = PCWSTR::null();
                info.nShow = if show { SW_SHOWNORMAL.0 } else { SW_HIDE.0 };
                if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
                    let code = unsafe { GetLastError() };
                    return Err(format!("runas 启动失败（错误 {} / {}）", code.0, e.code().0));
                }
                let proc = info.hProcess;
                if proc.is_invalid() {
                    return Err("系统没有返回进程句柄".into());
                }
                let pid = unsafe { GetProcessId(proc) };
                Ok((proc, pid))
            }

            screen::make_dpi_aware();
            let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            let charmap = format!("{sysroot}\\System32\\charmap.exe");
            let (demo_proc, demo_pid) = match shell_runas(&charmap, "", true) {
                Ok(v) => v,
                Err(e) => {
                    println!("FAIL: 起提权演示窗口失败: {e}");
                    println!("VERDICT FAIL");
                    return Ok(());
                }
            };
            println!("提权演示进程 pid={demo_pid}");
            let mut found = None;
            for _ in 0..80 {
                std::thread::sleep(Duration::from_millis(150));
                if let Some(w) = window::list().into_iter().find(|w| w.pid == demo_pid) {
                    found = Some(w);
                    break;
                }
            }
            let Some(tw) = found else {
                println!("FAIL: 没等到提权演示窗口出现");
                println!("VERDICT FAIL");
                let _ = shell_runas(
                    &format!("{sysroot}\\System32\\taskkill.exe"),
                    &format!("/PID {demo_pid} /F"),
                    false,
                );
                unsafe { let _ = CloseHandle(demo_proc); }
                return Ok(());
            };
            println!(
                "演示窗口「{}」exe={} elevated={}",
                tw.title, tw.exe, tw.elevated
            );
            if !tw.elevated {
                println!("FAIL: 演示窗口没有处于提权状态，测试前提不成立");
                println!("VERDICT FAIL");
                let _ = shell_runas(
                    &format!("{sysroot}\\System32\\taskkill.exe"),
                    &format!("/PID {demo_pid} /F"),
                    false,
                );
                unsafe { let _ = CloseHandle(demo_proc); }
                return Ok(());
            }

            // ① 普通权限直发：WM_CLOSE 被 UIPI 静默丢弃（调用可能返回成功但窗口不消失）
            let direct_ok = window::request_close(tw.hwnd).is_ok();
            std::thread::sleep(Duration::from_millis(600));
            let survives = window::alive(tw.hwnd) && !window::close_finished(tw.hwnd);
            println!("普通权限直发 WM_CLOSE：调用返回ok={direct_ok}，600ms 后窗口仍在={survives}");

            // ② 走选择层 × → --elevated-close 高权限副本
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            panel::picker_open(&p, &st);

            let phase = Rc::new(Cell::new(0u32)); // 0 = 找卡，1 = 等关闭结果
            let tick = Rc::new(Cell::new(0u32));
            let total_before = Rc::new(Cell::new(0i32));
            let cards_before = Rc::new(Cell::new(0usize));
            let title_c = tw.title.clone();
            let timer = Rc::new(slint::Timer::default());
            let p_w = p.as_weak();
            let st_c = st.clone();
            {
                let timer_c = timer.clone();
                let phase_c = phase.clone();
                let tick_c = tick.clone();
                let total_c = total_before.clone();
                let cards_c = cards_before.clone();
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(250),
                    move || {
                        let Some(g) = p_w.upgrade() else {
                            timer_c.stop();
                            let _ = slint::quit_event_loop();
                            return;
                        };
                        match phase_c.get() {
                            0 => {
                                let cards = g.get_cards();
                                let found = (0..cards.row_count()).find_map(|i| {
                                    cards
                                        .row_data(i)
                                        .filter(|c| c.title == title_c)
                                        .map(|_| i as i32)
                                });
                                if let Some(i) = found {
                                    total_c.set(g.get_total_windows());
                                    cards_c.set(cards.row_count());
                                    println!(
                                        "定位到提权演示卡片 idx={i}（当前页 {} 张 / 共 {} 个窗口），触发 ×",
                                        cards.row_count(),
                                        g.get_total_windows()
                                    );
                                    g.invoke_close_card(i);
                                    phase_c.set(1);
                                } else {
                                    let t = tick_c.get();
                                    if t >= 5 {
                                        println!("FAIL: 选择层里没找到提权演示窗口卡片");
                                        println!("VERDICT FAIL");
                                        timer_c.stop();
                                        let _ = slint::quit_event_loop();
                                        return;
                                    }
                                    tick_c.set(t + 1);
                                    g.invoke_page_step(1);
                                }
                            }
                            _ => {
                                let t = tick_c.get();
                                tick_c.set(t + 1);
                                // 授权副本启动 + 200+350+400ms 复核，留到 6s 上限
                                if t < 24 && !g.get_status().contains("已关闭") {
                                    return;
                                }
                                let window_gone =
                                    !window::list().iter().any(|w| w.pid == demo_pid);
                                let cards_now = g.get_cards().row_count();
                                let total_now = g.get_total_windows();
                                let status = g.get_status().to_string();
                                let status_err = g.get_status_error();
                                let exited = unsafe { WaitForSingleObject(demo_proc, 0).0 == 0 };
                                let pass = window_gone
                                    && exited
                                    && survives
                                    && cards_now == cards_c.get() - 1
                                    && total_now == total_c.get() - 1
                                    && status.contains("已关闭")
                                    && !status_err;
                                println!(
                                    "窗口消失={window_gone} 进程退出={exited} 卡片 {}→{} 总数 {}→{} 错误态={status_err} 状态=「{}」",
                                    cards_c.get(),
                                    cards_now,
                                    total_c.get(),
                                    total_now,
                                    status
                                );
                                println!("VERDICT {}", if pass { "PASS" } else { "FAIL" });
                                if !exited {
                                    let _ = shell_runas(
                                        &format!("{sysroot}\\System32\\taskkill.exe"),
                                        &format!("/PID {demo_pid} /F"),
                                        false,
                                    );
                                }
                                unsafe { let _ = CloseHandle(demo_proc); }
                                panel::picker_hide(&g, &st_c);
                                timer_c.stop();
                                let _ = slint::quit_event_loop();
                            }
                        }
                    },
                );
            }
            let _ = slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--e2e-hover") => {
            // 悬停浮层自检：打开选择层 → 切到第 2 张卡 → 截图确认只有高亮卡显示区域浮层。
            // 只改 Slint 的 selected 属性，不碰真实鼠标和任何窗口位置。
            screen::make_dpi_aware();
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            panel::picker_open(&p, &st);
            let stage = Rc::new(Cell::new(0u32));
            let timer = Rc::new(slint::Timer::default());
            let p_w = p.as_weak();
            let st_c = st.clone();
            {
                let timer_c = timer.clone();
                let stage_c = stage.clone();
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(500),
                    move || {
                        let n = stage_c.get();
                        stage_c.set(n + 1);
                        let Some(g) = p_w.upgrade() else {
                            timer_c.stop();
                            let _ = slint::quit_event_loop();
                            return;
                        };
                        match n {
                            0 => {
                                if g.get_cards().row_count() > 1 {
                                    g.set_selected(1);
                                    println!(
                                        "切换高亮到第 2 张卡：selected={} cards={}",
                                        g.get_selected(),
                                        g.get_cards().row_count()
                                    );
                                } else {
                                    println!(
                                        "候选窗口不足 2 张（{}），浮层只会在首张卡上",
                                        g.get_cards().row_count()
                                    );
                                }
                            }
                            1 => {
                                let out = shot_path("picker-hover.png");
                                match screen::capture_window(panel::PICKER_TITLE, &out) {
                                    Ok((w, h)) => println!("截图 {out} {w}x{h}"),
                                    Err(e) => println!("截图失败: {e}"),
                                }
                                panel::picker_hide(&g, &st_c);
                                timer_c.stop();
                                let _ = slint::quit_event_loop();
                            }
                            _ => timer_c.stop(),
                        }
                    },
                );
            }
            let _ = slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--e2e-motion") => {
            // 动效/圆角/内存自检：打开选择层 → 核对窗口圆角区域 → 静止基线 →
            // 连续快速切换高亮（每 120ms 换一张卡，触发浮层淡入上滑 + 卡片描边渐变，
            // 持续约 3 秒）→ 采样私有内存/工作集峰值与 CPU 时间 → 静置取终值并截图。
            screen::make_dpi_aware();
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            panel::picker_open(&p, &st);

            fn mem_snapshot() -> (f64, f64) {
                use windows::Win32::System::ProcessStatus::{
                    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
                };
                use windows::Win32::System::Threading::GetCurrentProcess;
                unsafe {
                    let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
                    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                    let _ = GetProcessMemoryInfo(
                        GetCurrentProcess(),
                        &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
                        c.cb,
                    );
                    (
                        c.PrivateUsage as f64 / 1_048_576.0,
                        c.WorkingSetSize as f64 / 1_048_576.0,
                    )
                }
            }
            fn cpu_ms() -> f64 {
                use windows::Win32::Foundation::FILETIME;
                use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
                unsafe {
                    let mut c = FILETIME::default();
                    let mut e = FILETIME::default();
                    let mut k = FILETIME::default();
                    let mut u = FILETIME::default();
                    if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_ok() {
                        let t = |f: FILETIME| {
                            ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64
                                / 10_000.0
                        };
                        t(k) + t(u)
                    } else {
                        0.0
                    }
                }
            }
            fn region_check(raw: isize) -> (String, bool) {
                use windows::Win32::Foundation::{HWND, RECT};
                use windows::Win32::Graphics::Gdi::{
                    CreateRectRgn, DeleteObject, GetWindowRgn, GetWindowRgnBox, PtInRegion,
                };
                use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
                if raw == 0 {
                    return ("无窗口句柄".into(), false);
                }
                unsafe {
                    let hwnd = HWND(raw as *mut core::ffi::c_void);
                    let mut wr = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut wr);
                    let w = wr.right - wr.left;
                    let h = wr.bottom - wr.top;
                    let temp = CreateRectRgn(0, 0, 0, 0);
                    let kind = GetWindowRgn(hwnd, temp).0;
                    let mut rb = RECT::default();
                    let _ = GetWindowRgnBox(hwnd, &mut rb);
                    // COMPLEXREGION=3；角上 (1,1) 应被圆角裁掉、上边中点与中心应保留
                    let corner_out = !PtInRegion(temp, 1, 1).as_bool();
                    let edge_in = PtInRegion(temp, w / 2, 2).as_bool();
                    let center_in = PtInRegion(temp, w / 2, h / 2).as_bool();
                    let _ = DeleteObject(temp.into());
                    let ok = kind == 3 && corner_out && edge_in && center_in;
                    (
                        format!(
                            "窗口 {w}x{h} 区域 kind={kind} box={}x{} 角(1,1)被裁={corner_out} 上边中点在内={edge_in} 中心在内={center_in}",
                            rb.right - rb.left,
                            rb.bottom - rb.top
                        ),
                        ok,
                    )
                }
            }

            const CYCLE: u32 = 50;
            let p_w = p.as_weak();
            let st_c = st.clone();
            let timer = Rc::new(slint::Timer::default());
            let stage = Rc::new(Cell::new(0u32));
            let base = Rc::new(Cell::new((0.0f64, 0.0f64)));
            let max = Rc::new(Cell::new((0.0f64, 0.0f64)));
            let cpu0 = Rc::new(Cell::new(0.0f64));
            let start = Rc::new(Cell::new(std::time::Instant::now()));
            let region_ok = Rc::new(Cell::new(false));

            slint::Timer::single_shot(Duration::from_millis(3000), {
                let p_w = p_w.clone();
                let st_c = st_c.clone();
                let timer = timer.clone();
                let stage = stage.clone();
                let base = base.clone();
                let max = max.clone();
                let cpu0 = cpu0.clone();
                let start = start.clone();
                let region_ok = region_ok.clone();
                move || {
                    let Some(g) = p_w.upgrade() else {
                        let _ = slint::quit_event_loop();
                        return;
                    };
                    let raw = st_c.hwnd.load(std::sync::atomic::Ordering::Relaxed);
                    let (desc, ok) = region_check(raw);
                    region_ok.set(ok);
                    println!("圆角区域：{desc} -> {}", if ok { "OK" } else { "FAIL" });
                    let cards = g.get_cards();
                    let filled = (0..cards.row_count())
                        .filter(|i| cards.row_data(*i).map(|c| c.has_thumb).unwrap_or(false))
                        .count();
                    let (pv, ws) = mem_snapshot();
                    base.set((pv, ws));
                    max.set((pv, ws));
                    cpu0.set(cpu_ms());
                    start.set(std::time::Instant::now());
                    println!(
                        "静止基线（开启 3s 后，有缩略图 {filled}/{}，其余窗口本身无预览）：私有 {pv:.2} MB / 工作集 {ws:.2} MB",
                        cards.row_count()
                    );
                    println!("开始动效压力：{CYCLE} 次悬停切换 × 120ms（两轮，各 25 次）...");

                    let p_w2 = p_w.clone();
                    let st2 = st_c.clone();
                    let timer_c = timer.clone();
                    let stage_c = stage.clone();
                    let base_c = base.clone();
                    let max_c = max.clone();
                    let cpu0_c = cpu0.clone();
                    let start_c = start.clone();
                    let region_ok_c = region_ok.clone();
                    timer.start(
                        slint::TimerMode::Repeated,
                        Duration::from_millis(120),
                        move || {
                            let Some(g) = p_w2.upgrade() else {
                                timer_c.stop();
                                let _ = slint::quit_event_loop();
                                return;
                            };
                            let n = stage_c.get();
                            if n < CYCLE {
                                let count = g.get_cards().row_count().max(1) as usize;
                                let sel = ((n as usize * 5 + 1) % count) as i32;
                                g.set_selected(sel);
                                let (pv, ws) = mem_snapshot();
                                let (mpv, mws) = max_c.get();
                                max_c.set((mpv.max(pv), mws.max(ws)));
                                stage_c.set(n + 1);
                                // 第一轮 25 次结束时采样一次，看第二轮是否继续上涨（区分一次性缓存与真泄漏）
                                if n + 1 == CYCLE / 2 {
                                    println!("  第 1 轮 25 次后：私有 {pv:.2} MB / 工作集 {ws:.2} MB");
                                }
                                return;
                            }
                            // 最后一拍：停表，记 CPU 与动效期间峰值，静置 600ms 取终值
                            timer_c.stop();
                            let cpu_used = cpu_ms() - cpu0_c.get();
                            let secs = start_c.get().elapsed().as_secs_f64();
                            let (pv, ws) = mem_snapshot();
                            let (mpv, mws) = max_c.get();
                            let (bpv, bws) = base_c.get();
                            let peak_pv = mpv.max(pv);
                            let peak_ws = mws.max(ws);
                            println!(
                                "动效期间（{secs:.2}s，{CYCLE} 次切换）：采样峰值 私有 {peak_pv:.2} MB / 工作集 {peak_ws:.2} MB（较基线 {:+.3} / {:+.3} MB）；CPU {cpu_used:.1} ms（{:.2}% 单核）",
                                peak_pv - bpv,
                                peak_ws - bws,
                                cpu_used / (secs * 1000.0) * 100.0
                            );
                            let p_w3 = p_w2.clone();
                            let st3 = st2.clone();
                            let base3 = base_c.clone();
                            let ok3 = region_ok_c.get();
                            slint::Timer::single_shot(Duration::from_millis(600), move || {
                                let Some(g) = p_w3.upgrade() else {
                                    let _ = slint::quit_event_loop();
                                    return;
                                };
                                let (pv, ws) = mem_snapshot();
                                let (bpv, bws) = base3.get();
                                println!(
                                    "静置 600ms 后：私有 {pv:.2} MB / 工作集 {ws:.2} MB（较基线 {:+.3} / {:+.3} MB）",
                                    pv - bpv,
                                    ws - bws
                                );
                                let out = shot_path("picker-motion.png");
                                match screen::capture_window(panel::PICKER_TITLE, &out) {
                                    Ok((w, h)) => println!("截图 {out} {w}x{h}"),
                                    Err(e) => println!("截图失败: {e}"),
                                }
                                let delta_ok = (peak_pv - bpv).abs() < 1.0 && (peak_ws - bws).abs() < 1.0;
                                let pass = ok3 && delta_ok;
                                println!(
                                    "VERDICT {}（圆角={} 内存波动<1MB={}）",
                                    if pass { "PASS" } else { "FAIL" },
                                    ok3,
                                    delta_ok
                                );
                                panel::picker_hide(&g, &st3);
                                let _ = slint::quit_event_loop();
                            });
                        },
                    );
                }
            });
            let _ = slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--e2e-page") => {
            // 分页自检：打开选择层 → 核对第 1 页 → 逐页翻动 / 翻页越界 → 收起。
            // 同时把前两页截图存到截图目录，方便肉眼核对翻页按钮与页码布局。
            screen::make_dpi_aware();
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            panel::picker_open(&p, &st);

            fn titles_of(p: &PickerWindow) -> Vec<String> {
                let cards = p.get_cards();
                (0..cards.row_count())
                    .filter_map(|i| cards.row_data(i).map(|c| c.title.to_string()))
                    .collect()
            }
            fn dump(tag: &str, p: &PickerWindow, st: &panel::PickerState) {
                println!(
                    "{tag}: page={}/{} total={} cards={} titles={:?}",
                    p.get_page() + 1,
                    p.get_page_count(),
                    p.get_total_windows(),
                    p.get_cards().row_count(),
                    titles_of(p),
                );
                let all = st.targets.borrow();
                let page0 = p.get_page().max(0) as usize;
                if let Some(w) = all.get(page0 * panel::PICKER_PAGE_SIZE) {
                    println!(
                        "  全量下标[{}] = {} 「{}」",
                        page0 * panel::PICKER_PAGE_SIZE,
                        w.exe,
                        w.title
                    );
                }
            }
            dump("第 1 页", &p, &st);

            let stage = Rc::new(Cell::new(0u32));
            let timer = Rc::new(slint::Timer::default());
            let p_w = p.as_weak();
            let st_c = st.clone();
            {
                let timer_c = timer.clone();
                let stage_c = stage.clone();
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(450),
                    move || {
                        let n = stage_c.get();
                        stage_c.set(n + 1);
                        let Some(g) = p_w.upgrade() else {
                            timer_c.stop();
                            let _ = slint::quit_event_loop();
                            return;
                        };
                        match n {
                            0 => {
                                let out = shot_path("picker-page1.png");
                                if let Ok((w, h)) =
                                    screen::capture_window(panel::PICKER_TITLE, &out)
                                {
                                    println!("截图 {out} {w}x{h}");
                                }
                                g.invoke_page_step(1);
                            }
                            1 => {
                                dump("第 2 页", &g, &st_c);
                                let out = shot_path("picker-page2.png");
                                if let Ok((w, h)) =
                                    screen::capture_window(panel::PICKER_TITLE, &out)
                                {
                                    println!("截图 {out} {w}x{h}");
                                }
                                g.invoke_page_step(1);
                            }
                            2 => {
                                // 已经到最后一页（若只有 2 页）或被夹到末页
                                dump("再按下一页", &g, &st_c);
                                g.invoke_page_step(-9);
                            }
                            3 => {
                                dump("连按上一页（应夹在第 1 页）", &g, &st_c);
                                g.invoke_page_step(1);
                            }
                            4 => {
                                dump("回到下一页", &g, &st_c);
                                panel::picker_hide(&g, &st_c);
                                timer_c.stop();
                                let _ = slint::quit_event_loop();
                            }
                            _ => timer_c.stop(),
                        }
                    },
                );
            }
            let _ = slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--e2e-picker") => {
            // 端到端自检：模拟"右键托盘 → 点分屏管理…"，确认菜单收起后
            // 选择层能正常摊开，且卡片数与 targets 一致。
            screen::make_dpi_aware();
            let menu = TrayMenu::new()?;
            sync_menu(&menu, false, true);
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());
            let mst = Rc::new(MenuState {
                hwnd: Cell::new(0),
                open: Cell::new(false),
                timer: slint::Timer::default(),
                keep_open: false,
            });
            {
                let menu_w = menu.as_weak();
                let p_w = p.as_weak();
                let st_c = st.clone();
                let mst_c = mst.clone();
                menu.on_open_manager(move || {
                    if let Some(m) = menu_w.upgrade() {
                        menu_hide(&mst_c, &m);
                    }
                    if let Some(g) = p_w.upgrade() {
                        panel::picker_open(&g, &st_c);
                    }
                });
            }

            let tray = AppTray::new()?;
            tray.show()?;

            let next_calls = Rc::new(Cell::new(0u32));
            {
                let calls = next_calls.clone();
                st.set_next_wallpaper(Rc::new(move || {
                    calls.set(calls.get() + 1);
                    Ok(())
                }));
            }

            let menu_w = menu.as_weak();
            let p_w = p.as_weak();
            let st_c = st.clone();
            let next_calls_c = next_calls.clone();
            let then: Rc<dyn Fn()> = Rc::new(move || {
                if let Some(h) = tray_menu::tray_window() {
                    println!("fake right click = {}", tray_menu::post_fake_right_click(h));
                }
                let menu_w = menu_w.clone();
                let p_w = p_w.clone();
                let st_c = st_c.clone();
                let next_calls_c = next_calls_c.clone();
                slint::Timer::single_shot(Duration::from_millis(600), move || {
                    if let Some(m) = menu_w.upgrade() {
                        m.invoke_open_manager();
                    }
                    if let Some(g) = p_w.upgrade() {
                        // 「换壁纸」：触发回调后应调用注入动作并进入短暂成功反馈
                        g.invoke_next_wallpaper();
                        println!(
                            "选择层卡片={} targets={} status=「{}」 换壁纸calls={} flash={}",
                            g.get_cards().row_count(),
                            st_c.targets.borrow().len(),
                            g.get_status(),
                            next_calls_c.get(),
                            g.get_next_flash()
                        );
                        let _ = g.hide();
                    }
                    let _ = slint::quit_event_loop();
                });
            });
            arm_hook(menu.as_weak(), mst.clone(), Some(then), 40);
            slint::run_event_loop()?;
            return Ok(());
        }
        Some("--e2e-hotkey") => {
            // 端到端自检：把「热键线程 → 事件循环 → 选择层」这条链路整个跑一遍。
            // 发的是 WM_HOTKEY 而不是键盘注入（后者被安全策略拦），
            // 但消息走的正是真实按键同一条分支，能验证"按了会不会真的弹出来"。
            screen::make_dpi_aware();
            let p = PickerWindow::new()?;
            let st = Rc::new(panel::PickerState::new());
            panel::wire_picker(&p, st.clone());
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = "Ctrl+Alt+Space".into());

            let combo = hotkey::Combo::parse("Ctrl+Alt+Space")?;
            {
                let p_w = p.as_weak();
                let st_c = st.clone();
                panel::set_fire_callback(Rc::new(move || {
                    if let Some(g) = p_w.upgrade() {
                        panel::picker_toggle(&g, &st_c);
                    }
                }));
            }
            let (handle, res) = hotkey::start(combo, Box::new(panel::fire_from_other_thread));
            match &res {
                Ok(()) => println!("热键 {} 注册成功", combo.label()),
                Err(e) => println!("热键 {} 注册失败：{e}", combo.label()),
            }

            let _ = res;
            let handle = Rc::new(handle);
            // 用**一个重复计时器 + 阶段计数**推进，而不是嵌套 single_shot：
            // 嵌套写法里第二层实测不触发，自检会停在半路却看不出错。
            let stage = Rc::new(Cell::new(0u32));
            let p_w = p.as_weak();
            let st_c = st.clone();
            let timer = Rc::new(slint::Timer::default());
            {
                let timer_c = timer.clone();
                let stage_c = stage.clone();
                let hk = handle.clone();
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(300),
                    move || {
                        let n = stage_c.get();
                        stage_c.set(n + 1);
                        match n {
                            0 => hk.fire_for_test(),
                            1 => {
                                if let Some(g) = p_w.upgrade() {
                                    // v0.5.6 回归检查：winit 的 no-frame 仍带 WS_CAPTION，
                                    // 摘掉后选择层窗口样式不应再含标题栏位（0x00C00000）。
                                    let raw = st_c.hwnd.load(std::sync::atomic::Ordering::Relaxed);
                                    let style = if raw != 0 {
                                        unsafe {
                                            windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                                                windows::Win32::Foundation::HWND(
                                                    raw as *mut core::ffi::c_void,
                                                ),
                                                windows::Win32::UI::WindowsAndMessaging::GWL_STYLE,
                                            ) as u32
                                        }
                                    } else {
                                        0
                                    };
                                    println!(
                                        "第一次触发 open={} 卡片={} targets={} style=0x{style:08X} 原生标题栏={} status=「{}」",
                                        st_c.open.get(),
                                        g.get_cards().row_count(),
                                        st_c.targets.borrow().len(),
                                        if style & 0x00C0_0000 != 0 { "有" } else { "无" },
                                        g.get_status()
                                    );
                                }
                                // 再按一次 = 收起，验证 toggle 语义
                                hk.fire_for_test();
                            }
                            2 => {
                                println!(
                                    "第二次触发 open={} targets={}",
                                    st_c.open.get(),
                                    st_c.targets.borrow().len()
                                );
                                timer_c.stop();
                                if let Some(g) = p_w.upgrade() {
                                    let _ = g.hide();
                                }
                                let _ = slint::quit_event_loop();
                            }
                            _ => timer_c.stop(),
                        }
                    },
                );
            }
            // 必须用 until_quit 版本：自检里选择层是**唯一**的 Slint 窗口，
            // 第二次触发把它 hide 掉，普通 run_event_loop 会按"最后一个窗口关了"
            // 自动退出——于是 stage 2 永远跑不到，自检看起来像卡在半路。
            slint::run_event_loop_until_quit()?;
            return Ok(());
        }
        Some("--status") => {
            wallpaper::init_sta();
            for (i, (id, wp)) in wallpaper::current_wallpapers()?.iter().enumerate() {
                println!("monitor[{i}] {id}");
                println!("            wall = {wp}");
            }
            return Ok(());
        }
        Some("--monitors") => {
            wallpaper::init_sta();
            for (i, m) in wallpaper::list_monitors()?.iter().enumerate() {
                println!("monitor[{i}] = {m}");
            }
            return Ok(());
        }
        Some("--apply") => {
            let path = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "assets/test-wallpaper.png".into());
            wallpaper::init_sta();
            let n = wallpaper::apply_same_wallpaper(&path)?;
            println!("applied to {n} monitor(s) -> {path}");
            if config::load().sync_lock_screen {
                match lockscreen::set_image(&path) {
                    Ok(()) => println!("lock screen synced"),
                    Err(e) => println!("lock screen failed: {e}"),
                }
            }
            return Ok(());
        }
        Some("--lock") => {
            // 单独验证锁屏通道用，不碰桌面壁纸
            let path = args.get(1).cloned().unwrap_or_default();
            match lockscreen::set_image(&path) {
                Ok(()) => println!("lock screen -> {path}"),
                Err(e) => println!("lock screen failed: {e}"),
            }
            return Ok(());
        }
        Some("--autostart") => {
            match args.get(1).map(String::as_str) {
                Some("on") => match autostart::set_enabled(true) {
                    Ok(()) => println!("autostart = on"),
                    Err(e) => println!("autostart failed: {e}"),
                },
                Some("off") => match autostart::set_enabled(false) {
                    Ok(()) => println!("autostart = off"),
                    Err(e) => println!("autostart failed: {e}"),
                },
                _ => println!("autostart = {}", if autostart::is_enabled() { "on" } else { "off" }),
            }
            return Ok(());
        }
        Some("--token-test-folder") => {
            let dir = args.get(1).cloned().unwrap_or_else(|| "test-wp".into());
            gen_test_folder(&dir)?;
            return Ok(());
        }
        _ => {}
    }

    let silent = args.iter().any(|a| a == "--silent" || a == "--tray-only");
    let show_about = args.iter().any(|a| a == "--show-about");
    run_gui(silent, show_about)
}

fn run_gui(silent: bool, show_about_at_start: bool) -> Result<(), Box<dyn std::error::Error>> {
    match single_instance::acquire() {
        single_instance::Acquire::Secondary => {
            single_instance::signal_show();
            return Ok(());
        }
        single_instance::Acquire::Primary => {}
    }

    // 清理上次更新残留的 %TEMP%\Multipane-update-*
    update::cleanup_stale_temp();
    autostart::sync_if_enabled();

    let cfg = Arc::new(Mutex::new(config::load()));
    let worker = Arc::new(StaWorker::new());

    // 路径 -> 行号、正在排队的缩略图、当前生效的壁纸、上一条高亮行
    let row_of: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let pending: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let current_path: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let active_row: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));

    let tray = Rc::new(AppTray::new()?);
    tray.set_taskbar_light(taskbar_is_light());
    // 自绘托盘菜单提前创建：设置里的「启用壁纸」开关要同步它的置灰状态
    let menu = Rc::new(TrayMenu::new()?);
    // 更新检查完成时（可能设置窗口没开）用它同步托盘菜单里的「发现新版本」入口
    TRAY_MENU.with(|t| *t.borrow_mut() = Some(menu.as_weak()));

    // 设置窗口「打开时创建、关闭即释放」：后台线程不能缓存旧窗口的 Weak，
    // 统一经 UiHandle 取当前窗口（窗口关闭后为 None，重新打开后指向新窗口）。
    let ui_handle = UiHandle::new();
    let settings_slot: Rc<RefCell<Option<AppWindow>>> = Rc::new(RefCell::new(None));

    // ---- 缩略图服务 ----
    // 注意：slint::Image 不是 Send，跨线程只传原始 RGBA，在事件循环里再构造 Image
    let ui_thumb = ui_handle.clone();
    let row_thumb = row_of.clone();
    let cur_thumb = current_path.clone();
    let pending_thumb = pending.clone();
    let on_ready: thumbs::ReadyFn = Box::new(move |path: PathBuf, res: Option<thumbs::Thumb>| {
        let key = path.to_string_lossy().to_string();
        // 出队，避免队列集合无限增长；缓存被淘汰后可再次请求
        if let Ok(mut p) = pending_thumb.lock() {
            p.remove(&key);
        }
        let row = row_thumb.lock().ok().and_then(|m| m.get(&key).copied());
        let is_current = cur_thumb.lock().map(|c| *c == key).unwrap_or(false);
        let weak = ui_thumb.current();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.and_then(|w| w.upgrade()) else { return };
            let image = match res {
                Some(t) => Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                    &t.rgba, t.w, t.h,
                )),
                None => Image::default(),
            };
            if is_current {
                u.set_current_thumb(image.clone());
            }
            if let Some(i) = row {
                let items = u.get_items();
                if let Some(vm) = items.as_any().downcast_ref::<VecModel<WallpaperItem>>() {
                    if let Some(mut item) = vm.row_data(i) {
                        item.thumb = image;
                        item.loaded = true;
                        vm.set_row_data(i, item);
                    }
                }
            }
        });
    });
    let thumbs = Arc::new(thumbs::ThumbService::start(on_ready));

    // ---- 调度器 ----
    let on_applied: scheduler::AppliedFn = {
        let ui_applied = ui_handle.clone();
        let cur = current_path.clone();
        let row_of = row_of.clone();
        let active_row = active_row.clone();
        let thumbs = thumbs.clone();
        Arc::new(move |path: String| {
            if let Ok(mut c) = cur.lock() {
                *c = path.clone();
            }
            let name = file_name_of(&path);
            let new_row = row_of.lock().ok().and_then(|m| m.get(&path).copied());
            let old_row = match active_row.lock() {
                Ok(mut g) => {
                    let old = *g;
                    *g = new_row;
                    old
                }
                Err(_) => None,
            };
            let thumbs = thumbs.clone();
            let weak = ui_applied.current();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = weak.and_then(|w| w.upgrade()) {
                    u.set_current_name(name.clone().into());
                    u.set_status(format!("已切换：{name}").into());
                    mark_active(&u, old_row, new_row);
                }
                // 让“当前壁纸”卡片也拿到缩略图
                thumbs.request(PathBuf::from(&path));
            });
        })
    };

    let sched = Arc::new(scheduler::Scheduler::start(
        cfg.clone(),
        worker.clone(),
        on_applied,
    ));

    let (init_paused, init_enabled) = {
        let c = cfg.lock().unwrap();
        (c.paused, c.wallpaper_enabled)
    };
    sync_tray(&tray, init_paused, init_enabled);
    // ---- 设置窗口宿主：打开时按需创建、关闭即释放 ----
    // 以前窗口常驻内存、关闭只是 hide：实测设置/关于窗关闭后进程停在专用工作集
    // 10.3 MB（任务管理器口径）/ 私有提交 11.3 MB，不回落到冷启动的 4~5 MB ——
    // 占着不放的是 Slint 软缓冲表面与字体缓存。改成与选择层 PickerHost 同样的
    // 「关闭即销毁、下次打开重建」后，关掉设置窗口就回到冷启动水平。
    let picker_host = panel::PickerHost::new();
    // 选择层「换壁纸」按钮：手动切换下一张壁纸（暂停轮播时也生效，只受「启用壁纸」总开关约束）。
    // 真正切换交给调度器异步执行，选择层保持打开；错误原因由面板写进底栏状态条。
    {
        let cfg_c = cfg.clone();
        let sched_c = sched.clone();
        picker_host.set_next_wallpaper(Rc::new(move || {
            let (enabled, folder) = {
                let c = cfg_c.lock().map_err(|_| "读取配置失败".to_string())?;
                (c.wallpaper_enabled, c.folder.trim().to_string())
            };
            if !enabled {
                return Err("壁纸功能已关闭 · 先在设置里启用壁纸".into());
            }
            if folder.is_empty() {
                return Err("还没设置壁纸文件夹 · 先在设置里选择文件夹".into());
            }
            sched_c.next_manual();
            Ok(())
        }));
    }
    let update_state = Arc::new(Mutex::new(UpdateUiState::new()));
    let hotkey_cell: Rc<RefCell<Option<hotkey::Handle>>> = Rc::new(RefCell::new(None));
    let hotkey_error: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let deps = SettingsDeps {
        cfg: cfg.clone(),
        row_of: row_of.clone(),
        pending: pending.clone(),
        current_path: current_path.clone(),
        active_row: active_row.clone(),
        thumbs: thumbs.clone(),
        sched: sched.clone(),
        tray: tray.clone(),
        menu: menu.clone(),
        picker_host: picker_host.clone(),
        update_state: update_state.clone(),
        hotkey_cell: hotkey_cell.clone(),
        hotkey_error: hotkey_error.clone(),
        ui_handle: ui_handle.clone(),
        slot: settings_slot.clone(),
        silent,
    };
    let settings = SettingsHost::new(deps);
    {
        // 跨线程唤起（托盘单击延迟线程 / 第二实例唤醒线程）：invoke 的闭包不捕获任何
        // 非 Send 数据，真正持有 SettingsHost 的回调放在线程局部（仅 UI 线程读写），
        // 和 panel::fire_from_other_thread 是同一个做法。
        let host = settings.clone();
        SETTINGS_OPEN.with(|f| {
            *f.borrow_mut() = Some(Rc::new(move |page: i32| {
                host.open_setting(page == 4);
            }));
        });
    }



    // 设置界面没有「退出」按钮（原来紧挨「保存设置」，72px 宽，误触即丢托盘常驻）。
    // 退出只剩托盘两条路径，各自在下面留痕。

    // ---- 托盘 ----
    {
        let host = settings.clone();
        tray.on_open_ui(move || {
            host.open();
        });
    }
    {
        let sched_c = sched.clone();
        tray.on_next_now(move || sched_c.next_now());
    }
    // ---- 托盘图标左键：仅双击打开设置窗口，单击不做任何反应 ----
    // SystemTrayIcon 的 clicked 两次点击都会触发：第一下只计数，第二下在系统双击
    // 时间窗内到来才算双击；单击超过窗口就自动清零，避免把两次慢速单击拼成双击。
    {
        let click_state = Arc::new(Mutex::new((0u8, 0u64)));
        tray.on_tray_clicked(move || {
            let (count, seq) = {
                let Ok(mut st) = click_state.lock() else { return };
                st.0 = st.0.saturating_add(1);
                st.1 = st.1.wrapping_add(1);
                (st.0, st.1)
            };
            if count >= 2 {
                if let Ok(mut st) = click_state.lock() {
                    st.0 = 0;
                }
                request_open_settings(-1);
            } else {
                let st = click_state.clone();
                let wait = unsafe {
                    windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime()
                }
                .clamp(250, 800);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(wait as u64));
                    let Ok(mut st) = st.lock() else { return };
                    if st.1 == seq && st.0 == 1 {
                        st.0 = 0;
                    }
                });
            }
        });
    }
    {
        let cfg_c = cfg.clone();
        let sched_c = sched.clone();
        let host = settings.clone();
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        tray.on_toggle_pause(move || {
            // 壁纸功能关闭时托盘这一项已置灰，这里再兜一层
            if !cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true) {
                return;
            }
            let paused = {
                let Ok(mut c) = cfg_c.lock() else { return };
                c.paused = !c.paused;
                config::save(&c);
                c.paused
            };
            sched_c.set_paused(paused);
            sched_c.reload();
            let enabled = cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true);
            host.set_paused_if_open(paused);
            if let Some(t) = tray_w.upgrade() {
                sync_tray(&t, paused, enabled);
            }
            if let Some(m) = menu_w.upgrade() {
                sync_menu(&m, paused, enabled);
            }
        });
    }
    {
        let host = settings.clone();
        tray.on_show_about(move || {
            host.open_about();
        });
    }
    tray.on_quit_app(|| {
        config::log_line("quit: 托盘菜单「退出」");
        let _ = slint::quit_event_loop();
    });

    // ---- 自绘托盘右键菜单 ----
    // 原生 TrackPopupMenu 是 Win32 菜单，深色 / 圆角 / 入场动画三样都控制不了，
    // 所以右键走自绘窗口；菜单里的动作全部转回上面已经接好的托盘回调，逻辑只有一份。
    // （menu 已在函数开头创建，供设置里的「启用壁纸」开关同步置灰状态）
    {
        let c = cfg.lock().unwrap();
        sync_menu(&menu, c.paused, c.wallpaper_enabled);
    }


    let menu_state = Rc::new(MenuState {
        hwnd: Cell::new(0),
        open: Cell::new(false),
        timer: slint::Timer::default(),
        keep_open: true,
    });

    {
        // 原生托盘菜单（自绘菜单 hook 装失败时的兜底）入口，跟热键是同一条路径
        let host = picker_host.clone();
        tray.on_open_manager(move || host.toggle());
    }
    {
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        menu.on_open_ui(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
            if let Some(t) = tray_w.upgrade() {
                t.invoke_open_ui();
            }
        });
    }
    {
        let menu_w = menu.as_weak();
        let host = picker_host.clone();
        let mst = menu_state.clone();
        menu.on_open_manager(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&mst, &m);
            }
            host.open();
        });
    }
    {
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        menu.on_next_now(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
            if let Some(t) = tray_w.upgrade() {
                t.invoke_next_now();
            }
        });
    }
    {
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        let cfg_c = cfg.clone();
        let st = menu_state.clone();
        menu.on_toggle_pause(move || {
            if let Some(t) = tray_w.upgrade() {
                t.invoke_toggle_pause();
            }
            let paused = cfg_c.lock().map(|c| c.paused).unwrap_or(false);
            let enabled = cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true);
            if let Some(m) = menu_w.upgrade() {
                sync_menu(&m, paused, enabled);
                menu_hide(&st, &m);
            }
        });
    }
    {
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        let host = settings.clone();
        menu.on_check_update(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
            host.open_and_check_update();
        });
    }
    {
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        let host = settings.clone();
        menu.on_open_update(move || {
            // 托盘顶部「发现新版本」：打开关于页（保留已检查到的版本状态，不重新发起网络请求）
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
            host.open_about();
        });
    }
    {
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        menu.on_show_about(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
            if let Some(t) = tray_w.upgrade() {
                t.invoke_show_about();
            }
        });
    }
    {
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        menu.on_quit_app(move || {
            // 自绘菜单的退出项最终会转到托盘回调，这里记一笔是为了区分"从右键菜单点的"
            // 和"从托盘图标菜单点的"—— 两者在日志里会相邻出现
            config::log_line("quit: 托盘右键菜单「退出」");
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
            if let Some(t) = tray_w.upgrade() {
                t.invoke_quit_app();
            }
        });
    }
    {
        let menu_w = menu.as_weak();
        let st = menu_state.clone();
        menu.on_dismiss(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_hide(&st, &m);
            }
        });
    }

    // ---- 第二个实例要求显示窗口 ----
    {
        single_instance::on_show_requested(|| request_open_settings(-1));
    }

    // 先把热键组合写入 HOTKEY_LABEL：设置窗口首次构建时才能显示正确的键帽
    let hotkey_combo = {
        let ini = cfg.lock().map(|c| c.hotkey.clone()).unwrap_or_default();
        let combo = hotkey::Combo::parse(&ini).unwrap_or_else(|_| {
            hotkey::Combo::parse("Ctrl+Alt+Space").expect("默认组合必须可解析")
        });
        HOTKEY_LABEL.with(|h| *h.borrow_mut() = combo.label());
        combo
    };

    if !silent {
        settings.open_setting(show_about_at_start);
    } else if show_about_at_start {
        settings.ensure();
        settings.set_page_if_open(4);
    }
    tray.show()?;

    // ---- 全局热键 ----
    // 注册失败（被别的程序占用）不致命：托盘菜单里还有同一条入口，
    // 只是要在状态栏说清楚，否则用户会以为热键坏了却没有任何提示。
    {
        let picker_fire = picker_host.clone();
        panel::set_fire_callback(Rc::new(move || picker_fire.toggle()));

        let (handle, res) = hotkey::start(hotkey_combo, Box::new(panel::fire_from_other_thread));
        *hotkey_cell.borrow_mut() = Some(handle.clone());
        if let Err(e) = res {
            config::log_line(&format!("热键注册失败：{e}"));
            // 光写日志等于没提示（0.4.6 踩过：用户只觉得"热键失灵"）。三处一起给：
            // 状态栏变红显示冲突信息与替代组合、托盘悬停提示、静默启动也把界面拉出来。
            let hint = hotkey_hint(hotkey_combo);
            tray.set_tip("Multipane · 分屏快捷键未生效".into());
            settings.set_hotkey_error(&hint);
            settings.open();
            // 后台每 20 秒重试：开机时恰好被别的程序占着，过一会儿它就空了
            spawn_hotkey_retry(
                handle.clone(),
                hotkey_combo,
                ui_handle.clone(),
                tray.as_weak(),
                hotkey_error.clone(),
            );
        }
    }

    // 托盘隐藏窗口要等事件循环跑起来才建出来，所以在循环里重试装 hook。
    // 装不上（比如 Slint 改了内部类名）就退回原生菜单，其它功能不受影响。
    arm_hook(menu.as_weak(), menu_state.clone(), None, 40);

    // 启动时自动检查更新（默认关闭）：只在配置开启时起一次性线程，延迟检查不拖慢启动
    if cfg.lock().map(|c| c.auto_check_update).unwrap_or(false) {
        update_schedule_auto_check(update_state.clone(), ui_handle.clone());
    }

    let code = slint::run_event_loop();
    // 事件循环返回 = 进程即将退出。如果这条日志前面没有 "quit: ..."，
    // 说明不是用户点退出，而是 Slint 因为"所有窗口都隐藏"自己收的循环 ——
    // 那种情况按 bug 处理。留这条就是为了把两种原因区分开。
    config::log_line(&format!("event loop returned (code={code:?}), exiting"));
    Ok(())
}


// ---------- 设置窗口宿主 ----------

/// 当前设置窗口的跨线程弱引用。设置窗口关闭即销毁、下次打开重建，
/// 后台线程（缩略图 / 调度器 / 热键重试）不能缓存某个窗口的 Weak，每次用时现取。
#[derive(Clone)]
struct UiHandle {
    slot: Arc<Mutex<Option<slint::Weak<AppWindow>>>>,
}

impl UiHandle {
    fn new() -> Self {
        Self { slot: Arc::new(Mutex::new(None)) }
    }
    fn set(&self, ui: &AppWindow) {
        if let Ok(mut g) = self.slot.lock() {
            *g = Some(ui.as_weak());
        }
    }
    fn current(&self) -> Option<slint::Weak<AppWindow>> {
        self.slot.lock().ok().and_then(|g| g.clone())
    }
}

/// 设置窗口的共享依赖：窗口每次打开都重建、回调重新绑定；
/// 这里只放跨重建共享的状态（配置、缩略图服务、调度器、托盘等）。
struct SettingsDeps {
    cfg: Arc<Mutex<AppConfig>>,
    row_of: Arc<Mutex<HashMap<String, usize>>>,
    pending: Arc<Mutex<HashSet<String>>>,
    current_path: Arc<Mutex<String>>,
    active_row: Arc<Mutex<Option<usize>>>,
    thumbs: Arc<thumbs::ThumbService>,
    sched: Arc<scheduler::Scheduler>,
    tray: Rc<AppTray>,
    menu: Rc<TrayMenu>,
    picker_host: Rc<panel::PickerHost>,
    update_state: Arc<Mutex<UpdateUiState>>,
    hotkey_cell: Rc<RefCell<Option<hotkey::Handle>>>,
    hotkey_error: Arc<Mutex<String>>,
    ui_handle: UiHandle,
    slot: Rc<RefCell<Option<AppWindow>>>,
    silent: bool,
}

/// 设置窗口宿主：关闭回调里摘掉 slot 里的强引用，窗口随最后一份引用一起销毁；
/// 下次打开按需重建（与选择层 PickerHost 同一思路，区别是设置窗不预建隐藏备用窗）。
struct SettingsHost {
    deps: SettingsDeps,
}

impl SettingsHost {
    fn new(deps: SettingsDeps) -> Rc<Self> {
        Rc::new(Self { deps })
    }

    /// 确保当前有一个设置窗口（没有就按当前状态新建，不显示）。
    fn ensure(&self) -> bool {
        if self.deps.slot.borrow().is_some() {
            return true;
        }
        match build_settings_window(&self.deps) {
            Ok(u) => {
                *self.deps.slot.borrow_mut() = Some(u);
                true
            }
            Err(e) => {
                config::log_line(&format!("设置窗口创建失败：{e}"));
                false
            }
        }
    }

    /// 打开设置窗口（首次或重建）；`about` 为真时直接落到「关于」页。
    fn open_setting(&self, about: bool) {
        if !self.ensure() {
            return;
        }
        let slot = self.deps.slot.borrow();
        if let Some(u) = slot.as_ref() {
            if about {
                u.set_current_page(4);
            }
            show_settings_window(u);
        }
    }

    fn open(&self) {
        self.open_setting(false);
    }

    fn open_about(&self) {
        self.open_setting(true);
    }

    /// 托盘菜单「检查更新」：打开到关于页并立即开始检查。
    fn open_and_check_update(&self) {
        self.ensure();
        let ust = self.deps.update_state.clone();
        let slot = self.deps.slot.borrow();
        if let Some(u) = slot.as_ref() {
            u.set_current_page(4);
            show_settings_window(u);
            update_start_check(u, &ust, self.deps.ui_handle.clone());
        }
    }

    /// 窗口若正开着就同步暂停状态；没开就不用管（下次打开会从配置读）。
    fn set_paused_if_open(&self, paused: bool) {
        if let Some(u) = self.deps.slot.borrow().as_ref() {
            u.set_paused(paused);
        }
    }

    fn set_page_if_open(&self, page: i32) {
        if let Some(u) = self.deps.slot.borrow().as_ref() {
            u.set_current_page(page);
        }
    }

    /// 记录并显示热键冲突提示（窗口没开也记着，下次打开能显示）。
    fn set_hotkey_error(&self, msg: &str) {
        if let Ok(mut g) = self.deps.hotkey_error.lock() {
            *g = msg.to_string();
        }
        if let Some(u) = self.deps.slot.borrow().as_ref() {
            u.set_hotkey_error(msg.into());
        }
    }
}

thread_local! {
    static SETTINGS_OPEN: RefCell<Option<Rc<dyn Fn(i32)>>> = RefCell::new(None);
    /// 录制线程结束后的回调分发（invoke_from_event_loop 只接受 Send 闭包，
    /// 真正的界面操作留在 UI 线程的 thread_local 里）。带会话号，避免旧会话
    /// 的迟到回调误作用到新窗口 / 新录制上。
    static RECORD_END: RefCell<Option<(u64, Rc<dyn Fn(hotkey_record::RecordEnd)>)>> =
        RefCell::new(None);
}

static RECORD_EPOCH: AtomicU64 = AtomicU64::new(1);

/// 跨线程请 UI 线程打开设置窗口（page=4 表示关于页）。
/// invoke 的闭包不捕获任何非 Send 数据，真正持有 SettingsHost 的回调放在
/// 线程局部（仅 UI 线程读写），和 panel::fire_from_other_thread 的做法一致。
fn request_open_settings(page: i32) {
    let _ = slint::invoke_from_event_loop(move || {
        SETTINGS_OPEN.with(|f| {
            if let Some(cb) = f.borrow().as_ref() {
                cb(page);
            }
        });
    });
}

/// 按当前配置与状态新建一个设置窗口并绑定全部回调。
///
/// 窗口关闭后由宿主整块释放；下次打开重新走这里，所以：
/// - 每次都用新的 VecModel，旧窗口销毁时缩略图 Image 一并释放；
/// - 未保存的编辑不会保留（关闭即放弃，重新打开读的是已保存配置）；
/// - 正在进行的更新/热键错误状态从共享状态恢复显示。
fn build_settings_window(deps: &SettingsDeps) -> Result<AppWindow, slint::PlatformError> {
    let cfg = deps.cfg.clone();
    let row_of = deps.row_of.clone();
    let pending = deps.pending.clone();
    let current_path = deps.current_path.clone();
    let active_row = deps.active_row.clone();
    let thumbs = deps.thumbs.clone();
    let sched = deps.sched.clone();
    let tray = deps.tray.clone();
    let menu = deps.menu.clone();
    let picker_host = deps.picker_host.clone();
    let update_state = deps.update_state.clone();
    let hotkey_cell = deps.hotkey_cell.clone();
    let hotkey_error = deps.hotkey_error.clone();
    let ui_handle = deps.ui_handle.clone();
    let silent = deps.silent;

    let ui = AppWindow::new()?;
    deps.ui_handle.set(&ui);
    // 当前设置窗口里的录制会话（关闭窗口时自动取消）
    let hotkey_record: Rc<RefCell<Option<hotkey_record::Recording>>> =
        Rc::new(RefCell::new(None));

    // 每次重建都用新的 VecModel：旧窗口销毁时它连同缩略图 Image 一起释放
    let model = Rc::new(VecModel::<WallpaperItem>::default());
    ui.set_items(ModelRc::from(model.clone()));

    // ---- 初始状态（每次重建都按当前配置与状态刷新） ----
    {
        let c = cfg.lock().unwrap().clone();
        ui.set_folder(c.folder.clone().into());
        ui.set_interval_minutes(c.interval_minutes.clamp(1, 1440) as i32);
        ui.set_recursive(c.recursive);
        ui.set_shuffle_order(c.shuffle);
        ui.set_sync_lock_screen(c.sync_lock_screen);
        ui.set_paused(c.paused);
        ui.set_wallpaper_enabled(c.wallpaper_enabled);
        ui.set_autostart(autostart::is_enabled());
        ui.set_update_source(c.normalized_update_source().into());
        ui.set_auto_check_update(c.auto_check_update);
        refresh_monitors(&ui);
        refresh_list(&ui, &c, &row_of, &active_row);
        let cur = current_path.lock().map(|p| p.clone()).unwrap_or_default();
        let cur = if cur.is_empty() { c.last_file.clone() } else { cur };
        if !cur.is_empty() {
            ui.set_current_name(file_name_of(&cur).into());
            thumbs.request(PathBuf::from(&cur));
        }
        ui.set_status(if !c.wallpaper_enabled {
            "壁纸功能已关闭 · 仅保留分屏管理".into()
        } else if c.paused {
            "轮播已暂停".into()
        } else {
            format!("就绪 · {} 分钟后切换下一张", c.interval_minutes).into()
        });
        let label = HOTKEY_LABEL.with(|h| h.borrow().clone());
        if !label.is_empty() {
            ui.set_hotkey_text(label.clone().into());
            set_hotkey_display(&ui, &label);
        }
        if let Ok(err) = hotkey_error.lock() {
            if !err.is_empty() {
                ui.set_hotkey_error(err.clone().into());
            }
        }
    }

    // ---- 关闭窗口 = 收进托盘，然后释放整个窗口 ----
    {
        let thumbs_c = thumbs.clone();
        let pending_c = pending.clone();
        let slot = deps.slot.clone();
        let record_c = hotkey_record.clone();
        let hk_close = hotkey_cell.clone();
        ui.window().on_close_requested(move || {
            // 关窗时如果正在录制，先取消并立刻恢复热键触发（录制线程随后退出）
            if let Some(rec) = record_c.borrow_mut().take() {
                rec.cancel();
                if let Some(h) = hk_close.borrow().as_ref() {
                    h.resume();
                }
            }
            thumbs_c.clear();
            if let Ok(mut p) = pending_c.lock() {
                p.clear();
            }
            let slot = slot.clone();
            // 不能在这条关闭回调里直接 drop：延到下一拍事件循环，此时回调已返回，
            // slot 里最后一份强引用释放 → 原生窗口、软缓冲表面与字体缓存一起销毁。
            slint::Timer::single_shot(Duration::from_millis(0), move || {
                let _ = slot.borrow_mut().take();
            });
            slint::CloseRequestResponse::HideWindow
        });
    }
    // ---- 回调：选择文件夹 ----
    {
        let ui_w = ui.as_weak();
        let cfg_c = cfg.clone();
        let sched_c = sched.clone();
        let row_of = row_of.clone();
        let active_row = active_row.clone();
        ui.on_pick_folder(move || {
            // 壁纸功能关闭时不允许换文件夹/触发应用：只保留分屏
            let enabled = cfg_c
                .lock()
                .map(|c| c.wallpaper_enabled)
                .unwrap_or(true);
            if !enabled {
                if let Some(u) = ui_w.upgrade() {
                    u.set_status("壁纸功能已关闭 · 先打开左下角「启用壁纸」".into());
                }
                return;
            }
            let ui_w = ui_w.clone();
            let cfg_c = cfg_c.clone();
            let sched_c = sched_c.clone();
            let row_of = row_of.clone();
            let active_row = active_row.clone();
            std::thread::spawn(move || {
                let Some(dir) = rfd::FileDialog::new().pick_folder() else {
                    return;
                };
                let folder = dir.to_string_lossy().to_string();
                {
                    let Ok(mut c) = cfg_c.lock() else { return };
                    c.folder = folder.clone();
                    c.last_file.clear();
                    config::save(&c);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = ui_w.upgrade() else { return };
                    u.set_folder(folder.clone().into());
                    let snap = cfg_c.lock().map(|c| c.clone()).unwrap_or_default();
                    refresh_list(&u, &snap, &row_of, &active_row);
                    sched_c.reload();
                    sched_c.next_now();
                });
            });
        });
    }

    // ---- 回调：保存 ----
    {
        let ui_w = ui.as_weak();
        let cfg_c = cfg.clone();
        let sched_c = sched.clone();
        let row_of = row_of.clone();
        let active_row = active_row.clone();
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        ui.on_save_config(move || {
            let Some(u) = ui_w.upgrade() else { return };
            let folder = u.get_folder().to_string();
            let interval = (u.get_interval_minutes().max(1) as u64).min(1440);
            let recursive = u.get_recursive();
            let shuffle = u.get_shuffle_order();
            let sync_lock = u.get_sync_lock_screen();
            let paused = u.get_paused();
            let enabled = u.get_wallpaper_enabled();
            {
                let Ok(mut c) = cfg_c.lock() else { return };
                c.folder = folder.clone();
                c.interval_minutes = interval;
                c.recursive = recursive;
                c.shuffle = shuffle;
                c.sync_lock_screen = sync_lock;
                c.paused = paused;
                c.wallpaper_enabled = enabled;
                config::save(&c);
            }
            sched_c.set_interval(interval);
            sched_c.set_paused(paused);
            sched_c.set_enabled(enabled);
            sched_c.reload();

            let snap = cfg_c.lock().map(|c| c.clone()).unwrap_or_default();
            refresh_list(&u, &snap, &row_of, &active_row);
            let n = row_count(&u);
            u.set_status(if !enabled {
                format!("已保存 · 壁纸功能已关闭，仅保留分屏管理 · {n} 张图片").into()
            } else if paused {
                format!("已保存 · 轮播暂停中 · {n} 张图片").into()
            } else {
                format!("已保存 · {interval} 分钟一张 · {n} 张图片").into()
            });
            if let Some(t) = tray_w.upgrade() {
                sync_tray(&t, paused, enabled);
            }
            if let Some(m) = menu_w.upgrade() {
                sync_menu(&m, paused, enabled);
            }
        });
    }

    // ---- 回调：立即切换 / 暂停 / 打开文件夹 / 关于 / 退出 ----
    {
        let sched_c = sched.clone();
        let cfg_c = cfg.clone();
        let ui_w = ui.as_weak();
        ui.on_next_now(move || {
            if !cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true) {
                if let Some(u) = ui_w.upgrade() {
                    u.set_status("壁纸功能已关闭 · 先打开左下角「启用壁纸」".into());
                }
                return;
            }
            sched_c.next_now();
            if let Some(u) = ui_w.upgrade() {
                u.set_status("正在切换…".into());
            }
        });
    }
    {
        let cfg_c = cfg.clone();
        let sched_c = sched.clone();
        let ui_w = ui.as_weak();
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        ui.on_toggle_pause(move || {
            if !cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true) {
                if let Some(u) = ui_w.upgrade() {
                    u.set_status("壁纸功能已关闭 · 先打开左下角「启用壁纸」".into());
                }
                return;
            }
            let paused = {
                let Ok(mut c) = cfg_c.lock() else { return };
                c.paused = !c.paused;
                config::save(&c);
                c.paused
            };
            sched_c.set_paused(paused);
            sched_c.reload();
            let enabled = cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true);
            if let Some(u) = ui_w.upgrade() {
                u.set_paused(paused);
                u.set_status(if paused {
                    "轮播已暂停".into()
                } else {
                    "轮播已恢复".into()
                });
            }
            if let Some(t) = tray_w.upgrade() {
                sync_tray(&t, paused, enabled);
            }
            if let Some(m) = menu_w.upgrade() {
                sync_menu(&m, paused, enabled);
            }
        });
    }
    {
        // 壁纸功能总开关：立即生效并落盘，不依赖「保存设置」。
        let cfg_c = cfg.clone();
        let sched_c = sched.clone();
        let ui_w = ui.as_weak();
        let tray_w = tray.as_weak();
        let menu_w = menu.as_weak();
        ui.on_wallpaper_toggled(move |on| {
            let (paused, interval) = {
                let Ok(mut c) = cfg_c.lock() else { return };
                c.wallpaper_enabled = on;
                config::save(&c);
                (c.paused, c.interval_minutes)
            };
            sched_c.set_enabled(on);
            sched_c.reload();
            if let Some(u) = ui_w.upgrade() {
                u.set_wallpaper_enabled(on);
                u.set_status(if !on {
                    "壁纸功能已关闭 · 仅保留分屏管理".into()
                } else if paused {
                    "壁纸功能已启用 · 轮播暂停中".into()
                } else {
                    format!("壁纸功能已启用 · {interval} 分钟后切换下一张").into()
                });
            }
            if let Some(t) = tray_w.upgrade() {
                sync_tray(&t, paused, on);
            }
            if let Some(m) = menu_w.upgrade() {
                sync_menu(&m, paused, on);
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_open_folder(move || {
            if let Some(u) = ui_w.upgrade() {
                let folder = u.get_folder().to_string();
                if !folder.is_empty() {
                    let _ = std::process::Command::new("explorer").arg(folder).spawn();
                }
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_autostart_toggled(move |on| match autostart::set_enabled(on) {
            Ok(()) => {
                if let Some(u) = ui_w.upgrade() {
                    u.set_status(if on {
                        "已设为开机自启".into()
                    } else {
                        "已取消开机自启".into()
                    });
                }
            }
            Err(e) => {
                config::log_line(&format!("autostart: {e}"));
                if let Some(u) = ui_w.upgrade() {
                    u.set_autostart(!on);
                    u.set_status(format!("设置开机自启失败：{e}").into());
                }
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let thumbs_c = thumbs.clone();
        ui.on_request_thumb(move |idx| {
            let Some(u) = ui_w.upgrade() else { return };
            let items = u.get_items();
            let Some(vm) = items.as_any().downcast_ref::<VecModel<WallpaperItem>>() else {
                return;
            };
            let Some(item) = vm.row_data(idx.max(0) as usize) else {
                return;
            };
            if item.loaded {
                return;
            }
            let path = item.path.to_string();
            let fresh = pending
                .lock()
                .map(|mut p| p.insert(path.clone()))
                .unwrap_or(false);
            if fresh {
                thumbs_c.request(PathBuf::from(path));
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let sched_c = sched.clone();
        let cfg_c = cfg.clone();
        ui.on_activate(move |idx| {
            let Some(u) = ui_w.upgrade() else { return };
            if !cfg_c.lock().map(|c| c.wallpaper_enabled).unwrap_or(true) {
                u.set_status("壁纸功能已关闭 · 先打开左下角「启用壁纸」".into());
                return;
            }
            let items = u.get_items();
            let Some(vm) = items.as_any().downcast_ref::<VecModel<WallpaperItem>>() else {
                return;
            };
            let Some(item) = vm.row_data(idx.max(0) as usize) else {
                return;
            };
            u.set_status(format!("正在应用：{}", item.name).into());
            sched_c.apply_specific(PathBuf::from(item.path.to_string()));
        });
    }

    // ---- 新界面回调：刷新显示器 / 打开配置目录 / 打开项目链接 ----
    {
        let ui_w = ui.as_weak();
        ui.on_refresh_monitors(move || {
            if let Some(u) = ui_w.upgrade() {
                refresh_monitors(&u);
            }
        });
    }
    {
        ui.on_open_config_dir(move || {
            let dir = config::data_dir();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::process::Command::new("explorer").arg(dir).spawn();
        });
    }
    {
        ui.on_open_url(move |url| {
            let url = url.to_string();
            config::log_line(&format!("open-url: {url}"));
            // 界面里只有两个固定链接；校验前缀，别把任意字符串交给 shell
            if url == "https://github.com/Ar-yolo/multipane"
                || url.starts_with("https://github.com/Ar-yolo/multipane/")
            {
                // 直接用 ShellExecuteW("open") 交给系统默认浏览器（关联由 Shell 决定，
                // 比 cmd /C start 稳：不再经过一次命令解释器，也不依赖 cmd 的参数转义）
                use windows::Win32::UI::Shell::ShellExecuteW;
                use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
                use windows::core::{HSTRING, PCWSTR};
                let verb = HSTRING::from("open");
                let target = HSTRING::from(url.as_str());
                let r = unsafe {
                    ShellExecuteW(
                        None,
                        PCWSTR(verb.as_ptr()),
                        PCWSTR(target.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    )
                };
                if r.0 as isize <= 32 {
                    config::log_line(&format!("open-url: ShellExecuteW 失败 code={}", r.0 as isize));
                }
            }
        });
    }

    // ---- 手动更新（关于页按钮） ----
    {
        let ui_w = ui.as_weak();
        let state = update_state.clone();
        let ui_handle_w = ui_handle.clone();
        ui.on_check_update(move || {
            if let Some(u) = ui_w.upgrade() {
                update_start_check(&u, &state, ui_handle_w.clone());
            }
        });
    }
    {
        let ui_w = ui.as_weak();
        let state = update_state.clone();
        ui.on_install_update(move || {
            if let Some(u) = ui_w.upgrade() {
                update_start_install(&u, &state, silent, ui_handle.clone());
            }
        });
    }
    // ---- 关于页更新偏好：切换来源 / 启动时自动检查开关，立即落盘 ----
    {
        let cfg_c = cfg.clone();
        let ui_w = ui.as_weak();
        ui.on_update_source_picked(move |src| {
            let normalized = if src.as_str() == "official" { "official" } else { "mirror" };
            if let Ok(mut c) = cfg_c.lock() {
                if c.update_source != normalized {
                    c.update_source = normalized.to_string();
                    config::save(&c);
                }
            }
            if let Some(u) = ui_w.upgrade() {
                u.set_update_source(normalized.into());
                u.set_status(
                    if normalized == "official" {
                        "更新来源已设为 GitHub 直连优先"
                    } else {
                        "更新来源已设为加速镜像优先"
                    }
                    .into(),
                );
            }
        });
    }
    {
        let cfg_c = cfg.clone();
        let ui_w = ui.as_weak();
        ui.on_auto_check_toggled(move |on| {
            if let Ok(mut c) = cfg_c.lock() {
                if c.auto_check_update != on {
                    c.auto_check_update = on;
                    config::save(&c);
                }
            }
            if let Some(u) = ui_w.upgrade() {
                u.set_auto_check_update(on);
                u.set_status(
                    if on {
                        "已开启启动时自动检查更新 · 下次启动起生效"
                    } else {
                        "已关闭启动时自动检查更新"
                    }
                    .into(),
                );
            }
        });
    }

    // ---- 应用/修改热键 ----
    {
        let ui_w = ui.as_weak();
        let tray_w = tray.as_weak();
        let cfg_c = cfg.clone();
        let hk = hotkey_cell.clone();
        let hotkey_error_c = hotkey_error.clone();
        ui.on_apply_hotkey(move || {
            let Some(u) = ui_w.upgrade() else { return };
            match hotkey::Combo::parse(&u.get_hotkey_text()) {
                Ok(combo) => apply_hotkey_combo(
                    &u,
                    combo,
                    &cfg_c,
                    &hk,
                    &tray_w,
                    &hotkey_error_c,
                ),
                Err(e) => {
                    u.set_status(e.into());
                }
            }
        });
    }

    // ---- 录制快捷键：临时钩子捕获键盘组合或鼠标中键 / 侧键，结束后自动应用 ----
    {
        let ui_w = ui.as_weak();
        let hk = hotkey_cell.clone();
        let rec_slot = hotkey_record.clone();
        let cfg_c = cfg.clone();
        let tray_w = tray.as_weak();
        let hotkey_error_c = hotkey_error.clone();
        ui.on_toggle_hotkey_record(move || {
            let Some(u) = ui_w.upgrade() else { return };
            // 已有进行中的录制 → 这次点击是「取消」
            if let Ok(g) = rec_slot.try_borrow() {
                if let Some(rec) = g.as_ref() {
                    rec.cancel();
                    return;
                }
            }
            // 录制期间暂停现有热键触发（注册与鼠标监听保持原样）
            if let Some(h) = hk.borrow().as_ref() {
                h.pause();
            }
            // on_end 在录制线程里调用；把界面操作留给 UI 线程的 thread_local 回调
            let epoch = RECORD_EPOCH.fetch_add(1, Ordering::Relaxed);
            {
                let ui_w2 = ui_w.clone();
                let hk2 = hk.clone();
                let rec_slot2 = rec_slot.clone();
                let cfg_c2 = cfg_c.clone();
                let tray_w2 = tray_w.clone();
                let hotkey_error2 = hotkey_error_c.clone();
                RECORD_END.with(|slot| {
                    *slot.borrow_mut() = Some((
                        epoch,
                        Rc::new(move |end: hotkey_record::RecordEnd| {
                            let _ = rec_slot2.borrow_mut().take();
                            let Some(u) = ui_w2.upgrade() else {
                                // 窗口已经关闭：只负责把热键恢复
                                if let Some(h) = hk2.borrow().as_ref() {
                                    h.resume();
                                }
                                return;
                            };
                            u.set_hotkey_recording(false);
                            match end {
                                hotkey_record::RecordEnd::Captured(combo) => {
                                    // 仍处于暂停态时应用，应用完再恢复触发
                                    apply_hotkey_combo(
                                        &u,
                                        combo,
                                        &cfg_c2,
                                        &hk2,
                                        &tray_w2,
                                        &hotkey_error2,
                                    );
                                }
                                hotkey_record::RecordEnd::Error(msg) => {
                                    u.set_status(msg.into());
                                }
                                hotkey_record::RecordEnd::Cancelled => {}
                            }
                            if let Some(h) = hk2.borrow().as_ref() {
                                h.resume();
                            }
                        }),
                    ));
                });
            }
            let started = hotkey_record::start(move |end| {
                let _ = slint::invoke_from_event_loop(move || {
                    let cb = RECORD_END.with(|slot| {
                        let g = slot.borrow();
                        match g.as_ref() {
                            Some((id, f)) if *id == epoch => Some(f.clone()),
                            _ => None,
                        }
                    });
                    if let Some(f) = cb {
                        f(end);
                    }
                });
            });
            match started {
                Ok(rec) => {
                    u.set_hotkey_recording(true);
                    let _ = rec_slot.borrow_mut().replace(rec);
                    u.set_status("正在录制快捷键…按下键盘组合或鼠标侧键 / 中键".into());
                }
                Err(e) => {
                    if let Some(h) = hk.borrow().as_ref() {
                        h.resume();
                    }
                    u.set_status(e.into());
                }
            }
        });
    }

    // ---- 选择层入口 ----
    {
        let host = picker_host.clone();
        ui.on_open_manager(move || host.open());
    }

    // 反映正在进行的 / 上次的更新状态（窗口重建后不丢）
    if let Ok(st) = update_state.lock() {
        update_sync_ui(&ui, &st);
        sync_update_menu(&st);
    }
    Ok(ui)
}

// ---------- 辅助 ----------

/// 现场枚举显示器并填充「窗口分屏」页与概览卡的显示器信息。
///
/// 只在打开设置窗口 / 切到分屏页 / 点导航时调用（display::enumerate 不装监听、不起线程），
/// 常驻态零开销。分辨率取整屏物理像素，缩放取有效 DPI（96 → 100%）。
fn refresh_monitors(ui: &AppWindow) {
    let list = display::enumerate();
    let mut rows: Vec<MonitorRow> = Vec::with_capacity(list.len());
    let mut parts: Vec<String> = Vec::with_capacity(list.len());
    for m in &list {
        let label = format!("{} #{}", if m.primary { "主屏" } else { "副屏" }, m.index);
        let size = format!(
            "{} × {}",
            m.full.right - m.full.left,
            m.full.bottom - m.full.top
        );
        let scale_pct = (m.dpi as f64 * 100.0 / 96.0).round() as u32;
        rows.push(MonitorRow {
            label: label.clone().into(),
            size: size.clone().into(),
            scale: format!("缩放 {scale_pct}%").into(),
            orientation: if m.landscape() { "横屏" } else { "竖屏" }.into(),
            primary: m.primary,
        });
        // 概览卡的副标题要在一行里放下（超长时卡片内 elide），这里用短标签
        parts.push(format!(
            "{} {size}",
            if m.primary { "主屏" } else { "副屏" }
        ));
    }
    let n = list.len();
    ui.set_monitors(ModelRc::new(VecModel::from(rows)));
    ui.set_monitor_info(
        if n == 0 {
            "未检测到显示器".to_string()
        } else {
            format!("{n} 台显示器 · Fill 模式")
        }
        .into(),
    );
    ui.set_monitor_summary(
        if n == 0 {
            "未检测到显示器".to_string()
        } else {
            format!("{n} 台显示器：{}", parts.join(" · "))
        }
        .into(),
    );
}

/// 应用一个已解析好的热键组合：成功即写配置、刷新键帽与托盘提示；
/// 失败保留旧热键并更新错误横幅。供「应用」按钮与录制结束共用。
fn apply_hotkey_combo(
    u: &AppWindow,
    combo: hotkey::Combo,
    cfg: &Arc<Mutex<AppConfig>>,
    hk: &Rc<RefCell<Option<hotkey::Handle>>>,
    tray_w: &slint::Weak<AppTray>,
    hotkey_error: &Arc<Mutex<String>>,
) {
    let label = combo.label();
    // hotkey::Handle::set 是"先探后换"：新手势占不住时旧热键原样保留，
    // 所以这里的失败提示能说"仍在用 X"，不会出现"改键失败顺便把热键弄丢"。
    let res = match hk.borrow().as_ref() {
        Some(h) => h.set(combo),
        None => Err("热键线程没有启动".into()),
    };
    // 启动时就没占住（held=false）时说"仍用 X"是错的，那会把用户绕进去
    let still_held = hk.borrow().as_ref().map(|h| h.held()).unwrap_or(false);
    match res {
        Ok(()) => {
            HOTKEY_LABEL.with(|h| *h.borrow_mut() = label.clone());
            u.set_hotkey_text(label.clone().into());
            set_hotkey_display(u, &label);
            // 改键立即落盘：热键是高频操作，不该依赖用户再点一次"保存设置"
            if let Ok(mut c) = cfg.lock() {
                c.hotkey = label.clone();
                config::save(&c);
            }
            u.set_hotkey_error("".into());
            if let Ok(mut g) = hotkey_error.lock() {
                g.clear();
            }
            if let Some(t) = tray_w.upgrade() {
                t.set_tip("Multipane".into());
            }
            u.set_status(format!("分屏快捷键已改为 {label}").into());
        }
        Err(_) => {
            let still = HOTKEY_LABEL.with(|h| h.borrow().clone());
            let hint = hotkey_hint(combo);
            let msg = if still_held {
                format!("{hint}（仍用 {still}）")
            } else {
                hint.clone()
            };
            if let Ok(mut g) = hotkey_error.lock() {
                *g = msg.clone();
            }
            u.set_hotkey_error(msg.into());
            u.set_status(
                if still_held {
                    format!("改键失败，仍使用 {still}")
                } else {
                    "改键失败，当前没有可用热键".to_string()
                }
                .into(),
            );
        }
    }
}

/// 把生效热键同步到界面：概览卡文字 + 「窗口分屏」页的键帽。
/// 只在启动 / 改键成功后调用，输入框里未应用的半截内容不会影响键帽。
fn set_hotkey_display(ui: &AppWindow, label: &str) {
    ui.set_hotkey_active(label.into());
    let keys: Vec<SharedString> = label
        .split('+')
        .map(|k| k.trim().to_string().into())
        .collect();
    ui.set_hotkey_keys(ModelRc::new(VecModel::from(keys)));
}

/// 自检截图的输出路径：默认放系统临时目录下的 multipane-e2e，
/// 可用环境变量 MULTIPANE_SHOT_DIR 指到别处（生成 README 截图时指向 docs/）。
fn shot_path(name: &str) -> String {
    let dir = match std::env::var("MULTIPANE_SHOT_DIR") {
        Ok(d) if !d.trim().is_empty() => PathBuf::from(d),
        _ => std::env::temp_dir().join("multipane-e2e"),
    };
    let _ = std::fs::create_dir_all(&dir);
    dir.join(name).to_string_lossy().to_string()
}

fn file_name_of(path: &str) -> String {
    PathBuf::from(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// 系统任务栏是否为浅色。白色单色图标在浅色任务栏上等于隐形，所以按主题换深/浅两版。
/// 读不到就按深色处理（Win10/11 默认与绝大多数用户的实际设置都是深色任务栏）。
fn taskbar_is_light() -> bool {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_value::<u32, _>("SystemUsesLightTheme"))
        .map(|v| v == 1)
        .unwrap_or(false)
}

/// 显示设置窗口并置前，含初始尺寸（best-effort）。
///
/// **尺寸这条链路实测过四种写法，只有一条事实成立**，记下来免得再试：
/// 1. `set_size(LogicalSize)`：窗口刚创建时 scale factor 还是 1.0，780x800 被当物理像素
///    设进去，125% 下只剩 624x640 逻辑像素，比 min-width 还小 —— 底部整排被裁；
/// 2. `set_size(PhysicalSize)` + `GetDpiForWindow` 换算：确实生效（实测 after=975x1000）；
/// 3. Win32 `SetWindowPos` 在 120/350/700/1500/3000ms 补设：也生效，但每次排版后
///    都被内容 preferred 拉回到 635x670；
/// 4. `preferred-width/height` 写在根 Rectangle 或 VerticalLayout 上：不被采纳。
///
/// 结论：这个界面的窗口尺寸由内容 preferred 决定，程序改不动。所以这里只留一次
/// best-effort 的 `set_size`，**真正保证底部可见的是布局** —— 网格 ListView 加了
/// `min-height: 0px`，窗口再矮它自己压缩滚动，状态栏、快捷键行、冲突横幅、底部按钮
/// 永远排得下（v0.4.6 及以前没有这一条，才会整排被裁在窗口外）。
///
/// 抽成函数是因为它有两个调用点：正常启动，和"热键被占用，静默启动也要把人叫出来"。
fn show_settings_window(ui: &AppWindow) {
    refresh_monitors(ui);
    // 只有本次新建的窗口才居中：已经开着时再点「打开设置」只置前，不把用户
    // 自己拖过的位置挪走。
    let first_show = !ui.window().is_visible();
    if first_show {
        // show 之前先按系统 DPI 估个居中位置交给 Slint：原生窗口一建出来就在屏幕
        // 中央附近，不会先闪一下系统默认位置再跳过来（稍后 30ms 再按实际外框校准）。
        let sf = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() } as f32 / 96.0;
        let w = (DEFAULT_WIN_W * sf).round() as i32;
        let h = (DEFAULT_WIN_H * sf).round() as i32;
        if let Some((x, y)) = winutil::center_pos_on_cursor_monitor(w, h) {
            ui.window().set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    if let Err(e) = ui.show() {
        config::log_line(&format!("show settings failed: {e}"));
        return;
    }
    if first_show {
        // 句柄已经就绪（多数情况 show 后同步建好）就当场设尺寸+居中，避免首帧
        // 先在默认位置露一下；还没建好则由下面的 30ms 定时补上。
        if let Some(hwnd) = window::slint_window_hwnd(&ui.window()) {
            ui.window().set_size(wanted_physical_size(hwnd));
            winutil::center_on_cursor_monitor(hwnd);
        }
        // 原生窗口在 show 之后才建出来：先等句柄出现设好目标尺寸并居中一次，
        // set_size 生效后再按实际外框补一次居中（系统边框宽度算在里面才正）。
        let ui_size = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(30), move || {
            if let Some(u) = ui_size.upgrade() {
                let Some(hwnd) = window::slint_window_hwnd(&u.window())
                    .or_else(|| window::find_own_window(APP_TITLE))
                else {
                    return;
                };
                u.window().set_size(wanted_physical_size(hwnd));
                winutil::center_on_cursor_monitor(hwnd);
            }
        });
        let ui_center = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(90), move || {
            if let Some(u) = ui_center.upgrade() {
                if let Some(hwnd) = window::slint_window_hwnd(&u.window())
                    .or_else(|| window::find_own_window(APP_TITLE))
                {
                    winutil::center_on_cursor_monitor(hwnd);
                }
            }
        });
    } else {
        let ui_size = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(30), move || {
            if let Some(u) = ui_size.upgrade() {
                let Some(hwnd) = window::slint_window_hwnd(&u.window())
                    .or_else(|| window::find_own_window(APP_TITLE))
                else {
                    return;
                };
                u.window().set_size(wanted_physical_size(hwnd));
            }
        });
    }
    winutil::bring_to_front(APP_TITLE);
}

/// 设置窗口的目标尺寸（物理像素）。
///
/// DPI 取**窗口自己**的 `GetDpiForWindow`，不用 `display::enumerate()` 的 dpi 字段：
/// 实测同一时刻前者 120、后者 96（枚举那条路拿的是设备/系统口径），差 25% 就是
/// 底部按钮被裁一半。窗口还没有句柄时才退回系统 DPI。
fn wanted_physical_size(hwnd: windows::Win32::Foundation::HWND) -> slint::PhysicalSize {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    let sf = if dpi >= 48 { dpi as f32 / 96.0 } else { 1.0 };
    slint::PhysicalSize::new(
        (DEFAULT_WIN_W * sf).round() as u32,
        (DEFAULT_WIN_H * sf).round() as u32,
    )
}

/// 热键失败时给用户看的一句话：错因 + 一个**实测空闲**的替代组合。
///
/// 只说"被占用了"没用 —— 用户不知道改成什么。这里现场探测几个常用组合
/// （`probe` 是试注册后立刻注销，不影响任何现有热键）。
///
/// 文案要短：它显示在 40px 高的状态栏里（单行 elide），太长会被截成半句。
fn hotkey_hint(combo: hotkey::Combo) -> String {
    match hotkey::suggest_free(combo) {
        // 文案必须"照做就能成"：输入框里还是旧组合，所以要说清"先填这个"
        Some(c) => format!(
            "{} 被占用，可填入 {} 后点「应用」",
            combo.label(),
            c.label()
        ),
        None => format!("{} 被占用，请换一个组合后点「应用」", combo.label()),
    }
}

/// 热键没占住时的后台重试：每 20 秒一次，最多 10 分钟。
///
/// 用独立线程而不是 Slint `Timer`：Timer 每拍都会唤醒事件循环触发整帧重绘
/// （0.4.5 实测 1.5~2.3ms/次），而这件事只在"热键压根没生效"时才有意义。
/// 成功后清掉横幅、恢复托盘提示，并留一行日志说明是自动恢复的。
fn spawn_hotkey_retry(
    h: hotkey::Handle,
    combo: hotkey::Combo,
    ui: UiHandle,
    tray: slint::Weak<AppTray>,
    hotkey_error: Arc<Mutex<String>>,
) {
    std::thread::Builder::new()
        .name("hotkey-retry".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            for _ in 0..30 {
                std::thread::sleep(Duration::from_secs(20));
                if h.held() {
                    break;
                }
                if h.set(combo).is_ok() {
                    let label = combo.label();
                    config::log_line(&format!("热键重试成功：{label}（此前被占用）"));
                    if let Ok(mut g) = hotkey_error.lock() {
                        g.clear();
                    }
                    let weak = ui.current();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = weak.and_then(|w| w.upgrade()) {
                            u.set_hotkey_error("".into());
                            u.set_status(format!("分屏快捷键 {label} 已恢复").into());
                        }
                        if let Some(t) = tray.upgrade() {
                            t.set_tip("Multipane".into());
                        }
                    });
                    break;
                }
            }
        })
        .ok();
}

fn sync_tray(tray: &AppTray, paused: bool, enabled: bool) {
    tray.set_paused(paused);
    // 不改 tooltip：热键冲突时那句警告要一直留着，直到热键恢复
    tray.set_pause_label(
        if !enabled {
            "壁纸功能已关闭"
        } else if paused {
            "恢复轮播"
        } else {
            "暂停轮播"
        }
        .into(),
    );
}

// ---------- 手动检查更新 ----------

const UP_IDLE: u8 = 0;
const UP_CHECKING: u8 = 1;
const UP_UPTODATE: u8 = 2;
const UP_AVAILABLE: u8 = 3;
const UP_DOWNLOADING: u8 = 4;
const UP_VERIFYING: u8 = 5;
const UP_INSTALLING: u8 = 6;
const UP_ERROR: u8 = 7;

struct UpdateUiState {
    generation: u64,
    phase: u8,
    info: Option<update::UpdateInfo>,
    can_install: bool,
    error: String,
    progress: i32,
    cancel: Arc<AtomicBool>,
    /// 上次成功检查的来源与时间说明，如「通过加速镜像 gh-proxy.com 检查 · 09:52」
    source_line: String,
}

impl UpdateUiState {
    fn new() -> Self {
        Self {
            generation: 0,
            phase: UP_IDLE,
            info: None,
            can_install: false,
            error: String::new(),
            progress: -1,
            cancel: Arc::new(AtomicBool::new(false)),
            source_line: String::new(),
        }
    }
}

thread_local! {
    /// 托盘右键菜单的弱引用：更新检查完成后（窗口可能没开）同步「发现新版本」入口
    static TRAY_MENU: RefCell<Option<slint::Weak<TrayMenu>>> = const { RefCell::new(None) };
}

/// 本地时间 HH:MM（只用 Win32，不引入时间 crate）。
fn local_hhmm() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}:{:02}", t.wHour, t.wMinute)
}

fn update_source_line(source: &str) -> String {
    if source == update::OFFICIAL_SOURCE {
        format!("通过 GitHub 官方直连检查 · {}", local_hhmm())
    } else {
        format!("通过加速镜像 {} 检查 · {}", source, local_hhmm())
    }
}

/// 把「发现新版本」同步到托盘右键菜单顶部入口（已进入下载/安装则收起该入口）。
fn sync_update_menu(st: &UpdateUiState) {
    let label = if st.phase == UP_AVAILABLE {
        st.info
            .as_ref()
            .filter(|i| i.has_update)
            .map(|i| format!("发现新版本 v{}…", i.latest_version))
    } else {
        None
    };
    TRAY_MENU.with(|cell| {
        let Some(m) = cell.borrow().as_ref().and_then(|w| w.upgrade()) else {
            return;
        };
        match label {
            Some(text) => {
                m.set_has_update(true);
                m.set_update_label(text.into());
            }
            None => {
                m.set_has_update(false);
                m.set_update_label("".into());
            }
        }
    });
}

/// 当前 exe 所在目录是否允许自动安装（排除开发目录、检查可写）。
fn update_install_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法定位安装目录".to_string())?
        .to_path_buf();
    let lower = dir.to_string_lossy().to_ascii_lowercase();
    if lower.contains("\\target\\") || lower.contains("/target/") {
        return Err("当前从开发目录运行".into());
    }
    let probe = dir.join(".multipane-update-write-test");
    match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(dir)
        }
        Err(e) => Err(format!("安装目录不可写：{e}")),
    }
}

fn update_sync_ui(ui: &AppWindow, st: &UpdateUiState) {
    let (status, button, tone, progress, busy, can_install, notes, detail): (
        String,
        &str,
        &str,
        i32,
        bool,
        bool,
        String,
        String,
    ) = match st.phase {
        UP_CHECKING => (
            "正在检查更新…".into(),
            "检查中…",
            "muted",
            -1,
            true,
            false,
            String::new(),
            String::new(),
        ),
        UP_UPTODATE => (
            format!("已是最新版本 v{}", update::CURRENT_VERSION),
            "检查更新",
            "ok",
            -1,
            false,
            false,
            String::new(),
            st.source_line.clone(),
        ),
        UP_AVAILABLE => {
            let ver = st
                .info
                .as_ref()
                .map(|i| i.latest_version.as_str())
                .unwrap_or("");
            let notes = st
                .info
                .as_ref()
                .map(|i| i.notes.clone())
                .unwrap_or_default();
            if st.can_install {
                (
                    format!("发现新版本 v{ver}"),
                    "立即更新",
                    "accent",
                    -1,
                    false,
                    true,
                    notes,
                    st.source_line.clone(),
                )
            } else {
                (
                    format!("发现新版本 v{ver}（当前目录不支持自动安装）"),
                    "检查更新",
                    "accent",
                    -1,
                    false,
                    false,
                    notes,
                    st.source_line.clone(),
                )
            }
        }
        UP_DOWNLOADING => {
            let ver = st
                .info
                .as_ref()
                .map(|i| i.latest_version.as_str())
                .unwrap_or("");
            (
                format!("正在下载更新 v{ver} · {}%", st.progress.max(0)),
                "下载中…",
                "accent",
                st.progress,
                true,
                false,
                String::new(),
                st.source_line.clone(),
            )
        }
        UP_VERIFYING => (
            "正在校验并解压更新包…".into(),
            "校验中…",
            "accent",
            97,
            true,
            false,
            String::new(),
            st.source_line.clone(),
        ),
        UP_INSTALLING => (
            "正在安装并重启，请稍候…".into(),
            "安装中…",
            "accent",
            100,
            true,
            false,
            String::new(),
            st.source_line.clone(),
        ),
        UP_ERROR => (
            st.error.clone(),
            "重试",
            "err",
            -1,
            false,
            false,
            String::new(),
            String::new(),
        ),
        _ => (
            "尚未检查更新".into(),
            "检查更新",
            "muted",
            -1,
            false,
            false,
            String::new(),
            String::new(),
        ),
    };
    ui.set_update_status(status.into());
    ui.set_update_button(button.into());
    ui.set_update_tone(tone.into());
    ui.set_update_progress(progress);
    ui.set_update_busy(busy);
    ui.set_update_can_install(can_install);
    ui.set_update_notes(notes.into());
    ui.set_update_source_line(detail.into());
}

fn update_post(
    ui_w: UiHandle,
    state: Arc<Mutex<UpdateUiState>>,
    token: u64,
    f: impl FnOnce(&mut UpdateUiState) + Send + 'static,
) {
    let _ = slint::invoke_from_event_loop(move || {
        // 先更新共享状态（窗口没开也要生效，自动检查与托盘入口依赖它），
        // 再同步托盘菜单；当前有设置窗口时同步到界面，没开则等下次打开时刷新。
        let mut st = state.lock().unwrap();
        if st.generation != token {
            return;
        }
        f(&mut st);
        sync_update_menu(&st);
        if let Some(u) = ui_w.current().and_then(|w| w.upgrade()) {
            update_sync_ui(&u, &st);
        }
    });
}

/// 开始一次检查的状态准备。`auto = true` 只会在尚未检查过时静默启动；
/// 手动检查可从前一次结果/错误重新开始，正在检查/下载/安装中则忽略。
fn update_begin(
    state: &Arc<Mutex<UpdateUiState>>,
    auto: bool,
    ui: Option<&AppWindow>,
) -> Option<u64> {
    let mut st = state.lock().unwrap();
    if auto {
        if st.phase != UP_IDLE {
            return None;
        }
    } else if matches!(st.phase, UP_CHECKING | UP_DOWNLOADING | UP_VERIFYING | UP_INSTALLING) {
        return None;
    }
    let old = std::mem::replace(&mut st.cancel, Arc::new(AtomicBool::new(false)));
    old.store(true, Ordering::Relaxed);
    st.generation = st.generation.wrapping_add(1);
    st.phase = UP_CHECKING;
    st.progress = -1;
    st.can_install = false;
    st.error.clear();
    st.info = None;
    st.source_line.clear();
    sync_update_menu(&st);
    if let Some(u) = ui {
        update_sync_ui(u, &st);
    }
    Some(st.generation)
}

/// 执行检查并在 UI 线程落状态；`auto = true` 失败时静默恢复未检查状态，只写日志。
fn update_run_check(state: Arc<Mutex<UpdateUiState>>, token: u64, auto: bool, ui_w: UiHandle) {
    let mirror_first = config::load().mirror_first();
    let res = update::check_updates(None, mirror_first);
    match &res {
        Ok(i) => config::log_line(&format!(
            "update: {}check ok latest={} has_update={} source={}",
            if auto { "auto " } else { "" },
            i.latest_version,
            i.has_update,
            i.source
        )),
        Err(e) => config::log_line(&format!(
            "update: {}check failed: {e}",
            if auto { "auto " } else { "" }
        )),
    }
    let _ = slint::invoke_from_event_loop(move || {
        let mut st = state.lock().unwrap();
        if st.generation != token || st.phase != UP_CHECKING {
            return;
        }
        match res {
            Ok(info) => {
                let line = update_source_line(&info.source);
                if info.has_update {
                    st.can_install = update_install_dir().is_ok();
                    st.phase = UP_AVAILABLE;
                } else {
                    st.can_install = false;
                    st.phase = UP_UPTODATE;
                }
                st.source_line = line;
                st.info = Some(info);
            }
            Err(e) => {
                if auto {
                    // 静默失败：不弹窗、不变红、不更改状态栏
                    st.phase = UP_IDLE;
                    st.progress = -1;
                    st.can_install = false;
                    st.error.clear();
                    st.info = None;
                    st.source_line.clear();
                } else {
                    st.phase = UP_ERROR;
                    st.error = e;
                    st.can_install = false;
                    st.source_line.clear();
                }
            }
        }
        sync_update_menu(&st);
        if let Some(u) = ui_w.current().and_then(|w| w.upgrade()) {
            update_sync_ui(&u, &st);
        }
    });
}

fn update_start_check(ui: &AppWindow, state: &Arc<Mutex<UpdateUiState>>, ui_handle: UiHandle) {
    let Some(token) = update_begin(state, false, Some(ui)) else {
        return;
    };
    let state_c = state.clone();
    let _ = std::thread::Builder::new()
        .name("update-check".into())
        .stack_size(512 * 1024)
        .spawn(move || update_run_check(state_c, token, false, ui_handle));
}

/// 启动时自动检查：延迟约 8 秒后静默检查一次（由调用方按配置决定是否启用），
/// 只用一次性线程，不新增常驻线程，也不拖慢启动。
fn update_schedule_auto_check(state: Arc<Mutex<UpdateUiState>>, ui_handle: UiHandle) {
    let _ = std::thread::Builder::new()
        .name("update-auto".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(8));
            let Some(token) = update_begin(&state, true, None) else {
                return;
            };
            update_run_check(state, token, true, ui_handle);
        });
}

fn update_start_install(
    ui: &AppWindow,
    state: &Arc<Mutex<UpdateUiState>>,
    silent: bool,
    ui_handle: UiHandle,
) {
    let (token, info, install_dir, cancel) = {
        let mut st = state.lock().unwrap();
        if st.phase != UP_AVAILABLE || !st.can_install {
            return;
        }
        let Some(info) = st.info.clone() else {
            return;
        };
        let Ok(dir) = update_install_dir() else {
            st.phase = UP_ERROR;
            st.error = "安装目录不可写，无法自动更新。".into();
            st.can_install = false;
            update_sync_ui(ui, &st);
            return;
        };
        let old = std::mem::replace(&mut st.cancel, Arc::new(AtomicBool::new(false)));
        old.store(true, Ordering::Relaxed);
        let cancel = st.cancel.clone();
        st.phase = UP_DOWNLOADING;
        st.progress = 0;
        st.can_install = false;
        update_sync_ui(ui, &st);
        sync_update_menu(&st);
        (st.generation, info, dir, cancel)
    };

    let ui_w = ui_handle;
    let state_c = state.clone();
    let _ = std::thread::Builder::new()
        .name("update-dl".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            let fail = |ui_w: UiHandle,
                        state_c: Arc<Mutex<UpdateUiState>>,
                        msg: String| {
                update_post(ui_w, state_c, token, move |st| {
                    if st.phase == UP_DOWNLOADING || st.phase == UP_VERIFYING {
                        st.phase = UP_ERROR;
                        st.error = msg;
                        st.can_install = false;
                        st.progress = -1;
                    }
                });
            };
            let pid = std::process::id();
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let zip = std::env::temp_dir().join(format!(
                "Multipane-update-{}-{pid}-{stamp}.zip",
                info.latest_version
            ));
            let staging_root = std::env::temp_dir().join(format!(
                "Multipane-update-{}-{pid}-{stamp}",
                info.latest_version
            ));
            let mut last_pct: i32 = -1;
            let ui_p = ui_w.clone();
            let state_p = state_c.clone();
            let mut cb = |pct: u32| {
                let p = pct.min(96) as i32;
                if p == last_pct {
                    return;
                }
                last_pct = p;
                let ui_w = ui_p.clone();
                let state_c = state_p.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = ui_w.current().and_then(|w| w.upgrade()) else {
                        return;
                    };
                    let mut st = state_c.lock().unwrap();
                    if st.generation != token || st.phase != UP_DOWNLOADING {
                        return;
                    }
                    st.progress = p;
                    update_sync_ui(&u, &st);
                });
            };
            let mirror_first = config::load().mirror_first();
            if let Err(e) = update::download_zip(&info, &zip, &cancel, &mut cb, mirror_first) {
                let _ = std::fs::remove_file(&zip);
                fail(ui_w, state_c, format!("下载失败：{e}"));
                return;
            }
            update_post(ui_w.clone(), state_c.clone(), token, |st| {
                if st.phase == UP_DOWNLOADING {
                    st.phase = UP_VERIFYING;
                    st.progress = 97;
                }
            });
            let staged_exe = match update::extract_and_validate(&zip, &info.latest_version, &staging_root) {
                Ok(p) => p,
                Err(e) => {
                    let _ = std::fs::remove_file(&zip);
                    let _ = std::fs::remove_dir_all(&staging_root);
                    fail(ui_w, state_c, format!("更新包处理失败：{e}"));
                    return;
                }
            };
            let _ = std::fs::remove_file(&zip);
            let Some(src_dir) = staged_exe.parent().map(|p| p.to_path_buf()) else {
                let _ = std::fs::remove_dir_all(&staging_root);
                fail(ui_w, state_c, "更新包目录异常。".into());
                return;
            };
            update_post(ui_w.clone(), state_c.clone(), token, |st| {
                if st.phase == UP_VERIFYING {
                    st.phase = UP_INSTALLING;
                    st.progress = 100;
                }
            });
            let mut args: Vec<String> = vec![
                "--apply-update".into(),
                pid.to_string(),
                install_dir.to_string_lossy().into_owned(),
                src_dir.to_string_lossy().into_owned(),
            ];
            if silent {
                args.push("--silent".into());
            }
            match std::process::Command::new(&staged_exe)
                .args(&args)
                .current_dir(&src_dir)
                .spawn()
            {
                Ok(_) => {
                    config::log_line(&format!(
                        "update: relay spawned v{} -> {}",
                        info.latest_version,
                        install_dir.display()
                    ));
                    // 留出一点时间让 UI 画出「正在安装并重启」
                    std::thread::sleep(Duration::from_millis(450));
                    std::process::exit(0);
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&staging_root);
                    fail(ui_w, state_c, format!("无法启动更新程序：{e}"));
                }
            }
        });
}

// ---------- 自绘托盘菜单 ----------

/// 主窗口初始尺寸（逻辑像素）。app.slint 里不写死尺寸，只为让窗口可调整。
const DEFAULT_WIN_W: f32 = 1180.0;
const DEFAULT_WIN_H: f32 = 780.0;

/// 设置窗口标题。与 ui/app.slint 里 `AppWindow.title` 保持一致：
/// winutil::bring_to_front 靠标题 FindWindow 找窗口，两处不同名就置前失败。
const APP_TITLE: &str = "Multipane";

/// 与 ui/app.slint 里 `TrayMenu` 的 width / height 保持一致（逻辑像素）
const MENU_W: f32 = 190.0;
const MENU_H: f32 = 251.0;

/// 菜单窗口运行时状态：HWND 懒获取、开关状态、失焦轮询计时器。
/// 计时器只在菜单打开期间运行，关掉就停，空闲时零唤醒。
struct MenuState {
    hwnd: Cell<isize>,
    open: Cell<bool>,
    timer: slint::Timer,
    /// 失焦自动收起。真实运行要开；`--menu-open` / `--menu-shot` 这类开发命令关掉，
    /// 否则从命令行启动时进程拿不到前台（SetForegroundWindow 被系统拦），
    /// 菜单刚摊开就被轮询收走，根本截不到图。
    keep_open: bool,
}

fn sync_menu(menu: &TrayMenu, paused: bool, enabled: bool) {
    menu.set_paused(paused);
    menu.set_wallpaper_enabled(enabled);
    menu.set_pause_label(if paused { "恢复轮播" } else { "暂停轮播" }.into());
}

fn menu_toggle(st: &Rc<MenuState>, menu: &TrayMenu) {
    if st.open.get() {
        // 再点一次托盘图标 = 收起
        menu_hide(st, menu);
        return;
    }

    let mut raw = st.hwnd.get();
    if raw == 0 {
        // 首次：show 一次拿到 HWND，套上 DWM 圆角，再藏回去
        let _ = menu.show();
        if let Some(h) = tray_menu::find_menu_window() {
            raw = h.0 as isize;
            st.hwnd.set(raw);
            tray_menu::style_rounded(h);
        }
        let _ = menu.hide();
        if raw == 0 {
            config::log_line("menu window handle 拿不到，右键菜单不可用");
            return;
        }
    }

    let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
    let scale = menu.window().scale_factor();
    let w = (MENU_W * scale).round() as i32;
    // 有「发现新版本」入口时菜单多一行（与 ui/app.slint 里 TrayMenu 的 height 条件一致）
    let logical_h = if menu.get_has_update() { MENU_H + 34.0 } else { MENU_H };
    let h = (logical_h * scale).round() as i32;
    // 窗口此时是隐藏的，先摆位再显示，避免出现在默认位置再跳一下
    tray_menu::place_near_cursor(hwnd, w, h);
    menu.set_shown(false);
    let _ = menu.show();
    tray_menu::activate(hwnd);
    st.open.set(true);

    // 下一帧再置 true，入场动画才有起点
    let menu_w = menu.as_weak();
    slint::Timer::single_shot(Duration::from_millis(16), move || {
        if let Some(m) = menu_w.upgrade() {
            m.set_shown(true);
        }
    });

    // 失焦即收：120ms 轮询前台窗口，比装全局钩子便宜得多
    if !st.keep_open {
        return;
    }
    let st_weak = Rc::downgrade(st);
    let menu_w2 = menu.as_weak();
    st.timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(120),
        move || {
            let Some(st) = st_weak.upgrade() else { return };
            let mine = st.hwnd.get();
            let fg = tray_menu::foreground();
            if mine == 0 || fg.0 as isize != mine {
                if let Some(m) = menu_w2.upgrade() {
                    menu_hide(&st, &m);
                }
            }
        },
    );
}

fn menu_hide(st: &Rc<MenuState>, menu: &TrayMenu) {
    if !st.open.get() {
        return;
    }
    st.timer.stop();
    st.open.set(false);
    menu.set_shown(false);
    let _ = menu.hide();
}

pub(crate) fn p_hotkey_label() -> String {
    HOTKEY_LABEL.with(|h| h.borrow().clone())
}

thread_local! {
    static HOTKEY_LABEL: RefCell<String> = const { RefCell::new(String::new()) };
}

/// 等托盘隐藏窗口出现后装上右键 hook，最多重试 `left` 次（每次 100ms）。
/// `then` 在装成功后调用一次（自测用）。
fn arm_hook(
    menu: slint::Weak<TrayMenu>,
    st: Rc<MenuState>,
    then: Option<Rc<dyn Fn()>>,
    left: u32,
) {
    if left == 0 {
        config::log_line("托盘右键 hook 未装上（隐藏窗口一直没出现），右键退回原生菜单");
        return;
    }

    let on_rc: Rc<dyn Fn()> = {
        let menu_w = menu.clone();
        let st_c = st.clone();
        Rc::new(move || {
            if let Some(m) = menu_w.upgrade() {
                menu_toggle(&st_c, &m);
            }
        })
    };

    if tray_menu::install_hook(on_rc) {
        if let Some(f) = then {
            f();
        }
        return;
    }

    slint::Timer::single_shot(Duration::from_millis(100), move || {
        arm_hook(menu, st, then, left - 1);
    });
}

/// 重建缩略图数据源与路径索引
fn refresh_list(
    ui: &AppWindow,
    cfg: &AppConfig,
    row_of: &Arc<Mutex<HashMap<String, usize>>>,
    active_row: &Arc<Mutex<Option<usize>>>,
) {
    let files = scanner::scan(&cfg.folder, cfg.recursive);
    let total = files.len();
    let mut items: Vec<WallpaperItem> = Vec::with_capacity(total);
    let mut map: HashMap<String, usize> = HashMap::with_capacity(total);
    let mut active = None;

    for (i, p) in files.iter().enumerate() {
        let path = p.to_string_lossy().to_string();
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let is_active = path == cfg.last_file;
        if is_active {
            active = Some(i);
        }
        map.insert(path.clone(), i);
        items.push(WallpaperItem {
            path: path.into(),
            name: name.into(),
            thumb: Image::default(),
            loaded: false,
            active: is_active,
        });
    }

    let model = ui.get_items();
    if let Some(vm) = model.as_any().downcast_ref::<VecModel<WallpaperItem>>() {
        vm.set_vec(items);
    }
    ui.set_count_info(
        format!(
            "{total} 张图片{}",
            if cfg.recursive { "（含子文件夹）" } else { "" }
        )
        .into(),
    );
    if let Ok(mut m) = row_of.lock() {
        *m = map;
    }
    if let Ok(mut a) = active_row.lock() {
        *a = active;
    }
}

fn row_count(ui: &AppWindow) -> usize {
    let model = ui.get_items();
    model
        .as_any()
        .downcast_ref::<VecModel<WallpaperItem>>()
        .map(|vm| vm.row_count())
        .unwrap_or(0)
}

/// 只改动两个变化行，避免整表重建打断滚动位置
fn mark_active(ui: &AppWindow, old: Option<usize>, new: Option<usize>) {
    let items = ui.get_items();
    let Some(vm) = items.as_any().downcast_ref::<VecModel<WallpaperItem>>() else {
        return;
    };
    for (idx, flag) in [(old, false), (new, true)] {
        let Some(i) = idx else { continue };
        if let Some(mut item) = vm.row_data(i) {
            if item.active != flag {
                item.active = flag;
                vm.set_row_data(i, item);
            }
        }
    }
}

// ---------- 资源生成（保留，仅命令行使用） ----------

fn fill_rect(
    img: &mut image::RgbaImage,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    c: image::Rgba<u8>,
) {
    let (iw, ih) = img.dimensions();
    for yy in y..(y + h).min(ih) {
        for xx in x..(x + w).min(iw) {
            img.put_pixel(xx, yy, c);
        }
    }
}

fn gen_assets() -> Result<(), Box<dyn std::error::Error>> {
    use image::{Rgba, RgbaImage};
    std::fs::create_dir_all("assets")?;

    let teal = Rgba([14, 116, 144, 255]);
    let mut icon = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
    fill_rect(&mut icon, 4, 18, 26, 20, teal);
    fill_rect(&mut icon, 34, 18, 26, 20, teal);
    fill_rect(&mut icon, 14, 44, 36, 5, teal);
    icon.save("assets/tray.png")?;

    let (w, h) = (3840u32, 2160u32);
    let mut wp = RgbaImage::from_pixel(w, h, Rgba([18, 24, 38, 255]));
    let grid = Rgba([40, 52, 72, 255]);
    for x in (0..w).step_by(240) {
        for y in 0..h {
            wp.put_pixel(x, y, grid);
        }
    }
    for y in (0..h).step_by(240) {
        for x in 0..w {
            wp.put_pixel(x, y, grid);
        }
    }
    fill_rect(&mut wp, 60, 60, 520, 520, Rgba([220, 38, 38, 255]));
    fill_rect(&mut wp, w - 580, h - 580, 520, 520, Rgba([22, 163, 74, 255]));
    fill_rect(&mut wp, 0, h / 2 - 30, w, 60, Rgba([250, 204, 21, 255]));
    fill_rect(&mut wp, w / 2 - 30, 0, 60, h, Rgba([250, 204, 21, 255]));
    wp.save("assets/test-wallpaper.png")?;

    println!("assets generated: tray.png, test-wallpaper.png (3840x2160)");
    Ok(())
}

/// 开发用：生成一组颜色各异的测试壁纸，便于验证网格缩略图与轮播顺序
fn gen_test_folder(dir: &str) -> Result<(), Box<dyn std::error::Error>> {
    use image::{Rgba, RgbaImage};
    std::fs::create_dir_all(dir)?;
    let palette: [(u8, u8, u8); 9] = [
        (28, 42, 74),
        (74, 28, 42),
        (28, 74, 52),
        (74, 62, 28),
        (44, 28, 74),
        (28, 66, 74),
        (74, 34, 28),
        (52, 74, 28),
        (36, 36, 40),
    ];
    let (w, h) = (2560u32, 1440u32);
    for (i, (r, g, b)) in palette.iter().enumerate() {
        let mut img = RgbaImage::from_pixel(w, h, Rgba([*r, *g, *b, 255]));
        // 左上角色块 + 逐步增大的方块，缩略图上能一眼区分序号
        let block = 120 + (i as u32) * 90;
        fill_rect(&mut img, 80, 80, block, block, Rgba([250, 204, 21, 255]));
        fill_rect(&mut img, 0, h - 40, w, 40, Rgba([255, 255, 255, 60]));
        let name = format!("{dir}\\wall-{:02}.png", i + 1);
        img.save(&name)?;
        println!("{name}");
    }
    Ok(())
}
