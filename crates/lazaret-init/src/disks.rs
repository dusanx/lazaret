//! Finding disks by the serial the host gives them ("lazaret-" and a name), never by device
//! name or by filesystem label, which the guest could change.

use std::fs;
use std::path::{Path, PathBuf};

use crate::{Context, Res};

/// The disk the host attached as `name`: "base", "system", "home", "swap", "maps"...
pub fn find(name: &str) -> Res<PathBuf> {
    let serial = format!("lazaret-{name}");
    for entry in fs::read_dir("/sys/block").ctx("read /sys/block")? {
        let dev = entry.ctx("read /sys/block")?.file_name();
        let file = Path::new("/sys/block").join(&dev).join("serial");
        if fs::read_to_string(file).is_ok_and(|s| s.trim_end() == serial) {
            return Ok(Path::new("/dev").join(dev));
        }
    }
    Err(format!("no {name} disk"))
}
