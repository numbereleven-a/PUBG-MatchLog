use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app_icon.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let rc_path = PathBuf::from("assets").join("app.rc");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_env == "msvc" {
        let res_file = out_dir.join("app_icon.res");
        match Command::new("rc.exe")
            .arg("/nologo")
            .arg("/I")
            .arg("assets")
            .arg("/fo")
            .arg(&res_file)
            .arg(&rc_path)
            .status()
        {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg={}", res_file.display());
            }
            Ok(s) => {
                println!("cargo:warning=rc.exe exited with status {s}; building without embedded icon");
            }
            Err(e) => {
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
            println!("cargo:rustc-link-arg={}", res_obj.display());
        }
        Ok(s) => {
            println!("cargo:warning=windres exited with status {s}; building without embedded icon");
        }
        Err(e) => {
            println!("cargo:warning=windres not found on PATH ({e}); building without embedded icon");
        }
    }
}
