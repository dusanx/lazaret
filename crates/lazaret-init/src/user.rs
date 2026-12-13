//! The guest's normal user (created in the base image). Sessions run as this user;
//! root is reached with sudo.

use std::fs;
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::Path;

use crate::{Context, Res};

pub const NAME: &str = "user";
pub const UID: u32 = 1000;
pub const GID: u32 = 1000;
pub const HOME: &str = "/home/user";
/// The tty group in Debian; owns terminal devices.
pub const TTY_GID: u32 = 5;

const SKEL: &str = "/etc/skel";
const HOME_NEW: &str = "/home/.user.new";

/// /dev/kvm (only with nested KVM) for the kvm group, as udev would set it.
pub fn share_kvm() {
    let dev = Path::new("/dev/kvm");
    if !dev.exists() {
        return;
    }
    let text = fs::read_to_string("/etc/group").unwrap_or_default();
    let Some(gid) = text
        .lines()
        .find(|l| l.split(':').next() == Some("kvm"))
        .and_then(|l| l.split(':').nth(2)?.parse().ok())
    else {
        return println!("lazaret-init: /dev/kvm: no kvm group; root only");
    };
    let res = chown(dev, Some(0), Some(gid))
        .and_then(|()| fs::set_permissions(dev, fs::Permissions::from_mode(0o660)));
    if let Err(e) = res {
        println!("lazaret-init: /dev/kvm: {e}");
    }
}

/// Creates the home directory on the home disk from /etc/skel, if it is missing.
pub fn ensure_home() -> Res<()> {
    if fs::symlink_metadata(HOME).is_ok() {
        return Ok(());
    }
    let new = Path::new(HOME_NEW);
    if fs::symlink_metadata(new).is_ok() {
        fs::remove_dir_all(new).ctx("remove unfinished home")?;
    }
    fs::create_dir(new).ctx("create home")?;
    copy_tree(Path::new(SKEL), new)?;
    chown(new, Some(UID), Some(GID)).ctx("chown home")?;
    fs::set_permissions(new, fs::Permissions::from_mode(0o700)).ctx("chmod home")?;
    fs::rename(new, HOME).ctx("rename home")?;
    println!("lazaret-init: created {HOME}");
    Ok(())
}

/// Copies directories and regular files, owned by the user.
fn copy_tree(from: &Path, to: &Path) -> Res<()> {
    for entry in fs::read_dir(from).ctx("read skel")? {
        let entry = entry.ctx("read skel")?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type().ctx("read skel")?;
        if kind.is_dir() {
            fs::create_dir(&target).ctx("copy skel")?;
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target).ctx("copy skel")?;
        } else {
            continue;
        }
        chown(&target, Some(UID), Some(GID)).ctx("chown skel copy")?;
    }
    Ok(())
}
