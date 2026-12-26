# Multipane（多格）

> 轻量的多屏管理与壁纸同步工具：多屏同图轮播 + 任意窗口一键分屏摆放。
> Rust + Slint，单文件 exe，无运行时依赖，默认不联网、无遥测、无后台服务。

[English](README.en.md) · [更新日志](CHANGELOG.md) · [介绍与下载页](https://ar-yolo.github.io/multipane/) · [宣传视频](https://ar-yolo.github.io/multipane/#video)

![主窗口](docs/main-window.png)

## 宣传视频

[![Multipane 宣传视频：一键摆到对应位置](docs/promo-poster.jpg)](https://ar-yolo.github.io/multipane/#video)

33 秒演示（仅配乐、无旁白）：多屏壁纸同步轮播、窗口一键摆到对应屏幕的全屏或半屏，以及分屏管理界面里的换壁纸、关闭窗口与结束进程。
[在线观看](https://ar-yolo.github.io/multipane/#video) · [1080p MP4](docs/promo-1080p.mp4) · [720p MP4](docs/promo-720p.mp4)

## 项目介绍

Multipane 是一款面向 Windows 10/11 的多屏小工具，只专注两件最常用的事：

1. **多屏壁纸同步与轮播** —— 让每台显示器始终显示同一张壁纸，可按间隔自动轮播，可选同步到锁屏；也可以一键关掉壁纸功能，把它当成纯分屏工具用。
2. **窗口分屏摆放** —— 按 `Ctrl+Alt+Space` 唤起窗口选择层，所有正在运行的程序以真实缩略图卡片列出；点一下（或悬停后选区域），就能把任意窗口摆到任意显示器的全屏、左/右半屏或上/下半屏。

### 为什么选它

- **轻量、低占用**：软件渲染器 + 原生 Win32，不依赖 WebView / Electron / .NET / VC++ 运行库。常驻托盘私有内存约 **6 MB**，打开设置窗口约 **12 MB**，关闭后释放窗口资源回落到 5 MB 左右（任务管理器「内存」约 4~5 MB），空闲 CPU 占用 ≈ 0%；分屏选择层收起后同样释放渲染表面，不会常驻占着约 4 MB 的缓冲区。
- **功能简单克制**：设置采用「侧栏 + 卡片」五页布局（概览 / 壁纸轮播 / 窗口分屏 / 常规设置 / 关于），没有账号、登录、云同步、插件、常驻更新服务；默认不发起任何网络请求，只有你手动点击「检查更新」或开启「启动时自动检查更新」（默认关闭，每次启动只静默检查一次、只提示不自动下载安装）时才联网，不收集任何数据。只把「换壁纸」和「摆窗口」做到顺手。
- **开箱即用**：单个 exe 解压即用，托盘常驻、开机自启、单实例、全局热键可自定义；关闭设置窗口即收进托盘并释放窗口占用的内存。
- **原生体验**：Per-Monitor V2 DPI 感知，混合 DPI 多屏下窗口摆放依然精确贴边；自绘深色托盘菜单与选择层。

## 功能

| 功能 | 说明 |
|---|---|
| 多屏同图 | 逐台显示器通过 `IDesktopWallpaper.SetWallpaper` 写入同一张图，适配任意显示器数量 |
| 锁屏同步 | 换壁纸时一并设置锁屏图片（WinRT `LockScreen`），不需要管理员权限 |
| 定时轮播 | 间隔 1–1440 分钟；按文件名顺序（从上次继续）或随机（避开上一张） |
| 壁纸总开关 | 侧栏底部「启用壁纸」开关立即生效；关闭后轮播、缩略图点击、立即切换、托盘「下一张」、锁屏同步全部停用，且不改动当前桌面壁纸 |
| 文件夹与缩略图 | 自定义图片目录，可选递归子目录；虚拟化缩略图网格，列数随窗口宽度自适应，点击即换图，当前壁纸高亮 |
| 分屏摆放 | `Ctrl+Alt+Space` 唤起选择层，卡片带真实窗口截图；鼠标悬停（或默认选中的第一张）在卡片底部浮出**每块屏幕一行三个区域按钮**：全屏 + 两半，横屏为左/右、竖屏为上/下；点卡片本体 = 主屏全屏；顶部右侧的绿色**「换壁纸」**按钮可立即切下一张壁纸（暂停轮播时也可用，选择层保持打开）；点左上角窗口数胶囊展开/收起快捷键与操作提示（原右上角 `?` 已并入）；顶部按钮统一为 30px 高胶囊 |
| 多屏与翻页 | 区域按实际显示器方向与数量现场生成；每页 6 张卡片，窗口更多时自动分页，翻页不丢窗口、不重置已摆进度 |
| 自动收起 | 主屏两半都分配过且每块副屏至少摆过一个区域，或摆够 3 个不同窗口后自动收起；点击外部、按 `Esc`、再按热键也可收起 |
| 卡片关闭窗口 | 卡片右上角 **×** 向该窗口发送关闭请求（等价于点窗口右上角 ×）：浏览器关整个窗口，多窗口程序只关这一张；确认关闭后卡片移除并补位，选择层保持打开；提权窗口走一次按需提权副本 |
| 卡片结束进程 | 卡片右上角电源按钮（悬停/选中时显示，位于 × 左侧）或右键卡片：先在卡片内弹出二次确认层（红字警示、默认焦点在取消），确认后强制结束该窗口所属的那一个进程（`TerminateProcess`，不走保存流程、不连带子进程）；同 pid 的其它窗口卡片一并移除，选择层保持打开；系统关键进程（explorer.exe、dwm.exe 等）直接拒绝；提权窗口走一次按需提权副本 |
| 按需提权 | 目标是管理员权限窗口时，摆放、关闭或结束进程都会弹一次 UAC，由高权限副本代劳，主程序始终保持普通权限 |
| 热键自定义 | 「窗口分屏」页可手动输入或点「录制」自动识别键盘组合 / 鼠标中键 / 侧键，立即生效；组合被占用时会提示可用组合，并保留旧热键。键盘键需带修饰键，中键需带修饰键，侧键（X1/X2）可单按；录制期间暂停触发并临时拦截按键，结束后钩子立即卸载 |
| 托盘常驻 | 左键双击打开设置（单击不响应），设置窗口首次打开居中显示在光标所在屏幕；右键菜单：打开设置 / 分屏管理 / 下一张 / 暂停·恢复 / 检查更新 / 关于 / 退出（发现新版本时顶部显示「发现新版本」入口）；图标随深浅任务栏主题切换；设置/关于窗口关闭即销毁并释放内存（未保存的修改不保留） |
| 开机自启 | 写入当前用户 `Run` 注册表项，带 `--silent` 静默进托盘 |
| 配置持久化 | `%AppData%\Multipane\config.json` 原子写入；首次启动默认暂停轮播，不擅自改动现有壁纸 |
| 更新通道与校验 | 「关于」页右卡可选「加速镜像优先」（默认：`gh-proxy.com` / `gh-proxy.org`，失败自动回退 GitHub 官方）或「GitHub 直连优先」；清单与安装包按同一线路顺序尝试并自动换线。更新清单强制 Ed25519 验签（公钥内置 exe，私钥离线保存，发版用 `tools/sign-manifest.py`），仍与 GitHub Releases API 对照核对版本与摘要；安装包强制校验 SHA-256 |
| 检查与安装更新 | 「关于」页或托盘右键菜单点「检查更新」：显示结果及本次实际线路（如「通过加速镜像 gh-proxy.com 检查 · 09:52」）；发现新版本后按钮变为「立即更新」、托盘菜单顶部出现入口，下载校验后覆盖原安装目录并自动重启。另有「启动时自动检查更新」开关（默认关闭）：开启后每次启动约 8 秒静默检查一次，只提示不自动下载安装，失败只写日志 |

### 界面预览

| 窗口选择层（悬停显示分屏区域） | 窗口超过 6 个时分页 |
|---|---|
| ![悬停浮层](docs/picker-hover.png) | ![翻页](docs/picker-page2.png) |

| 关于（含 Slint 标识） |
|---|
| ![关于](docs/about.png) |

## 安装

1. 从 [Releases](https://github.com/Ar-yolo/multipane/releases) 下载 `Multipane-v1.3.6-win-x64.zip`。
2. 解压到任意目录，双击 `multipane.exe` 即可（免安装）。
3. 程序未做代码签名，首次运行 Windows SmartScreen 可能提示「已保护你的电脑」，点「更多信息 → 仍要运行」即可。

**系统要求**：Windows 10 / 11 x64，支持 jpg / jpeg / png / bmp / gif 壁纸。

## 使用

- 第一次启动默认**暂停轮播**：在设置里选好壁纸文件夹，点「恢复轮播」才会开始更换壁纸。
- 关掉设置窗口会收进托盘并释放窗口占用的内存（未点「保存设置」的修改不会保留）；要彻底退出请用托盘菜单「退出」。
- 按 `Ctrl+Alt+Space`（可在设置里修改）调出窗口选择层：悬停卡片后点区域按钮，或直接点卡片本体把窗口放到主屏全屏；点卡片右上角 **×** 可关闭该窗口；把鼠标移到卡片上点电源按钮（或直接右键卡片）可强制结束该窗口所属进程（需二次确认）。
- 用动态壁纸工具（如 Wallpaper Engine）时，在设置页取消勾选「启用壁纸」，Multipane 就只保留分屏管理，不会互相抢壁纸。

更详细的上手说明见发布包内的 `使用说明.txt`。

## 命令行

| 参数 | 说明 |
|---|---|
| （无） | 正常启动并显示设置窗口 |
| `--silent` / `--tray-only` | 只进托盘，不打开窗口（开机自启用） |
| `--status` | 打印每台显示器当前生效的壁纸路径 |
| `--monitors` | 打印换壁纸接口看到的显示器设备路径 |
| `--apply <图片>` | 立即把指定图片应用到所有显示器 |
| `--lock <图片>` | 只设置锁屏图片 |
| `--autostart [on\|off\|status]` | 读写/查询开机自启项 |
| `--picker` | 直接打开窗口选择层 |
| `--windows` | 列出当前所有可摆放的窗口 |
| `--place <exe\|pid> [secondary\|primary\|cursor] [full\|left\|right\|top\|bottom]` | 命令行摆放窗口，不开 UI |
| `--hotkey-check` | 检查当前快捷键能否注册成功 |
| `--shot <out.png>` / `--shot-win <标题> <out.png>` | 截取整个虚拟桌面 / 指定窗口（自检用） |
| `--check-update [清单地址]` | 检查更新（默认按设置的更新来源走镜像 / GitHub 并验签；可传本地 mock `latest.json` 地址自检） |
| `--apply-update <旧PID> <安装目录> <新文件目录> [--silent] [--no-restart]` | 自替换接力：等旧进程退出后覆盖安装目录并重启（由更新流程内部调用） |

> release 版是 GUI 子系统，没有控制台；`--status` 这类文本输出请用 debug 构建（`cargo run -- --status`）查看。

开发与自检参数（`--e2e-hotkey`、`--e2e-record`、`--e2e-picker`、`--e2e-hover`、`--e2e-page`、`--e2e-close`、`--e2e-close-elevated`、`--e2e-kill`、`--e2e-motion`、`--e2e-update` 等）用于回归验证；自检截图默认输出到系统临时目录，可用环境变量 `MULTIPANE_SHOT_DIR` 指定目录。

## 配置

配置文件：`%AppData%\Multipane\config.json`（删除即恢复默认）。

```json
{
  "folder": "C:\\Users\\you\\Pictures\\Wallpapers",
  "interval_minutes": 30,
  "recursive": false,
  "shuffle": false,
  "paused": false,
  "wallpaper_enabled": true,
  "autostart": false,
  "sync_lock_screen": true,
  "hotkey": "Ctrl+Alt+Space",
  "last_file": "C:\\Users\\you\\Pictures\\Wallpapers\\a.jpg"
}
```

- `wallpaper_enabled: false` 等同于取消勾选「启用壁纸」：彻底停用壁纸这条线，且不碰当前桌面壁纸。
- `paused` 只停定时轮播，手动换图仍可用。
- 配置文件不存在时（首次运行）`paused` 默认为 `true`，不会擅自更换壁纸。

## 从源码构建

环境：Rust stable（2024 edition，建议 1.85+）、MSVC 工具链、Windows SDK。

```powershell
cargo build --release
# 产物：target\release\multipane.exe（约 13 MB）
```

- 图标与版本资源由 `build.rs` 调用 `rc.exe` 编译 `assets/app.rc` 嵌入；找不到 `rc.exe` 时只给出警告并跳过，不影响程序运行。查找顺序：`RC` 环境变量 → `PATH` → `WindowsSdkDir` / `Program Files (x86)\Windows Kits\10`。
- 主要依赖：`slint`（界面，1.19）、`windows`（Win32 绑定）、`image`、`rfd`、`serde`、`winreg`，全部为纯 Rust 或系统 API。

## 目录结构

```
src/main.rs             启动、CLI、托盘与设置界面回调
src/panel.rs            选择层状态机：按需创建/收起释放、唤起/收起、分帧缩略图、摆放进度
src/picker.rs           候选窗口收集 + PrintWindow 缩略图（失败回退图标）
src/window.rs           窗口枚举、前台捕获、跨 DPI 摆放
src/display.rs          显示器枚举（工作区 / 整屏 / DPI）
src/layout.rs           槽位几何（全屏 / 左右 / 上下，贴边无缝）
src/wallpaper.rs        IDesktopWallpaper COM 封装（逐台写入）
src/lockscreen.rs       WinRT 锁屏图设置（无需管理员权限）
src/sta.rs              专用 STA 线程队列，所有 COM 调用排到这里
src/scheduler.rs        轮播线程（std::thread + recv_timeout，无 async 运行时）
src/scanner.rs          图片枚举（递归、上限、跳过系统目录）
src/thumbs.rs           缩略图解码线程 + LRU 缓存
src/screen.rs           GDI 截图
src/config.rs           配置读写 + error.log
src/autostart.rs        HKCU Run 读写
src/single_instance.rs  命名互斥量 + 命名事件（唤醒已有窗口）
src/hotkey.rs           全局热键（独立消息循环线程 + 可热改；鼠标热键按需 Raw Input）
src/hotkey_record.rs    快捷键录制（录制期间临时低级键鼠钩子，结束后立即卸载）
src/tray_menu.rs        自绘托盘菜单（子类化托盘隐藏窗口 + DWM 圆角）
src/elevate.rs          按需提权副本（摆放管理员窗口）
src/winutil.rs          窗口前置等 Win32 小工具
src/update.rs           更新检查与安装（清单 Ed25519 验签、镜像线路回退、Releases 双源核对、WinHTTP 下载、SHA-256、zip 校验解压、自替换接力）
ui/app.slint            设置窗口 + 托盘 + 关于面板 + 自绘托盘菜单
ui/picker.slint         窗口选择层（3 列卡片、每页 6 张、悬停区域浮层）
assets/                 图标与版本资源
```

## 实现要点

- **轻量优先**：启动时固定使用 Slint 软件渲染器（`winit-software`）。同一界面实测 GPU 渲染私有内存约 65 MB，软件渲染约 5 MB。选择层收起时释放整个窗口及 softbuffer 表面，下次唤起直接复用预建的隐藏备用窗口。
- **COM 走独立 STA 线程**：Slint 主线程由 winit 驱动，不直接初始化 COM。
- **逐台显示器写壁纸**：`SetWallpaper(null, path)` 在部分系统版本只改主屏，因此按设备路径逐台调用。
- **Per-Monitor V2 + 三层坐标换算**：非 DPI 感知窗口按系统 DPI 空间换算；跨 DPI 移动后按锚点纠正一次；目标窗口矩形与槽位均用物理像素。
- **软件渲染下的圆角与无边框**：选择层为无边框窗口，通过 `SetWindowRgn` 裁出 12px 圆角，并摘除 winit 残留的标题栏样式位；子类处理 `WM_STYLECHANGING` / `WM_NCACTIVATE` / `WM_NCPAINT`，避免失焦时重绘原生标题条。
- **缩略图回退**：`PrintWindow(PW_RENDERFULLCONTENT)` 失败或全黑时退化为「图标 + 标题」卡片，并标注「无预览 / 已最小化 / 需管理员」。
- **热键独立线程**：`RegisterHotKey(None, ...)` 注册在线程消息队列，不挂在任何窗口上，空闲时阻塞在 `GetMessage`，CPU 占用为 0。鼠标热键（中键 / 侧键）只在用到时才在该线程里创建消息专用隐藏窗口并注册 Raw Input（`RIDEV_INPUTSINK`），默认键盘热键下不创建窗口、不注册监听；录制按钮也只在录制期间创建临时低级钩子线程。
- **托盘与菜单**：Slint 托盘只暴露左键点击；右键消息通过子类化托盘隐藏窗口拦截，菜单用 Slint 自绘，圆角交给 DWM。

## 已知限制

- 仅支持 Windows 10/11 x64；仅支持 jpg / jpeg / png / bmp / gif（`.webp` / `.heic` 需先转码）。
- 只识别带标准标题栏的顶层窗口；无边框窗口、独占全屏游戏不会出现在选择层中（游戏请先 `Alt+Enter` 切窗口化）。
- 管理员权限窗口可以摆放、关闭或结束进程，但每次会弹一次 UAC；点「否」则什么都不做。
- 卡片上的 **×** 只是发出关闭请求（等同点窗口右上角的 ×），不会强制结束进程：有未保存内容的程序会自己弹确认；程序忽略关闭或只是最小化到托盘时只在状态栏提示。浏览器卡片关闭的是整个窗口，不会只关当前标签页。
- 卡片上的电源按钮 / 右键「结束进程」是强制结束，不走保存流程，未保存内容会直接丢失；只结束该窗口所属的那一个进程，不连带子进程；系统关键进程（explorer.exe、dwm.exe、csrss.exe 等）会被直接拒绝。
- 部分 UWP 应用摆放后可能被系统改回原位置。
- 锁屏同步仅在锁屏背景为「图片」模式时可靠；「Windows 聚焦 / 幻灯片」会被系统覆盖。
- 与动态壁纸工具同时使用会互相覆盖壁纸，请取消勾选「启用壁纸」；程序不会自动检测。
- 选择层是居中固定尺寸面板（宽约 1032 逻辑像素，高度随当前页行数变化），不是铺满全屏的遮罩，也不支持毛玻璃（透明窗口需要 GPU 渲染器，内存代价过高）。
- 全局热键被其他程序占用时注册会失败；此时可用托盘菜单「分屏管理…」作为备用入口，或更换快捷键。
- 托盘图标可能被 Windows 收进 `^` 溢出区，需要到「设置 → 个人化 → 任务栏 → 其他系统托盘图标」中开启。
- 程序未做代码签名，首次运行可能触发 SmartScreen 提示。

## 许可证

本项目采用 **GPL-3.0-only**（GNU 通用公共许可证第 3 版）发布，详见 [LICENSE](LICENSE)。该许可自 **v1.3.4** 起适用；v1.3.3 及更早版本仍按当时发布的 MIT OR Apache-2.0 双许可提供。

界面使用 [Slint](https://slint.dev)，按 GPL-3.0 许可选项使用；程序「关于」面板中保留 Slint 标识致谢。

## 反馈与贡献

欢迎提 [Issue](https://github.com/Ar-yolo/multipane/issues) 反馈问题或建议；提交 PR 即表示同意以 GPL-3.0-only 许可贡献代码。为了保持项目轻量，新增功能请优先考虑是否必要、是否增加常驻占用。
