// 图片枚举：只读文件名，不解码。递归有深度与总量上限，防止误选 C:\ 导致卡死。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 8;
const MAX_FILES: usize = 5000;

const EXT: [&str; 5] = ["jpg", "jpeg", "png", "bmp", "gif"];

/// 系统目录/回收站等，遍历时直接跳过
const SKIP_DIRS: [&str; 6] = [
    "System Volume Information",
    "$RECYCLE.BIN",
    "$WinREAgent",
    "node_modules",
    "AppData",
    "Windows",
];

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|e| EXT.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// 扫描目录，返回按路径排序的图片列表。失败时返回空列表（不抛错）。
pub fn scan(folder: &str, recursive: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if folder.trim().is_empty() {
        return out;
    }
    let root = Path::new(folder);
    if !root.is_dir() {
        return out;
    }
    walk(root, recursive, 0, &mut out);
    out.sort();
    out.dedup();
    out
}

fn walk(dir: &Path, recursive: bool, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_FILES {
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            if recursive {
                walk(&path, recursive, depth + 1, out);
            }
        } else if ft.is_file() && is_image(&path) {
            out.push(path);
        }
    }
}

/// 目录直属图片数量（不递归），用于界面提示
#[allow(dead_code)]
pub fn count_top_level(folder: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return 0;
    };
    let mut n = 0;
    for e in entries.flatten() {
        if e.file_type().map(|t| t.is_file()).unwrap_or(false) && is_image(&e.path()) {
            n += 1;
        }
    }
    n
}

/// 当前文件夹里是否存在与 last 相同的文件（用于校验续播位置是否还有效）
#[allow(dead_code)]
pub fn exists_in(files: &[PathBuf], last: &str) -> bool {
    if last.is_empty() {
        return false;
    }
    let set: HashSet<&str> = files.iter().filter_map(|p| p.to_str()).collect();
    set.contains(last)
}
