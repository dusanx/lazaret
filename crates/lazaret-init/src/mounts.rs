//! The guest mount layout and the switch from the initramfs to the overlay root.

use std::ffi::CStr;
use std::fs;
use std::path::Path;

use rustix::mount::{MountFlags, mount, mount_move};
use rustix::process::{chdir, chroot};

use crate::{Context, Res};

const NEWROOT: &str = "/newroot";
/// The base, and the kept system layer, as seen before switch_root.
pub const LOWER: &str = "/lower";
pub const SYSTEM_UPPER: &str = "/system/upper";
/// noinit_itable: inode tables of grown disks are holes in the host's file, zero already;
/// the kernel's background zeroing would only make the file use space.
pub const DISK_OPTIONS: &CStr = c"discard,noinit_itable";
const OVERLAY_OPTIONS: &CStr = c"lowerdir=/lower,upperdir=/system/upper,workdir=/system/work";

fn mount_fs(
    source: impl AsRef<Path>,
    target: &str,
    fstype: &str,
    flags: MountFlags,
    data: Option<&CStr>,
) -> Res<()> {
    let source = source.as_ref();
    fs::create_dir_all(target).ctx(&format!("create {target}"))?;
    mount(source, target, fstype, flags, data).ctx(&format!(
        "mount {} ({fstype}) on {target}",
        source.display()
    ))
}

fn mount_dev_proc_sys(prefix: &str) -> [(String, &'static str, MountFlags); 3] {
    [
        (
            format!("{prefix}/proc"),
            "proc",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        ),
        (
            format!("{prefix}/sys"),
            "sysfs",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        ),
        (format!("{prefix}/dev"), "devtmpfs", MountFlags::NOSUID),
    ]
}

/// Mounts /proc, /sys and /dev in the initramfs.
pub fn early() -> Res<()> {
    for (target, fstype, flags) in mount_dev_proc_sys("") {
        mount_fs(fstype, &target, fstype, flags, None)?;
    }
    Ok(())
}

/// Builds the new root: read-only base under the kept system layer (overlay), home on its
/// own disk.
pub fn root(base: &Path, system: &Path, home: &Path) -> Res<()> {
    // discard: space freed in the guest is freed in the host's sparse disk file too.
    mount_fs(
        system,
        "/system",
        "ext4",
        MountFlags::empty(),
        Some(DISK_OPTIONS),
    )?;
    overlay(base)?;
    mount_fs(
        home,
        &format!("{NEWROOT}/home"),
        "ext4",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(DISK_OPTIONS),
    )?;
    Ok(())
}

/// A root for one-off tasks: the base under a throwaway layer in memory.
pub fn scratch_root(base: &Path) -> Res<()> {
    mount_fs("tmpfs", "/system", "tmpfs", MountFlags::empty(), None)?;
    overlay(base)
}

/// The base, read-only, under the layer in /system.
fn overlay(base: &Path) -> Res<()> {
    // noload: never replay a journal on the read-only base.
    mount_fs(base, LOWER, "ext4", MountFlags::RDONLY, Some(c"noload"))?;
    for dir in [SYSTEM_UPPER, "/system/work"] {
        fs::create_dir_all(dir).ctx(&format!("create {dir}"))?;
    }
    mount_fs(
        "overlay",
        NEWROOT,
        "overlay",
        MountFlags::empty(),
        Some(OVERLAY_OPTIONS),
    )
}

/// Mounts an ext4 disk for a task: nothing on it runs.
pub fn task_disk(dev: &Path, target: &str, read_only: bool) -> Res<()> {
    let mut flags = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    if read_only {
        flags |= MountFlags::RDONLY;
    }
    mount_fs(dev, target, "ext4", flags, Some(c"noinit_itable"))
}

/// Grows the filesystem mounted on `dir` to fill its disk `dev`.
pub fn grow(dir: &str, dev: &Path) -> Res<()> {
    use std::io::{Seek, SeekFrom};
    let size = fs::File::open(dev)
        .and_then(|mut f| f.seek(SeekFrom::End(0)))
        .ctx("disk size")?;
    let block = rustix::fs::statvfs(dir).ctx("statvfs")?.f_bsize;
    let fs = fs::File::open(dir).ctx(dir)?;
    // EXT4_IOC_RESIZE_FS: the new size in blocks, as online resize2fs does it. Nothing to do
    // when the filesystem fills the disk already.
    #[allow(unsafe_code)]
    unsafe {
        use rustix::ioctl::{Setter, ioctl, opcode};
        ioctl(
            &fs,
            Setter::<{ opcode::write::<u64>(b'f', 16) }, u64>::new(size / block),
        )
    }
    .ctx("grow the filesystem")
}

/// Moves the early mounts into the new root, adds the runtime mounts and makes it `/`.
pub fn switch_root() -> Res<()> {
    for ((from, _, _), (to, _, _)) in mount_dev_proc_sys("")
        .into_iter()
        .zip(mount_dev_proc_sys(NEWROOT))
    {
        mount_move(&from, &to).ctx(&format!("move {from} to {to}"))?;
    }

    let nosuid_nodev = MountFlags::NOSUID | MountFlags::NODEV;
    mount_fs(
        "devpts",
        &format!("{NEWROOT}/dev/pts"),
        "devpts",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        Some(c"gid=5,mode=620,ptmxmode=666"),
    )?;
    mount_fs(
        "tmpfs",
        &format!("{NEWROOT}/dev/shm"),
        "tmpfs",
        nosuid_nodev,
        Some(c"mode=1777"),
    )?;
    mount_fs(
        "tmpfs",
        &format!("{NEWROOT}/run"),
        "tmpfs",
        nosuid_nodev,
        Some(c"mode=755"),
    )?;
    mount_fs(
        "tmpfs",
        &format!("{NEWROOT}/tmp"),
        "tmpfs",
        nosuid_nodev,
        Some(c"mode=1777"),
    )?;

    // Made by udev on a normal system; shells need /dev/fd for <(...) process substitution.
    for (link, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let path = format!("{NEWROOT}/dev/{link}");
        match std::os::unix::fs::symlink(target, &path) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("link {path}: {e}"));
            }
            _ => {}
        }
    }

    chdir(NEWROOT).ctx("chdir to new root")?;
    mount_move(".", "/").ctx("move new root to /")?;
    chroot(".").ctx("chroot to new root")?;
    chdir("/").ctx("chdir to /")?;
    Ok(())
}
