//! 检查更新 + 自替换安装（zip 绿色分发，方案 B）。
//!
//! 机制参考 Octans / mioclip 的更新器：
//!  - 清单签名：仓库根 `latest.json` 带 Ed25519 签名（`signature` 字段），公钥内置 exe；
//!    镜像只作传输通道，验签通过才认可版本与下载地址 / SHA-256
//!  - 线路回退：`gh-proxy.com` → `gh-proxy.org` → GitHub 官方（可在设置里改成直连优先）；
//!    清单与安装包都按同一顺序尝试，失败 / 验签失败 / SHA-256 不一致自动换下一条线路
//!  - 双源核验：官方 GitHub Releases API（asset digest）仍会对照检查；API 不可用时以已验签清单为准
//!  - WinHTTP 运行时 `LoadLibraryW("winhttp.dll")`，不进入静态导入表，空闲零驻留
//!  - 下载到临时目录：核对 Content-Length + zip 魔数 + 大小 + SHA-256（纯 Rust 实现），
//!    再校验 zip 目录结构后解压，确认 exe 的 PE 头
//!  - 安装：新 exe 以 `--apply-update` 接力，等旧进程退出后原子替换原安装目录并重启

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::Value;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, FARPROC, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

use crate::config;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const REPO: &str = "Ar-yolo/multipane";
const MANIFEST_URL: &str = "https://raw.githubusercontent.com/Ar-yolo/multipane/master/latest.json";
const API_URL: &str = "https://api.github.com/repos/Ar-yolo/multipane/releases/latest";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 更新清单验签公钥（Ed25519，32 字节十六进制）。私钥离线保存、不入库；
/// 发版签名见 `tools/sign-manifest.py`。替换密钥需要同时更新这里与签名文件。
const UPDATE_PUBLIC_KEY_HEX: &str =
    "9cd423004978679de39fc0bc308ce9e2fe3759ff3c7d1902083cce5001f40d98";
/// 加速镜像前缀（按顺序尝试），官方 GitHub 在末尾兜底。
const MIRROR_PREFIXES: &[(&str, &str)] = &[
    ("gh-proxy.com", "https://gh-proxy.com/"),
    ("gh-proxy.org", "https://gh-proxy.org/"),
];
pub const OFFICIAL_SOURCE: &str = "GitHub";

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub latest_version: String,
    pub notes: String,
    pub sha256: String,
    pub download_url: String,
    pub has_update: bool,
    /// 本次清单实际走通的线路名（镜像域名或 "GitHub"）。
    pub source: String,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn expected_asset_name(version: &str) -> String {
    format!("Multipane-v{version}-win-x64.zip")
}

fn expected_asset_url(version: &str) -> String {
    format!(
        "https://github.com/{REPO}/releases/download/v{version}/{}",
        expected_asset_name(version)
    )
}

// ===================== 版本号与校验 =====================

fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let s = v.trim().trim_start_matches(['v', 'V']);
    let mut parts = s.split('.');
    let a = parts.next()?;
    let b = parts.next()?;
    let c = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    for p in [a, b, c] {
        if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if p.len() > 1 && p.starts_with('0') {
            return None;
        }
    }
    Some((a.parse().ok()?, b.parse().ok()?, c.parse().ok()?))
}

/// 比较三段 semver：a > b 返回 1，相等 0，a < b 返回 -1。
pub fn compare_semver(a: &str, b: &str) -> i32 {
    let pa = parse_version(a).unwrap_or((0, 0, 0));
    let pb = parse_version(b).unwrap_or((0, 0, 0));
    if pa == pb {
        return 0;
    }
    if pa > pb { 1 } else { -1 }
}

fn normalize_digest(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(t.to_ascii_uppercase())
    } else {
        None
    }
}

// ===================== 纯 Rust SHA-256 =====================

const SHA_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total: 0,
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let add = [a, b, c, d, e, f, g, h];
        for (s, x) in self.state.iter_mut().zip(add) {
            *s = s.wrapping_add(x);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf = [0; 64];
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("无法读取文件计算校验值：{e}"))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf).map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let digest = h.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    Ok(s)
}

// ===================== WinHTTP（运行时动态加载） =====================

type HNet = *mut c_void;

struct WinHttp {
    lib: windows::Win32::Foundation::HMODULE,
    open: unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> HNet,
    set_timeouts: unsafe extern "system" fn(HNet, i32, i32, i32, i32) -> i32,
    connect: unsafe extern "system" fn(HNet, *const u16, u16, u32) -> HNet,
    open_request: unsafe extern "system" fn(
        HNet,
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *const *const u16,
        u32,
    ) -> HNet,
    send_request:
        unsafe extern "system" fn(HNet, *const u16, u32, *const c_void, u32, u32, usize) -> i32,
    receive_response: unsafe extern "system" fn(HNet, *mut c_void) -> i32,
    query_headers:
        unsafe extern "system" fn(HNet, u32, *const u16, *mut c_void, *mut u32, *mut u32) -> i32,
    read_data: unsafe extern "system" fn(HNet, *mut c_void, u32, *mut u32) -> i32,
    close_handle: unsafe extern "system" fn(HNet) -> i32,
}

