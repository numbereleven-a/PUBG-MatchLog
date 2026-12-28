use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn find_windows_kits_rc() -> Option<PathBuf> {
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };
    let mut bases = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        bases.push(PathBuf::from(pf86).join("Windows Kits").join("10").join("bin"));
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        bases.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
    }
    let mut candidates = Vec::new();
    for bin_dir in bases {
        let Ok(entries) = fs::read_dir(&bin_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let rc = entry.path().join(arch).join("rc.exe");
            if rc.is_file() {
                candidates.push(rc);
            }
        }
    }
    candidates.sort();
    candidates.pop()
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app_icon.ico");
    println!("cargo:rerun-if-env-changed=PATH");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let rc_path = PathBuf::from("assets").join("app.rc");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let is_release = env::var("PROFILE").as_deref() == Ok("release");

    if target_env == "msvc" {
        let res_file = out_dir.join("app_icon.res");
        let rc_bin = find_windows_kits_rc().unwrap_or_else(|| PathBuf::from("rc.exe"));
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
    match Command::new("windres")
        .arg("-I")
        .arg("assets")
        .arg(&rc_path)
        .arg("-O")
        .arg("coff")
        .arg("-o")
        .arg(&res_obj)
        .status()
    {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res_obj.display());
        }
        Ok(s) => {
            if is_release {
                panic!("windres exited with status {s}; refusing to build release without embedded icon");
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
