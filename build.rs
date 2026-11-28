use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/windows.rc");
    println!("cargo:rerun-if-changed=assets/retropresence.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let resource = out.join("retropresence.res");
    let version = env::var("CARGO_PKG_VERSION").expect("Cargo package version");
    let numbers = ["MAJOR", "MINOR", "PATCH"]
        .map(|component| env::var(format!("CARGO_PKG_VERSION_{component}")).unwrap());
    let script = out.join("windows.rc");
    let source = include_str!("assets/windows.rc")
        .replace("RETRO_VERSION_TEXT", &format!("\"{version}\""))
        .replace("RETRO_VERSION", &format!("{}, 0", numbers.join(", ")));
    fs::write(&script, source).expect("Write Windows resource script");
    let status = Command::new("rc.exe")
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg(&script)
        .status()
        .expect("Run Cargo from a Visual Studio x64 Developer Command Prompt");
    assert!(status.success(), "Windows resource compilation failed");
    println!(
        "cargo:rustc-link-arg-bin=RetroPresence={}",
        resource.display()
    );
}