struct NetHandle<'a> {
    api: &'a WinHttp,
    h: HNet,
}

impl Drop for NetHandle<'_> {
    fn drop(&mut self) {
        if !self.h.is_null() {
            unsafe {
                (self.api.close_handle)(self.h);
            }
        }
    }
}

impl WinHttp {
    fn load() -> Result<Self, String> {
        let dll = wide("winhttp.dll");
        let Ok(lib) = (unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) }) else {
            return Err("系统网络组件不可用".into());
        };
        unsafe fn sym<T: Copy>(lib: windows::Win32::Foundation::HMODULE, name: &[u8]) -> Option<T> {
            let p: FARPROC = unsafe { GetProcAddress(lib, PCSTR(name.as_ptr())) };
            p?;
            Some(unsafe { std::mem::transmute_copy::<FARPROC, T>(&p) })
        }
        let api = WinHttp {
            lib,
            open: unsafe { sym(lib, b"WinHttpOpen\0") }.ok_or("WinHttpOpen 缺失")?,
            set_timeouts: unsafe { sym(lib, b"WinHttpSetTimeouts\0") }.ok_or("WinHttpSetTimeouts 缺失")?,
            connect: unsafe { sym(lib, b"WinHttpConnect\0") }.ok_or("WinHttpConnect 缺失")?,
            open_request: unsafe { sym(lib, b"WinHttpOpenRequest\0") }
                .ok_or("WinHttpOpenRequest 缺失")?,
            send_request: unsafe { sym(lib, b"WinHttpSendRequest\0") }
                .ok_or("WinHttpSendRequest 缺失")?,
            receive_response: unsafe { sym(lib, b"WinHttpReceiveResponse\0") }
                .ok_or("WinHttpReceiveResponse 缺失")?,
            query_headers: unsafe { sym(lib, b"WinHttpQueryHeaders\0") }
                .ok_or("WinHttpQueryHeaders 缺失")?,
            read_data: unsafe { sym(lib, b"WinHttpReadData\0") }.ok_or("WinHttpReadData 缺失")?,
            close_handle: unsafe { sym(lib, b"WinHttpCloseHandle\0") }
                .ok_or("WinHttpCloseHandle 缺失")?,
        };
        Ok(api)
    }
}

impl Drop for WinHttp {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.lib);
        }
    }
}

struct UrlParts {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<UrlParts, String> {
    let (scheme, rest) = url
        .trim()
        .split_once("://")
        .ok_or_else(|| "无效的地址".to_string())?;
    let https = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err("仅支持 http/https 地址".into()),
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>().map_err(|_| "端口无效".to_string())?,
        ),
        None => (hostport, if https { 443 } else { 80 }),
    };
    if host.is_empty()
        || host.contains('@')
        || host.contains(' ')
        || host.contains('\\')
        || host.contains('?')
        || host.contains('#')
    {
        return Err("无效的主机名".into());
    }
    Ok(UrlParts {
        https,
        host: host.to_string(),
        port,
        path: path.to_string(),
    })
}

struct GetOutcome {
    redirect: Option<String>,
    total: u64,
}

