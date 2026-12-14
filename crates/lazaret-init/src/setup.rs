//! What the host sends once per boot for credential binding: environment variables for
//! every session, files in /etc on a tmpfs (gone at power off), and files in the user's
//! home written only if missing.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, fchown};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use lazaret_proto::SetupItem;
use rustix::mount::{MountFlags, mount};

use crate::{Context, Res, user};

static ENV: OnceLock<Vec<(String, String)>> = OnceLock::new();
static APPLIED: Mutex<bool> = Mutex::new(false);

/// Variables from the host's setup, for sessions.
pub fn env() -> &'static [(String, String)] {
    ENV.get().map_or(&[], Vec::as_slice)
}

/// Applies the host's setup; a second one in the same boot is ignored.
pub fn apply(items: Vec<SetupItem>) {
    let mut applied = APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    if *applied {
        println!("lazaret-init: setup: already done this boot; ignored");
        return;
    }
    *applied = true;
    let mut env = Vec::new();
    let mut mounted: Vec<String> = Vec::new();
    for item in items {
        let done = match item {
            SetupItem::Env { name, value } => {
                env.push((name, value));
                Ok(())
            }
            SetupItem::EtcFile { dir, file, content } => {
                etc_file(&dir, &file, &content, &mut mounted)
            }
            SetupItem::HomeFile { file, content } => home_file(&file, &content),
        };
        if let Err(e) = done {
            println!("lazaret-init: setup: {e}");
        }
    }
    let names: Vec<&str> = env.iter().map(|(n, _)| n.as_str()).collect();
    println!("lazaret-init: setup: environment {}", names.join(" "));
    let _ = ENV.set(env);
}

/// /etc/DIR/FILE, on a tmpfs mounted over /etc/DIR the first time.
fn etc_file(dir: &str, file: &str, content: &[u8], mounted: &mut Vec<String>) -> Res<()> {
    let path = format!("/etc/{dir}");
    if !mounted.iter().any(|d| d == dir) {
        match fs::symlink_metadata(&path) {
            Ok(m) if !m.is_dir() => return Err(format!("{path} is not a folder")),
            Ok(_) => {}
            Err(_) => fs::create_dir(&path).ctx(&format!("create {path}"))?,
        }
        let flags = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
        mount(
            "tmpfs",
            path.as_str(),
            "tmpfs",
            flags,
            Some(c"mode=0755,size=1m"),
        )
        .ctx(&format!("mount a tmpfs on {path}"))?;
        mounted.push(dir.to_string());
    }
    let target = format!("{path}/{file}");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&target)
        .and_then(|mut f| f.write_all(content))
        .ctx(&format!("write {target}"))?;
    println!("lazaret-init: setup: {target} (until power off)");
    Ok(())
}

/// ~/FILE, owned by the user, only if nothing is there yet (never through a symlink).
fn home_file(file: &str, content: &[u8]) -> Res<()> {
    let target = Path::new(user::HOME).join(file);
    if fs::symlink_metadata(&target).is_ok() {
        return Ok(());
    }
    let shown = target.display().to_string();
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&target)
        .ctx(&format!("create {shown}"))?;
    fchown(&f, Some(user::UID), Some(user::GID)).ctx(&format!("chown {shown}"))?;
    f.write_all(content).ctx(&format!("write {shown}"))?;
    println!("lazaret-init: setup: created {shown}");
    Ok(())
}
