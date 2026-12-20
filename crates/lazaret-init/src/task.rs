//! One-off jobs on a stopped machine's disks, in a boot of their own (lazaret resize). The
//! host reads the outcome from the serial log: "lazaret-task: ok" or "lazaret-task: error ...".

use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use rustix::mount::{UnmountFlags, unmount};

use crate::{Context, Res, disks, mounts};

const OLD: &str = "/mnt/old";
const NEW: &str = "/mnt/new";

/// The task on the kernel command line (lazaret.task=...), if any.
pub fn requested() -> Option<String> {
    let line = fs::read_to_string("/proc/cmdline").ok()?;
    line.split_whitespace()
        .find_map(|w| w.strip_prefix("lazaret.task="))
        .map(String::from)
}

pub fn run(task: &str) {
    match go(task) {
        Ok(()) => println!("lazaret-task: ok"),
        Err(e) => println!("lazaret-task: error {e}"),
    }
}

fn go(task: &str) -> Res<()> {
    mounts::scratch_root(&disks::find("base")?)?;
    mounts::switch_root()?;
    match task {
        // New disks (from the template) or ones the host made bigger: fill them.
        "grow" => {
            let mut grown = 0;
            for name in ["system", "home"] {
                let Ok(disk) = disks::find(name) else {
                    continue;
                };
                mounts::task_disk(&disk, NEW, false)?;
                mounts::grow(NEW, &disk)?;
                unmount(NEW, UnmountFlags::empty()).ctx("unmount")?;
                grown += 1;
            }
            if grown == 0 {
                return Err("no disk to grow".into());
            }
            Ok(())
        }
        // Everything on the old disk into a new, smaller one.
        "copy" => {
            let old = disks::find("old")?;
            let new = disks::find("new")?;
            mounts::task_disk(&old, OLD, true)?;
            mounts::task_disk(&new, NEW, false)?;
            mounts::grow(NEW, &new)?;
            copy()?;
            unmount(NEW, UnmountFlags::empty()).ctx("unmount the new disk")?;
            unmount(OLD, UnmountFlags::empty()).ctx("unmount the old disk")
        }
        _ => Err(format!("no task {task:?}")),
    }
}

fn copy() -> Res<()> {
    let total = used(OLD)?;
    let before = used(NEW)?;
    let mut cp = Command::new("/usr/bin/cp")
        .args(["-a", "--sparse=always", "/mnt/old/.", NEW])
        .env_clear()
        .spawn()
        .ctx("run cp")?;
    let status = loop {
        let status = cp.try_wait().ctx("wait for cp")?;
        let done = used(NEW)?.saturating_sub(before);
        println!("lazaret-task: copied {done} {total}");
        match status {
            Some(status) => break status,
            None => thread::sleep(Duration::from_secs(1)),
        }
    };
    if !status.success() {
        return Err(format!("cp failed ({status})"));
    }
    let (old, new) = (tally(Path::new(OLD))?, tally(Path::new(NEW))?);
    if old != new {
        return Err(format!(
            "the copy differs: {} entries and {} bytes, the old disk {} and {}",
            new.0, new.1, old.0, old.1
        ));
    }
    Ok(())
}

/// Bytes in use on the filesystem mounted on `dir`.
fn used(dir: &str) -> Res<u64> {
    let st = rustix::fs::statvfs(dir).ctx("statvfs")?;
    Ok(st.f_blocks.saturating_sub(st.f_bfree) * st.f_frsize)
}

/// Entries below `dir` and the bytes in its files.
fn tally(dir: &Path) -> Res<(u64, u64)> {
    let mut sum = (0, 0);
    for entry in fs::read_dir(dir).ctx(&dir.display().to_string())? {
        let path = entry.ctx("read dir")?.path();
        let meta = fs::symlink_metadata(&path).ctx(&path.display().to_string())?;
        sum.0 += 1;
        if meta.is_dir() {
            let (n, bytes) = tally(&path)?;
            sum = (sum.0 + n, sum.1 + bytes);
        } else if meta.is_file() {
            sum.1 += meta.len();
        }
    }
    Ok(sum)
}