fn http_get_once(
    api: &WinHttp,
    parts: &UrlParts,
    headers: Option<&str>,
    timeouts: (i32, i32, i32, i32),
    cancel: Option<&AtomicBool>,
    sink: &mut dyn FnMut(Option<u64>, &[u8]) -> Result<(), String>,
) -> Result<GetOutcome, String> {
    let ua = wide(&format!("Multipane/{CURRENT_VERSION}"));
    let mut session_raw = unsafe { (api.open)(ua.as_ptr(), 4, std::ptr::null(), std::ptr::null(), 0) };
    if session_raw.is_null() {
        session_raw = unsafe { (api.open)(ua.as_ptr(), 0, std::ptr::null(), std::ptr::null(), 0) };
    }
    if session_raw.is_null() {
        return Err("无法初始化网络连接".into());
    }
    let session = NetHandle {
        api,
        h: session_raw,
    };
    unsafe {
        (api.set_timeouts)(session.h, timeouts.0, timeouts.1, timeouts.2, timeouts.3);
    }
    let host_w = wide(&parts.host);
    let conn_raw = unsafe { (api.connect)(session.h, host_w.as_ptr(), parts.port, 0) };
    if conn_raw.is_null() {
        return Err("无法连接服务器".into());
    }
    let conn = NetHandle {
        api,
        h: conn_raw,
    };
    let verb = wide("GET");
    let path_w = wide(&parts.path);
    let flags = if parts.https { 0x0080_0000u32 } else { 0 };
    let req_raw = unsafe {
        (api.open_request)(
            conn.h,
            verb.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        )
    };
    if req_raw.is_null() {
        return Err("无法创建网络请求".into());
    }
    let req = NetHandle {
        api,
        h: req_raw,
    };
    let sent = match headers {
        Some(h) => {
            let hw = wide(h);
            unsafe {
                (api.send_request)(req.h, hw.as_ptr(), u32::MAX, std::ptr::null(), 0, 0, 0)
            }
        }
        None => unsafe {
            (api.send_request)(
                req.h,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                0,
                0,
            )
        },
    };
    if sent == 0 {
        return Err("发送网络请求失败".into());
    }
    if unsafe { (api.receive_response)(req.h, std::ptr::null_mut()) } == 0 {
        return Err("读取网络响应失败".into());
    }
    let mut status: u32 = 0;
    let mut slen = 4u32;
    let ok = unsafe {
        (api.query_headers)(
            req.h,
            19 | 0x2000_0000,
            std::ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut slen,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err("无法读取 HTTP 状态".into());
    }
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let mut loc = [0u16; 1024];
        let mut llen = (loc.len() * 2) as u32;
        let ok = unsafe {
            (api.query_headers)(
                req.h,
                33,
                std::ptr::null(),
                loc.as_mut_ptr() as *mut c_void,
                &mut llen,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || llen == 0 {
            return Err("重定向缺少目标地址".into());
        }
        let n = (llen as usize / 2).min(loc.len());
        let loc_str = String::from_utf16_lossy(&loc[..n]);
        return Ok(GetOutcome {
            redirect: Some(loc_str),
            total: 0,
        });
    }
    if !(200..300).contains(&status) {
        return Err(format!("服务器返回 HTTP {status}"));
    }
    let mut content_length: Option<u64> = None;
    let mut clen: u32 = 0;
    let mut cl = 4u32;
    let ok_cl = unsafe {
        (api.query_headers)(
            req.h,
            5 | 0x2000_0000,
            std::ptr::null(),
            &mut clen as *mut u32 as *mut c_void,
            &mut cl,
            std::ptr::null_mut(),
        )
    };
    if ok_cl != 0 && clen > 0 {
        content_length = Some(clen as u64);
    }
    let mut total = 0u64;
    let mut buf = [0u8; 16 * 1024];
    loop {
        if let Some(c) = cancel {
            if c.load(Ordering::Relaxed) {
                return Err("已取消".into());
            }
        }
        let mut got = 0u32;
        let ok = unsafe {
            (api.read_data)(
                req.h,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                &mut got,
            )
        };
        if ok == 0 {
            return Err("下载中断".into());
        }
        if got == 0 {
            break;
        }
        sink(content_length, &buf[..got as usize])?;
        total += got as u64;
    }
    Ok(GetOutcome {
        redirect: None,
        total,
    })
}

fn http_get(
    api: &WinHttp,
    url: &str,
    headers: Option<&str>,
    allowed_host: &dyn Fn(&str) -> bool,
    cancel: Option<&AtomicBool>,
    timeouts: (i32, i32, i32, i32),
    sink: &mut dyn FnMut(Option<u64>, &[u8]) -> Result<(), String>,
) -> Result<(u64, Option<u64>), String> {
    let mut current = url.trim().to_string();
    for _ in 0..6 {
        let parts = parse_url(&current)?;
        if !allowed_host(&parts.host) {
            return Err(format!("拒绝访问的地址：{}", parts.host));
        }
        let out = http_get_once(api, &parts, headers, timeouts, cancel, sink)?;
        if let Some(loc) = out.redirect {
            let loc = loc.trim().to_string();
            if loc.starts_with('/') {
                let scheme = if parts.https { "https" } else { "http" };
                let authority = if (parts.https && parts.port == 443)
                    || (!parts.https && parts.port == 80)
                {
                    parts.host.clone()
                } else {
                    format!("{}:{}", parts.host, parts.port)
                };
                current = format!("{scheme}://{authority}{loc}");
            } else {
                current = loc;
            }
            continue;
        }
        return Ok((out.total, None));
    }
    Err("重定向次数过多".into())
}

fn github_hosts(host: &str) -> bool {
    matches!(
        host,
        "raw.githubusercontent.com" | "api.github.com" | "github.com"
    )
}

fn is_mirror_host(host: &str) -> bool {
    MIRROR_PREFIXES.iter().any(|(name, _)| *name == host)
}

/// 清单允许的主机：GitHub raw 与两个固定镜像（镜像 302 回 raw 也放行）。
fn manifest_hosts(host: &str) -> bool {
    host == "raw.githubusercontent.com" || is_mirror_host(host)
}

fn download_hosts(host: &str) -> bool {
    host == "github.com"
        || host == "objects.githubusercontent.com"
        || host == "release-assets.githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
        || is_mirror_host(host)
}

/// 线路顺序：镜像优先（默认）或官方直连优先，另一组始终作为兜底排后面。
fn route_order(mirror_first: bool) -> Vec<(&'static str, &'static str)> {
    let official = (OFFICIAL_SOURCE, "");
    if mirror_first {
        vec![MIRROR_PREFIXES[0], MIRROR_PREFIXES[1], official]
    } else {
        vec![official, MIRROR_PREFIXES[0], MIRROR_PREFIXES[1]]
    }
}

fn http_get_text(
    url: &str,
    headers: &str,
    allowed_host: &dyn Fn(&str) -> bool,
    max_bytes: usize,
) -> Result<String, String> {
    let api = WinHttp::load()?;
    let mut data: Vec<u8> = Vec::new();
    let mut sink = |_cl: Option<u64>, chunk: &[u8]| -> Result<(), String> {
        if data.len() + chunk.len() > max_bytes {
            return Err("响应内容过大".into());
        }
        data.extend_from_slice(chunk);
        Ok(())
    };
    let (total, _) = http_get(
        &api,
        url,
        Some(headers),
        allowed_host,
        None,
        (5000, 5000, 8000, 15000),
        &mut sink,
    )?;
    drop(sink);
    if total == 0 {
        return Err("服务器返回空响应".into());
    }
    String::from_utf8(data).map_err(|_| "响应不是有效的 UTF-8 文本".into())
}

// ===================== 更新源解析与核验 =====================

struct ParsedSource {
    version: String,
    notes: String,
    sha256: String,
    download_url: String,
}

fn clean_notes(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for line in raw.lines() {
        let mut s = line.trim();
        if s.is_empty()
            || s.starts_with("```")
            || s.starts_with('|')
            || s.starts_with("---")
            || s.starts_with("===")
        {
            continue;
        }
        if s.starts_with('#') {
            continue;
        }
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest.trim();
        }
        let s = s.replace("**", "").replace('`', "");
        if s.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("；");
        }
        out.push_str(&s);
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.chars().take(max_chars).collect()
}

fn decode_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.trim().as_bytes();
    if b.len() != N * 2 {
        return None;
    }
    fn val(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let mut out = [0u8; N];
    for i in 0..N {
        out[i] = (val(b[i * 2])? << 4) | val(b[i * 2 + 1])?;
    }
    Some(out)
}

/// 与 tools/sign-manifest.py 约定的签名负载：只覆盖影响安装安全与展示的字段，
/// 任何字段被镜像篡改都会验签失败。
fn manifest_payload(version: &str, sha256: &str, download_url: &str, raw_notes: &str) -> Vec<u8> {
    format!(
        "multipane-update-v1\n{version}\n{}\n{download_url}\n{raw_notes}\n",
        sha256.to_ascii_uppercase()
    )
    .into_bytes()
}

fn verify_manifest_signature(
    version: &str,
    sha256: &str,
    download_url: &str,
    raw_notes: &str,
    sig_hex: &str,
) -> Result<(), String> {
    let key_bytes: [u8; 32] =
        decode_hex(UPDATE_PUBLIC_KEY_HEX).ok_or("内置更新公钥格式错误".to_string())?;
    let key = VerifyingKey::from_bytes(&key_bytes).map_err(|_| "内置更新公钥无效".to_string())?;
    let sig_bytes: [u8; 64] =
        decode_hex(sig_hex).ok_or_else(|| "更新清单签名格式不正确".to_string())?;
    let sig = Signature::from_bytes(&sig_bytes);
    let payload = manifest_payload(version, sha256, download_url, raw_notes);
    key.verify(&payload, &sig)
        .map_err(|_| "更新清单签名校验失败".to_string())
}

/// 解析清单。正常路径 `require_signature = true` 强制验签；`--check-update <mock_url>`
/// 自检允许未签名清单，但带 `signature` 字段时依然会校验。
fn parse_manifest(text: &str, require_signature: bool) -> Result<ParsedSource, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("更新清单解析失败：{e}"))?;
    let version = v
        .get("version")
        .and_then(Value::as_str)
        .ok_or("更新清单缺少 version")?
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    if parse_version(&version).is_none() {
        return Err("更新清单版本号格式不正确".into());
    }
    let sha256 = v
        .get("sha256")
        .and_then(Value::as_str)
        .and_then(normalize_digest)
        .ok_or("更新清单 SHA-256 格式不正确")?;
    let download_url = v
        .get("download_global")
        .and_then(Value::as_str)
        .ok_or("更新清单缺少 download_global")?
        .trim()
        .to_string();
    if download_url != expected_asset_url(&version) {
        return Err("更新清单下载地址不合规".into());
    }
    let raw_notes = v.get("notes").and_then(Value::as_str).unwrap_or("");
    match v.get("signature").and_then(Value::as_str).map(str::trim) {
        Some(sig) if !sig.is_empty() => {
            verify_manifest_signature(&version, &sha256, &download_url, raw_notes, sig)?
        }
        _ if require_signature => return Err("更新清单缺少签名".into()),
        _ => {}
    }
    let notes = clean_notes(raw_notes, 160);
    Ok(ParsedSource {
        version,
        notes,
        sha256,
        download_url,
    })
}

