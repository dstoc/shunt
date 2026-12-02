use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=guest/Cargo.toml");
    println!("cargo:rerun-if-changed=guest/Cargo.lock");
    println!("cargo:rerun-if-changed=guest/src");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = out.join("guest-target");
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").expect("Cargo home")).join(".cargo"));
    let guest = env::current_dir().unwrap().join("guest");
    let flags = format!(
        "--remap-path-prefix={}=/guest\x1f--remap-path-prefix={}=/cargo",
        guest.display(),
        home.display()
    );
    let mut cargo = Command::new(env::var_os("CARGO").unwrap());
    // Clippy runs separately on guest source. Always embed a rustc-built
    // release artifact, including when the parent command is cargo clippy.
    if env::var_os("CLIPPY_ARGS").is_some() {
        cargo
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("CLIPPY_ARGS");
    }
    let status = cargo
        .current_dir(&guest)
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        .status()
        .expect("run Cargo for the fixed policy guest");
    assert!(status.success(), "failed to build the policy guest");
    fs::copy(
        target.join("wasm32-unknown-unknown/release/shunt_policy_guest.wasm"),
        out.join("shunt_policy_guest.wasm"),
    )
    .unwrap();
}
