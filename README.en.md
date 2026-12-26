# Multipane

> A lightweight multi-monitor utility for Windows: keep the same wallpaper on every display, and snap any window to any monitor's full screen or half in one click.
> Rust + Slint, single exe, no runtime dependencies, offline by default, no telemetry.

[中文](README.md) · [Changelog](CHANGELOG.md) · [Landing page](https://ar-yolo.github.io/multipane/) · [Product video](https://ar-yolo.github.io/multipane/#video)

![Main window](docs/main-window.png)

## Product video

[![Multipane product video: one-click snap to the right spot](docs/promo-poster.jpg)](https://ar-yolo.github.io/multipane/#video)

A 33-second walkthrough (music only, no narration): wallpaper sync & slideshow across monitors, one-click window snapping to full or half screen, and the extra picker actions — next wallpaper, close window, end process.
[Watch online](https://ar-yolo.github.io/multipane/#video) · [1080p MP4](docs/promo-1080p.mp4) · [720p MP4](docs/promo-720p.mp4)

## What it does

Multipane does two things, and tries to do them well:

1. **Wallpaper sync & slideshow** — Every monitor gets the same picture (per-monitor via `IDesktopWallpaper`), with optional timed rotation, shuffle, lock-screen sync, and a master toggle that turns the wallpaper side off entirely.
2. **Window swinging** — Press `Ctrl+Alt+Space` to open a picker with live thumbnails of your open windows. Click a card (or hover it and pick a zone) to place that window on any monitor: full screen, left/right half on landscape screens, top/bottom half on portrait screens.

## Highlights

- **Lightweight & low footprint** — pure Win32 + Slint software renderer; no Electron/WebView/.NET/VC++ runtime. About **6 MB private memory** in the tray, ~**12 MB** with the settings window open, dropping back to around 5 MB when closed, ~0% idle CPU. Both the settings window and the picker release their native window and render surface when closed instead of keeping ~4 MB resident.
- **Simple by design** — a sidebar + card layout with five pages (Overview / Wallpaper / Snap / General / About), no account, no cloud, no plugins, no persistent updater service, no telemetry; by default it makes no network requests — only the manual update check you trigger from About or the tray menu, or the opt-in "check for updates on startup" switch (off by default; one silent check per launch that only notifies and never auto-downloads or installs). Turn off `Enable wallpaper` and it becomes a pure window-snapping tool.
- **Ready out of the box** — one portable exe, tray icon, optional autostart, single instance, customizable global hotkey; closing the settings window hides it to the tray and releases the window memory.
- **Native behavior** — Per-Monitor V2 DPI awareness, seamless edge-to-edge snapping on mixed-DPI setups, self-drawn dark tray menu and picker.

## Features

| Feature | Details |
|---|---|
| Same wallpaper on all displays | Writes each monitor via `IDesktopWallpaper.SetWallpaper` |
| Lock-screen sync | WinRT `LockScreen.SetImageFileAsync`, no admin rights needed |
| Slideshow | 1–1440 min interval, in-order or shuffled |
| Wallpaper master switch | Turn off rotation, thumbnail clicks, tray "next", lock-screen sync; leaves the current wallpaper untouched |
| Folder & thumbnails | Custom folder, optional recursive scan, virtualized thumbnail grid that reflows with window width |
| Window picker | `Ctrl+Alt+Space`; live thumbnails; hover a card to reveal per-monitor zone buttons (full / two halves); click the card body for main-screen full screen; the green **"换壁纸"** button on the right switches to the next wallpaper without closing the picker (works while paused too); click the window-count pill at the top left to toggle the shortcut/operation tips (the old `?` button is merged into it); all header controls are 30px-high capsules |
| Close from card | The **×** at a card's top-right asks that window to close (same as clicking its own ×): browsers close the whole window, multi-window apps close just that window; the card is removed and the picker stays open; elevated windows use the on-demand helper |
| Kill process from card | The power button on a hovered/selected card (left of **×**), or a right-click on the card, opens an in-card confirmation (red warning, focus on Cancel); confirming force-terminates only the process owning that window (`TerminateProcess`, no save flow, no child tree) and removes all cards of the same pid while the picker stays open; system-critical processes (explorer.exe, dwm.exe, …) are refused; elevated windows use the on-demand helper |
| Pagination | 6 cards per page, pages for more windows, never drops a window |
| Auto-dismiss | Closes after zones are covered or three distinct windows were placed; click outside / `Esc` / hotkey also closes |
| On-demand elevation | Elevated target windows trigger one UAC prompt; a helper copy places, closes or kills the window while the main process stays non-elevated |
| Custom hotkey | Type a combo or click Record in Settings to capture a keyboard combo, middle button or side button (X1/X2) automatically; applied immediately. Keyboard keys and the middle button need a modifier, side buttons can be pressed alone; triggering is paused and keys are swallowed only while recording, and hooks are removed as soon as it ends; conflict detection suggests a free combo and keeps the old hotkey working |
| Tray, autostart, persistence | Double-click the tray icon to open settings (single click does nothing); the settings window opens centered on the monitor under the cursor; the right-click menu is self-drawn; HKCU `Run` autostart with `--silent`, atomic `%AppData%\Multipane\config.json`; the settings/about window is destroyed on close to release memory (unsaved edits are discarded) |
| Update channel & verification | In About, choose "Mirrors first" (default: `gh-proxy.com` / `gh-proxy.org`, falling back to GitHub) or "GitHub direct". Manifests and installers try each route in order and fail over automatically. Manifests require a valid Ed25519 signature (public key built into the exe, private key kept offline; releases are signed with `tools/sign-manifest.py`) and are cross-checked against the GitHub Releases API; zip downloads must match SHA-256 |
| Update check & install | "Check for updates" in About or the tray menu shows the result and the route actually used (e.g. "checked via mirror gh-proxy.com · 09:52"); a new version becomes "Update now" and adds an entry at the top of the tray menu, then downloads, verifies, replaces the install folder and restarts. The opt-in "check on startup" switch (off by default) runs one silent check about 8 seconds after launch, only notifies, never downloads or installs, and logs failures without dialogs |

| Picker (hover reveals zones) | Pagination |
|---|---|
| ![Picker](docs/picker-hover.png) | ![Page 2](docs/picker-page2.png) |

## Install

1. Download `Multipane-v1.3.6-win-x64.zip` from [Releases](https://github.com/Ar-yolo/multipane/releases).
2. Extract anywhere and run `multipane.exe` (portable, no installer).
3. The binary is not code-signed; if SmartScreen appears, choose **More info → Run anyway**.

Requires Windows 10/11 x64. Supported wallpaper formats: jpg, jpeg, png, bmp, gif.

On first launch the slideshow is paused, so your current wallpaper is never changed without confirmation.

## Build

Requirements: Rust stable (2024 edition, 1.85+), MSVC build tools, Windows SDK.

```powershell
cargo build --release
# output: target\release\multipane.exe (~13 MB)
```

`build.rs` embeds the icon and `VERSIONINFO` via `rc.exe` (looked up from `RC`, `PATH`, or the Windows Kits directory); if `rc.exe` is missing it only warns and skips the resource.

## Configuration

`%AppData%\Multipane\config.json` — delete it to reset. See the [Chinese README](README.md#配置) for field descriptions.

## License

Licensed under **GPL-3.0-only** (GNU General Public License v3.0) — see [LICENSE](LICENSE). This applies to **v1.3.4** and later; v1.3.3 and earlier remain available under MIT OR Apache-2.0 as originally published.

The UI is built with [Slint](https://slint.dev) under its GPL-3.0 option; the Slint badge remains in the About panel as attribution.
