//! One-off jobs on a stopped machine's disks, in a boot of their own (lazaret resize). The
//! host reads the outcome from the serial log: "lazaret-task: ok" or "lazaret-task: error ...".

use std::fs::{self, File};
use std::io::{Seek, SeekFrom};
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
    mounts::scratch_root(&disks::find_by_serial("lazaret-base")?)?;
    mounts::switch_root()?;
    match task {
        // The host made the disk bigger: the filesystem follows.
        "grow" => {
            let disk = disks::find_by_serial("lazaret-disk")?;
            mounts::task_disk(&disk, NEW, false)?;
            grow(NEW, &disk)?;
            unmount(NEW, UnmountFlags::empty()).ctx("unmount")
        }
        // Everything on the old disk into a new, smaller one.
        "copy" => {
            let old = disks::find_by_serial("lazaret-old")?;
            let new = disks::find_by_serial("lazaret-new")?;
            mounts::task_disk(&old, OLD, true)?;
            mounts::task_disk(&new, NEW, false)?;
            grow(NEW, &new)?;
            copy()?;
            unmount(NEW, UnmountFlags::empty()).ctx("unmount the new disk")?;
            unmount(OLD, UnmountFlags::empty()).ctx("unmount the old disk")
        }
        _ => Err(format!("no task {task:?}")),
    }
}

/// Grows the filesystem mounted on `dir` to fill its disk `dev`.
fn grow(dir: &str, dev: &Path) -> Res<()> {
    let size = File::open(dev)
        .and_then(|mut f| f.seek(SeekFrom::End(0)))
        .ctx("disk size")?;
    let block = rustix::fs::statvfs(dir).ctx("statvfs")?.f_bsize;
    let blocks = size / block;
    let fs = File::open(dir).ctx(dir)?;
    // EXT4_IOC_RESIZE_FS: the new size in blocks, as online resize2fs does it.
    #[allow(unsafe_code)]
    unsafe {
        use rustix::ioctl::{Setter, ioctl, opcode};
        ioctl(
            &fs,
            Setter::<{ opcode::write::<u64>(b'f', 16) }, u64>::new(blocks),
        )
    }
    .ctx("grow the filesystem")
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
