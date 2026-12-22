//! Builds lazaret-init for the guest (static, musl) and puts it in OUT_DIR for include_bytes.
//! The same settings in the repository and from a published crate, so the bytes match.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    // The guest runs on the host's architecture.
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH");
    let target = format!("{arch}-unknown-linux-musl");
    let target = target.as_str();
    let source = PathBuf::from(env::var("DEP_LAZARET_INIT_SOURCE").expect("lazaret-init source"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let target_dir = out.join("init-target");
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    // Crates.io sources live in the cargo home; their paths end up in panic messages.
    let cargo_home = env::var("CARGO_HOME")
        .unwrap_or_else(|_| format!("{}/.cargo", env::var("HOME").unwrap_or_default()));

    if !has_target(&rustc, target) {
        panic!(
            "\n\nThe Rust target {target} is missing; lazaret-init is built for it.\n\
             Add it with:  rustup target add {target}\n\n"
        );
    }

    let mut cargo = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    // Drop what cargo set for this build script, so the inner build is a plain one.
    for (key, _) in env::vars_os() {
        let key = key.to_string_lossy().into_owned();
        let keep = ["CARGO_HOME", "CARGO_NET_", "CARGO_HTTP_", "CARGO_REGISTR"]
            .iter()
            .any(|k| key.starts_with(k));
        let drop = (key.starts_with("CARGO_") && !keep)
            || key.starts_with("DEP_")
            || [
                "OUT_DIR",
                "TARGET",
                "HOST",
                "PROFILE",
                "OPT_LEVEL",
                "DEBUG",
                "NUM_JOBS",
                "RUSTDOC",
                "RUSTC_LINKER",
                "RUSTFLAGS",
                "RUSTC_WORKSPACE_WRAPPER",
            ]
            .contains(&key.as_str());
        if drop {
            cargo.env_remove(&key);
        }
    }
    if arch == "aarch64" {
        // No musl cross linker needed: rust-lld comes with rustup.
        cargo.env("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld");
    }
    let status = cargo
        .env("RUSTC", &rustc)
        .env(
            "CARGO_ENCODED_RUSTFLAGS",
            format!("--remap-path-prefix={cargo_home}=/cargo"),
        )
        // The workspace's release profile, spelled out: a published crate doesn't carry it.
        .env("CARGO_PROFILE_RELEASE_LTO", "true")
        .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1")
        .env("CARGO_PROFILE_RELEASE_PANIC", "abort")
        .env("CARGO_PROFILE_RELEASE_STRIP", "true")
        .args(["build", "--release", "--locked", "--bin", "lazaret-init"])
        .args(["--target", target])
        .arg("--manifest-path")
        .arg(source.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir)
        .status()
        .expect("run cargo for lazaret-init");
    assert!(status.success(), "building lazaret-init failed");

    let built = target_dir.join(target).join("release");
    fs::copy(built.join("lazaret-init"), out.join("lazaret-init")).expect("copy lazaret-init");
    // Cargo's list of every file that went into init: rebuild when any of them changes.
    let deps = fs::read_to_string(built.join("lazaret-init.d")).expect("lazaret-init.d");
    for path in dep_paths(&deps) {
        println!("cargo::rerun-if-changed={}", path.display());
    }
    println!(
        "cargo::rerun-if-changed={}",
        source.join("Cargo.toml").display()
    );
    if let Some(lock) = find_up(&source, "Cargo.lock") {
        println!("cargo::rerun-if-changed={}", lock.display());
    }
}

fn has_target(rustc: &str, target: &str) -> bool {
    let Ok(out) = Command::new(rustc).args(["--print", "sysroot"]).output() else {
        return false;
    };
    let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Path::new(&sysroot)
        .join("lib/rustlib")
        .join(target)
        .is_dir()
}

/// The prerequisites in a make-style depfile ("out: a b\ c"), unescaped.
fn dep_paths(depfile: &str) -> Vec<PathBuf> {
    let Some((_, deps)) = depfile.lines().next().and_then(|l| l.split_once(": ")) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    let mut cur = String::new();
    let mut chars = deps.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => cur.extend(chars.next()),
            ' ' => {
                if !cur.is_empty() {
                    paths.push(PathBuf::from(std::mem::take(&mut cur)));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        paths.push(PathBuf::from(cur));
    }
    paths
}

fn find_up(start: &Path, name: &str) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}