fn parse_release_api(text: &str) -> Result<ParsedSource, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("发布信息解析失败：{e}"))?;
    if v.get("draft").and_then(Value::as_bool).unwrap_or(true) {
        return Err("忽略草稿版本".into());
    }
    if v.get("prerelease").and_then(Value::as_bool).unwrap_or(true) {
        return Err("忽略预发布版本".into());
    }
    let version = v
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or("发布信息缺少 tag_name")?
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    if parse_version(&version).is_none() {
        return Err("发布信息版本号格式不正确".into());
    }
    let want_name = expected_asset_name(&version);
    let want_url = expected_asset_url(&version);
    let assets = v
        .get("assets")
        .and_then(Value::as_array)
        .ok_or("发布信息缺少 assets")?;
    let mut found: Option<(String, String)> = None;
    for a in assets {
        let url = a
            .get("browser_download_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = a.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if url != want_url && name != want_name {
            continue;
        }
        if url != want_url || name != want_name {
            return Err("发布附件名称与地址不匹配".into());
        }
        let digest = a.get("digest").and_then(Value::as_str).unwrap_or("");
        let hex = digest
            .strip_prefix("sha256:")
            .and_then(normalize_digest)
            .ok_or("发布附件缺少 SHA-256 摘要")?;
        found = Some((url.to_string(), hex));
        break;
    }
    let (download_url, sha256) = found.ok_or("未找到对应版本的更新包")?;
    let notes = clean_notes(v.get("body").and_then(Value::as_str).unwrap_or(""), 160);
    Ok(ParsedSource {
        version,
        notes,
        sha256,
        download_url,
    })
}

