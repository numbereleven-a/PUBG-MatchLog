use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn parse_sdk_version(name: &str) -> Vec<u32> {
    name.split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

fn host_sdk_arches() -> &'static [&'static str] {
    match std::env::consts::ARCH {
        "aarch64" => &["arm64", "x64", "x86"],
        "x86" => &["x86"],
        _ => &["x64", "x86"],
    }
}

fn best_rc_in_bin_dir(bin_dir: &PathBuf, arches: &[&str]) -> Option<(Vec<u32>, usize, PathBuf)> {
    let mut best: Option<(Vec<u32>, usize, PathBuf)> = None;
    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let ver = parse_sdk_version(&entry.file_name().to_string_lossy());
            for (rank, arch) in arches.iter().enumerate() {
                let rc = entry.path().join(arch).join("rc.exe");
                if rc.is_file() {
                    let cand = (ver.clone(), usize::MAX - rank, rc);
                    if best
                        .as_ref()
                        .is_none_or(|b| cand.0 > b.0 || (cand.0 == b.0 && cand.1 > b.1))
                    {
                        best = Some(cand);
                    }
                    break;
                }
            }
        }
    }
    if best.is_some() {
        return best;
    }
    for (rank, arch) in arches.iter().enumerate() {
        let rc = bin_dir.join(arch).join("rc.exe");
        if rc.is_file() {
            return Some((Vec::new(), usize::MAX - rank, rc));
        }
    }
    None
}

fn find_windows_kits_rc() -> Option<PathBuf> {
    let arches = host_sdk_arches();
    if let Ok(sdk_dir) = env::var("WindowsSdkDir") {
        let sdk_bin = PathBuf::from(sdk_dir).join("bin");
        if let Some((_, _, rc)) = best_rc_in_bin_dir(&sdk_bin, arches) {
            return Some(rc);
        }
    }
    let mut bases = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        bases.push(PathBuf::from(pf86).join("Windows Kits").join("10").join("bin"));
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        bases.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
    }
    let mut best: Option<(Vec<u32>, usize, PathBuf)> = None;
    for bin_dir in bases {
        if let Some(cand) = best_rc_in_bin_dir(&bin_dir, arches) {
            if best
                .as_ref()
                .is_none_or(|b| cand.0 > b.0 || (cand.0 == b.0 && cand.1 > b.1))
            {
                best = Some(cand);
            }
        }
    }
    best.map(|(_, _, p)| p)
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(exe);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app_icon.ico");
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    println!("cargo:rerun-if-env-changed=ProgramFiles(x86)");
    println!("cargo:rerun-if-env-changed=ProgramFiles");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let rc_path = PathBuf::from("assets").join("app.rc");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let is_release = env::var("PROFILE").as_deref() == Ok("release");

    if target_env == "msvc" {
        let res_file = out_dir.join("app_icon.res");
        let rc_bin = find_on_path("rc.exe")
            .or_else(find_windows_kits_rc)
            .unwrap_or_else(|| PathBuf::from("rc.exe"));
        match Command::new(&rc_bin)
            .arg("/nologo")
            .arg("/I")
            .arg("assets")
            .arg("/fo")
            .arg(&res_file)
            .arg(&rc_path)
            .status()
        {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg-bins={}", res_file.display());
            }
            Ok(s) => {
                if is_release {
                    panic!("rc.exe ({}) exited with status {s}; refusing to build release without embedded icon", rc_bin.display());
                }
                println!("cargo:warning=rc.exe exited with status {s}; building without embedded icon");
            }
            Err(e) => {
                if is_release {
                    panic!("rc.exe not found ({e}); refusing to build release without embedded icon");
                }
                println!("cargo:warning=rc.exe not found on PATH ({e}); building without embedded icon");
            }
        }
        return;
    }

    let res_obj = out_dir.join("app_icon.o");
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let windres_candidates: &[&str] = match target_arch.as_str() {
        "x86_64" => &["x86_64-w64-mingw32-windres", "llvm-windres", "windres"],
        "x86" => &["i686-w64-mingw32-windres", "llvm-windres", "windres"],
        "aarch64" => &["aarch64-w64-mingw32-windres", "llvm-windres", "windres"],
        _ => &["llvm-windres", "windres"],
    };
    let windres_bin = windres_candidates
        .iter()
        .find_map(|name| find_on_path(&format!("{name}{exe_suffix}")))
        .unwrap_or_else(|| PathBuf::from("windres"));
    let is_llvm_windres = windres_bin
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().contains("llvm-windres"));
    let mut cmd = Command::new(&windres_bin);
    cmd.arg("-I").arg("assets").arg(&rc_path).arg("-O").arg("coff");
    if let Some(fmt) = match target_arch.as_str() {
        "x86_64" => Some("pe-x86-64"),
        "x86" => Some("pe-i386"),
        "aarch64" if is_llvm_windres => Some("aarch64-w64-mingw32"),
        _ => None,
    } {
        cmd.arg("-F").arg(fmt);
    }
    cmd.arg("-o").arg(&res_obj);
    match cmd.status() {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res_obj.display());
        }
        Ok(s) => {
            if is_release {
                panic!("windres ({}) exited with status {s}; refusing to build release without embedded icon", windres_bin.display());
            }
            println!("cargo:warning=windres exited with status {s}; building without embedded icon");
        }
        Err(e) => {
            if is_release {
                panic!("windres not found ({e}); refusing to build release without embedded icon");
            }
            println!("cargo:warning=windres not found on PATH ({e}); building without embedded icon");
        }
    }
}
