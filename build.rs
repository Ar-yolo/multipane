use std::path::{Path, PathBuf};

fn main() {
    slint_build::compile("ui/app.slint").expect("slint compile failed");
    embed_windows_resources();
}

/// 把 assets/app.rc（VERSIONINFO + 程序图标）编进 exe。
///
/// 不编段资源的后果：任务管理器、文件属性、任务栏悬浮都只能显示文件名
/// `multipane.exe`，版本信息里也看不到产品名。
///
/// 找不到 rc.exe 时只告警不中断——没有版本资源程序照样能跑，不该因此挡住构建。
fn embed_windows_resources() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-env-changed=RC");

    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found; VERSIONINFO and app icon are skipped");
        return;
    };

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let res = out_dir.join("app.res");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");

    let output = std::process::Command::new(&rc)
        .args(["/nologo", "/c", "65001", "/fo"])
        .arg(&res)
        .arg("assets/app.rc")
        .current_dir(&manifest)
        .output();

    match output {
        Ok(o) if o.status.success() => {
            println!("cargo:rustc-link-arg={}", res.display());
        }
        Ok(o) => {
            // rc 的错误走 stdout，不占 stderr
            let msg = String::from_utf8_lossy(&o.stdout).trim().to_string();
            println!("cargo:warning=rc.exe failed ({}): {msg}", o.status);
        }
        Err(e) => println!("cargo:warning=could not run {}: {e}", rc.display()),
    }
}

/// 定位 rc.exe：环境变量 RC → PATH → Windows Kits 常见安装根（取版本最高的一版）。
fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RC") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }

    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(';').filter(|d| !d.is_empty()) {
            let cand = Path::new(dir).join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    let mut roots = Vec::new();
    if let Ok(d) = std::env::var("WindowsSdkDir") {
        roots.push(PathBuf::from(d));
    }
    if let Ok(d) = std::env::var("ProgramFiles(x86)") {
        roots.push(Path::new(&d).join("Windows Kits").join("10"));
    }
    if let Ok(d) = std::env::var("ProgramFiles") {
        roots.push(Path::new(&d).join("Windows Kits").join("10"));
    }
    // 非标准安装位置可用 RC 环境变量直接指定 rc.exe

    let mut best: Option<(String, PathBuf)> = None;
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root.join("bin")) else {
            continue;
        };
        for entry in entries.flatten() {
            let ver = entry.file_name().to_string_lossy().to_string();
            let cand = entry.path().join("x64").join("rc.exe");
            if !cand.is_file() {
                continue;
            }
            if best.as_ref().map(|(v, _)| ver > *v).unwrap_or(true) {
                best = Some((ver, cand));
            }
        }
    }
    best.map(|(_, p)| p)
}