fn finish_source(p: ParsedSource, source: &str) -> Result<UpdateInfo, String> {
    if compare_semver(&p.version, CURRENT_VERSION) < 0 {
        return Err("更新源尚未同步，请稍后重试。".into());
    }
    let has_update = compare_semver(&p.version, CURRENT_VERSION) > 0;
    Ok(UpdateInfo {
        latest_version: p.version,
        notes: p.notes,
        sha256: p.sha256,
        download_url: p.download_url,
        has_update,
        source: source.to_string(),
    })
}

/// 检查更新。`custom_manifest_url` 仅供自检/调试指向本地 mock 清单；
/// 正常路径按来源偏好依次尝试镜像 / 官方清单（强制验签），再与 GitHub Releases API 核对。
pub fn check_updates(
    custom_manifest_url: Option<&str>,
    mirror_first: bool,
) -> Result<UpdateInfo, String> {
    let headers = format!(
        "User-Agent: Multipane/{CURRENT_VERSION}\r\nAccept: application/json\r\n"
    );
    if let Some(url) = custom_manifest_url {
        let txt = http_get_text(url, &headers, &|_| true, 256 * 1024)?;
        let p = parse_manifest(&txt, false)?;
        return finish_source(p, OFFICIAL_SOURCE);
    }

    // 1) 清单：逐条线路尝试，验签通过才接受。镜像返回被篡改内容会在这里被拒并回退下一条。
    let mut manifest: Option<(&'static str, ParsedSource)> = None;
    let mut last_manifest_err = String::new();
    for (name, prefix) in route_order(mirror_first) {
        let url = format!("{prefix}{MANIFEST_URL}");
        match http_get_text(&url, &headers, &manifest_hosts, 256 * 1024)
            .and_then(|t| parse_manifest(&t, true))
        {
            Ok(p) => {
                manifest = Some((name, p));
                break;
            }
            Err(e) => {
                config::log_line(&format!("update: 清单线路 {name} 不可用：{e}"));
                last_manifest_err = e;
            }
        }
    }
    // 2) 官方 GitHub Releases API：仍作为对照源；镜像清单已验签，API 不可用时不阻塞
    let api = http_get_text(API_URL, &headers, &github_hosts, 512 * 1024)
        .and_then(|t| parse_release_api(&t));
    if let Err(e) = &api {
        config::log_line(&format!("update: GitHub API 源不可用：{e}"));
    }
    let chosen = match (manifest, api) {
        (Some((ms, m)), Ok(a)) => {
            if m.version == a.version {
                if !m.sha256.eq_ignore_ascii_case(&a.sha256) {
                    return Err("更新源校验码不一致，请稍后重试。".into());
                }
                if m.notes.is_empty() {
                    (a, OFFICIAL_SOURCE)
                } else {
                    (m, ms)
                }
            } else if compare_semver(&m.version, &a.version) >= 0 {
                (m, ms)
            } else {
                (a, OFFICIAL_SOURCE)
            }
        }
        (Some((ms, m)), Err(_)) => (m, ms),
        (None, Ok(a)) => (a, OFFICIAL_SOURCE),
        (None, Err(_)) => {
            config::log_line(&format!("update: 所有清单线路均不可用（最后原因：{last_manifest_err}）"));
            return Err("检查更新失败，请检查网络后重试。".into());
        }
    };
    finish_source(chosen.0, chosen.1)
}

// ===================== 下载 / 解压 / 校验 =====================

fn download_route_once(
    api: &WinHttp,
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u32),
) -> Result<(), String> {
    let mut file = File::create(dest).map_err(|e| format!("无法创建临时文件：{e}"))?;
    let mut first = [0u8; 4];
    let mut first_len = 0usize;
    let mut last_pct: i32 = -1;
    let mut written = 0u64;
    let mut content_len_seen: Option<u64> = None;
    progress(0);
    let mut sink = |cl: Option<u64>, chunk: &[u8]| -> Result<(), String> {
        if cl.is_some() {
            content_len_seen = cl;
        }
        if first_len < 4 {
            let take = (4 - first_len).min(chunk.len());
            first[first_len..first_len + take].copy_from_slice(&chunk[..take]);
            first_len += take;
        }
        file.write_all(chunk)
            .map_err(|e| format!("写入更新包失败：{e}"))?;
        written += chunk.len() as u64;
        let pct = match cl {
            Some(len) if len > 0 => ((written * 96 / len).min(96)) as u32,
            _ => (written / 65536).min(96) as u32,
        };
        if pct as i32 != last_pct {
            last_pct = pct as i32;
            progress(pct);
        }
        Ok(())
    };
    let res = http_get(
        api,
        url,
        None,
        &download_hosts,
        Some(cancel),
        (6000, 8000, 15000, 30000),
        &mut sink,
    );
    drop(sink);
    drop(file);
    let total = match res {
        Ok((total, _)) => total,
        Err(e) => {
            let _ = fs::remove_file(dest);
            return Err(e);
        }
    };
    if let Some(len) = content_len_seen {
        if len > 0 && total != len {
            let _ = fs::remove_file(dest);
            return Err("下载不完整，请重试。".into());
        }
    }
    if first_len < 4 || first != [b'P', b'K', 3, 4] || written < 1_000_000 {
        let _ = fs::remove_file(dest);
        return Err("下载的文件不是有效的更新包。".into());
    }
    let actual = sha256_file(dest)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(dest);
        return Err("安装包 SHA-256 校验失败，已停止更新。".into());
    }
    progress(96);
    Ok(())
}

