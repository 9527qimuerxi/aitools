use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/traffic.ico");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res = out.join("app.res");
    let windres = r"D:\install\rust\msys64\mingw64\bin\windres.exe";
    let status = Command::new(windres)
        .args(["-I", "assets", "-i", "assets/app.rc", "-O", "coff", "-o"])
        .arg(&res)
        .status()
        .expect("windres not found");
    if !status.success() {
        panic!("windres failed");
    }
    println!("cargo:rustc-link-arg={}", res.display());
}