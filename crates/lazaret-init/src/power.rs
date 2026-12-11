//! Shutting the guest down.

use rustix::fs::sync;
use rustix::mount::{MountFlags, mount_remount};
use rustix::system::{RebootCommand, reboot};

/// Flushes and protects persistent data, then powers off. Never returns.
pub fn power_off() -> ! {
    sync();
    // Fails harmlessly if home was never mounted.
    let _ = mount_remount("/home", MountFlags::RDONLY, "");
    sync();
    if let Err(e) = reboot(RebootCommand::PowerOff) {
        eprintln!("lazaret-init: power off failed: {e}");
    }
    loop {
        std::thread::park();
    }
}