/// 按来源偏好逐条线路下载安装包：失败、不完整、zip 异常或 SHA-256 不符都会删掉半成品
/// 并回退下一条线路；全部失败才把最后的错误抛给界面。
pub fn download_zip(
    info: &UpdateInfo,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u32),
    mirror_first: bool,
) -> Result<(), String> {
    if info.download_url != expected_asset_url(&info.latest_version) {
        return Err("下载地址不合规".into());
    }
    let api = WinHttp::load()?;
    let mut last_err = String::from("下载失败");
    for (name, prefix) in route_order(mirror_first) {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let url = format!("{prefix}{}", info.download_url);
        match download_route_once(&api, &url, dest, &info.sha256, cancel, progress) {
            Ok(()) => {
                config::log_line(&format!("update: 安装包下载完成 via {name}"));
                return Ok(());
            }
            Err(e) => {
                config::log_line(&format!("update: 下载线路 {name} 不可用：{e}"));
                last_err = e;
            }
        }
    }
    Err(last_err)
}

fn tar_exe() -> PathBuf {
    if let Ok(root) = std::env::var("SystemRoot") {
        let p = Path::new(&root).join("System32").join("tar.exe");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("tar.exe")
}

/// 校验 zip 目录结构并解压到 staging，返回暂存的 multipane.exe 路径。
pub fn extract_and_validate(
    zip: &Path,
    version: &str,
    staging_root: &Path,
) -> Result<PathBuf, String> {
    let top = format!("Multipane-v{version}");
    let tar = tar_exe();
    let list_out = Command::new(&tar)
        .arg("-tf")
        .arg(zip)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用解压程序：{e}"))?;
    if !list_out.status.success() {
        return Err("无法读取更新包目录结构".into());
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    let mut has_exe = false;
    for raw in listing.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let norm = line.replace('\\', "/");
        if norm.starts_with('/') || norm.contains(':') {
            return Err("更新包包含非法路径".into());
        }
        let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() || parts.iter().any(|p| *p == "." || *p == "..") {
            return Err("更新包包含非法路径".into());
        }
        if parts[0] != top || parts.len() > 2 {
            return Err("更新包目录结构异常".into());
        }
        if parts.len() == 2 && parts[1] == "multipane.exe" {
            has_exe = true;
        }
    }
    if !has_exe {
        return Err("更新包缺少主程序".into());
    }
    fs::create_dir_all(staging_root).map_err(|e| format!("无法创建临时目录：{e}"))?;
    let status = Command::new(&tar)
        .arg("-xf")
        .arg(zip)
        .arg("-C")
        .arg(staging_root)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("解压失败：{e}"))?;
    if !status.status.success() {
        return Err("解压更新包失败".into());
    }
    let exe = staging_root.join(&top).join("multipane.exe");
    let meta = fs::metadata(&exe).map_err(|_| "更新包内缺少 multipane.exe".to_string())?;
    if meta.len() < 500_000 {
        return Err("更新包内主程序大小异常".into());
    }
    let mut f = File::open(&exe).map_err(|e| format!("无法读取新版本程序：{e}"))?;
    let mut head = [0u8; 2];
    std::io::Read::read_exact(&mut f, &mut head).map_err(|_| "更新包内主程序不完整".to_string())?;
    if &head != b"MZ" {
        return Err("更新包内主程序格式异常".into());
    }
    Ok(exe)
}

// ===================== 自替换安装（--apply-update） =====================

fn wait_pid_exit(pid: u32, timeout_ms: u32) -> bool {
    if pid == 0 {
        return true;
    }
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let waited = WaitForSingleObject(h, timeout_ms);
                let _ = CloseHandle(h);
                waited == WAIT_OBJECT_0
            }
            // 进程已不存在（或无法打开）：视为已退出，后续由覆盖重试兜底
            Err(_) => true,
        }
    }
}

fn apply_fail(msg: &str, code: i32) -> i32 {
    config::log_line(&format!("apply-update: {msg}"));
    let text = wide(msg);
    let title = wide("Multipane 更新失败");
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
    code
}

fn copy_replace_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let mut tmp_os = dst.as_os_str().to_os_string();
    tmp_os.push(".new");
    let tmp = PathBuf::from(tmp_os);
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp).map_err(|e| format!("{e}"))?;
    let mut last_err = String::new();
    for i in 0..30 {
        match fs::rename(&tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e.to_string();
                if i < 29 {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err)
}

/// 新版本 exe 以 `--apply-update <old_pid> <install_dir> <src_dir> [--silent] [--no-restart]` 启动。
/// 等旧进程退出 → 把 staging 里的 multipane.exe / 使用说明.txt / LICENSE 覆盖到安装目录 → 重启新版本。
pub fn run_apply_update(args: &[String]) -> i32 {
    if args.len() < 3 {
        return apply_fail("更新参数不完整。", 3);
    }
    let old_pid: u32 = args[0].parse().unwrap_or(0);
    let install_dir = PathBuf::from(&args[1]);
    let src_dir = PathBuf::from(&args[2]);
    let silent = args.iter().skip(3).any(|a| a == "--silent");
    let no_restart = args.iter().skip(3).any(|a| a == "--no-restart");
    config::log_line(&format!(
        "apply-update: start old_pid={old_pid} install={} src={}",
        install_dir.display(),
        src_dir.display()
    ));
    if !wait_pid_exit(old_pid, 25_000) {
        return apply_fail("原版本未能及时退出，更新已中止。", 2);
    }
    if let Err(e) = fs::create_dir_all(&install_dir) {
        return apply_fail(&format!("无法访问安装目录：{e}"), 2);
    }
    let exe_src = src_dir.join("multipane.exe");
    if !exe_src.is_file() {
        return apply_fail("更新包内缺少主程序。", 3);
    }
    for name in ["multipane.exe", "使用说明.txt", "LICENSE"] {
        let src = src_dir.join(name);
        if !src.is_file() {
            if name == "multipane.exe" {
                return apply_fail("更新包内缺少主程序。", 3);
            }
            continue;
        }
        let dst = install_dir.join(name);
        if let Err(e) = copy_replace_atomic(&src, &dst) {
            return apply_fail(&format!("覆盖 {name} 失败：{e}"), 2);
        }
    }
    config::log_line("apply-update: files replaced");
    if !no_restart {
        let target = install_dir.join("multipane.exe");
        let mut cmd = Command::new(&target);
        if silent {
            cmd.arg("--silent");
        }
        cmd.current_dir(&install_dir);
        if let Err(e) = cmd.spawn() {
            return apply_fail(&format!("新版本启动失败：{e}"), 2);
        }
        config::log_line("apply-update: restarted new version");
    }
    if let Some(root) = src_dir.parent() {
        // 只清理标准暂存目录（%TEMP%\Multipane-update-*\Multipane-vX），
        // 当前进程还在 src_dir 里运行，删除失败留给下次启动清理
        let is_staging = src_dir
            .file_name()
            .map(|n| n.to_string_lossy().starts_with("Multipane-v"))
            .unwrap_or(false)
            && root
                .file_name()
                .map(|n| n.to_string_lossy().starts_with("Multipane-update-"))
                .unwrap_or(false);
        if is_staging {
            let _ = fs::remove_dir_all(root);
        }
    }
    0
}

/// 清理上次更新残留的临时目录（%TEMP%\Multipane-update-*）。
pub fn cleanup_stale_temp() {
    let tmp = std::env::temp_dir();
    let Ok(rd) = fs::read_dir(&tmp) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("Multipane-update-") {
            let p = e.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

// ===================== CLI 自检入口 =====================

/// `--check-update [manifest_url]`：检查更新并打印结果。
pub fn cli_check(custom_url: Option<&str>) -> i32 {
    let mirror_first = config::load().mirror_first();
    match check_updates(custom_url, mirror_first) {
        Ok(info) => {
            if info.has_update {
                println!(
                    "available latest={} sha256={} source={} notes={}",
                    info.latest_version, info.sha256, info.source, info.notes
                );
            } else {
                println!(
                    "uptodate current={} latest={} sha256={} source={}",
                    CURRENT_VERSION, info.latest_version, info.sha256, info.source
                );
            }
            0
        }
        Err(e) => {
            println!("ERROR {e}");
            1
        }
    }
}

/// `--e2e-update`：真实跑一遍 元数据核验 → 下载 → SHA-256 → 解压校验 → 接力覆盖（不重启）。
pub fn e2e_update() -> i32 {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!(
        "Multipane-update-e2e-{}-{stamp}",
        std::process::id()
    ));
    let result = (|| -> Result<String, String> {
        let mirror_first = config::load().mirror_first();
        let info = check_updates(None, mirror_first)?;
        println!(
            "[1] metadata ok: latest={} updatable={} source={}",
            info.latest_version, info.has_update, info.source
        );
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let zip = root.join("update.zip");
        let cancel = AtomicBool::new(false);
        let mut last = 101u32;
        let mut cb = |pct: u32| {
            if pct / 25 != last / 25 || last == 101 {
                last = pct;
                println!("[2] downloading {pct}%");
            }
        };
        download_zip(&info, &zip, &cancel, &mut cb, mirror_first)?;
        println!("[2] download + sha256 ok");
        let staging = root.join("staging");
        let staged_exe = extract_and_validate(&zip, &info.latest_version, &staging)?;
        let _ = fs::remove_file(&zip);
        println!("[3] extract ok: {}", staged_exe.display());
        // 接力覆盖演练：临时安装目录 + 假旧文件，用**当前构建**充当新版本
        // （--apply-update 只存在于新版本代码里，不能拿旧 release 包里的 exe 来测）
        let relay_src = root.join("relay-src");
        fs::create_dir_all(&relay_src).map_err(|e| e.to_string())?;
        let relay_exe = relay_src.join("multipane.exe");
        fs::copy(std::env::current_exe().map_err(|e| e.to_string())?, &relay_exe)
            .map_err(|e| e.to_string())?;
        fs::write(relay_src.join("使用说明.txt"), b"test-note").map_err(|e| e.to_string())?;
        fs::write(relay_src.join("LICENSE"), b"test-license").map_err(|e| e.to_string())?;
        let install_dir = root.join("install");
        fs::create_dir_all(&install_dir).map_err(|e| e.to_string())?;
        fs::write(install_dir.join("multipane.exe"), b"old-exe").map_err(|e| e.to_string())?;
        let status = Command::new(&relay_exe)
            .arg("--apply-update")
            .arg("0")
            .arg(&install_dir)
            .arg(&relay_src)
            .arg("--no-restart")
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("无法启动接力进程：{e}"))?;
        if !status.success() {
            return Err(format!("接力覆盖失败，退出码 {:?}", status.code()));
        }
        let installed = install_dir.join("multipane.exe");
        let a = fs::metadata(&installed).map_err(|e| e.to_string())?.len();
        let b = fs::metadata(&relay_exe).map_err(|e| e.to_string())?.len();
        if a != b || a < 500_000 {
            return Err("覆盖后的主程序大小不符".into());
        }
        let mut f = File::open(&installed).map_err(|e| e.to_string())?;
        let mut head = [0u8; 2];
        std::io::Read::read_exact(&mut f, &mut head).map_err(|e| e.to_string())?;
        if &head != b"MZ" {
            return Err("覆盖后的主程序不是 PE".into());
        }
        let note = fs::read(install_dir.join("使用说明.txt")).map_err(|e| e.to_string())?;
        if note != b"test-note" {
            return Err("使用说明未覆盖".into());
        }
        let lic = fs::read(install_dir.join("LICENSE")).map_err(|e| e.to_string())?;
        if lic != b"test-license" {
            return Err("LICENSE 未覆盖".into());
        }
        println!("[4] relay replace ok: {a} bytes");
        Ok(format!("v{} sha256={}", info.latest_version, info.sha256))
    })();
    let _ = fs::remove_dir_all(&root);
    match result {
        Ok(s) => {
            println!("VERDICT PASS ({s})");
            0
        }
        Err(e) => {
            println!("VERDICT FAIL: {e}");
            1
        }
    }
}
