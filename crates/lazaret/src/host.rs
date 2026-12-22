//! What the host has, for defaults and checks.

#[cfg(target_os = "linux")]
use std::fs;

use crate::config::{Config, Size};

pub fn cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Total memory.
#[cfg(target_os = "macos")]
pub fn memory() -> Option<Size> {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    String::from_utf8(out.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()
        .map(Size)
}

/// Total memory, from /proc/meminfo.
#[cfg(target_os = "linux")]
pub fn memory() -> Option<Size> {
    let info = fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(Size(kib * 1024))
}

/// Half the host's CPUs, 1 to 4.
pub fn default_cpus() -> u32 {
    (cpus() / 2).clamp(1, 4)
}

/// 2G, or a quarter of the host's memory if that is less (at least 512M).
pub fn default_memory() -> Size {
    let quarter = memory().map_or(2 << 30, |m| m.0 / 4);
    let mib = (quarter.min(2 << 30) >> 20).max(512);
    Size(mib << 20)
}

pub fn check_fits(config: &Config) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    kvm_features().map_err(|e| format!("{e}. See 'lazaret check'."))?;
    #[cfg(target_os = "macos")]
    if config.nested && !crate::check::nested_supported() {
        return Err("nested VMs need an M3 or newer and macOS 15 or newer: \
                    set nested = false, or start with --no-nested"
            .into());
    }
    let host_cpus = cpus();
    if config.cpus > host_cpus {
        return Err(format!(
            "the machine wants {} CPUs but this host has {host_cpus}",
            config.cpus
        ));
    }
    if let Some(total) = memory()
        && config.memory >= total
    {
        return Err(format!(
            "the machine wants {} memory but this host has {} in total",
            config.memory,
            total.human()
        ));
    }
    Ok(())
}

/// KVM_CAP_USER_MEMORY2 (Linux 6.8): Cloud Hypervisor v55 refuses to boot without it.
#[cfg(target_os = "linux")]
const KVM_CAP_USER_MEMORY2: u32 = 231;

/// Whether this host's KVM can run the pinned hypervisor; the reason, with what to do, if not.
/// Unknown (no /dev/kvm, or no access) counts as fine: the KVM check says what is wrong then.
#[cfg(target_os = "linux")]
pub fn kvm_features() -> Result<(), String> {
    let Ok(kvm) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    else {
        return Ok(());
    };
    if kvm_has(&kvm, KVM_CAP_USER_MEMORY2).unwrap_or(true) {
        return Ok(());
    }
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    Err(format!(
        "this host's KVM is too old for Cloud Hypervisor, which needs Linux 6.8 or newer \
         (KVM_CAP_USER_MEMORY2); this host runs {}",
        release.trim()
    ))
}

/// KVM_CHECK_EXTENSION: whether KVM has capability `cap`.
#[cfg(target_os = "linux")]
fn kvm_has(kvm: &fs::File, cap: u32) -> std::io::Result<bool> {
    use rustix::ioctl::{Ioctl, IoctlOutput, Opcode, ioctl, opcode};
    use std::ffi::c_void;

    struct CheckExtension(u32);
    // The argument is the capability number itself, not a pointer; the result is the return value.
    #[allow(unsafe_code)]
    unsafe impl Ioctl for CheckExtension {
        type Output = i32;
        const IS_MUTATING: bool = false;
        fn opcode(&self) -> Opcode {
            opcode::none(0xAE, 0x03)
        }
        fn as_ptr(&mut self) -> *mut c_void {
            self.0 as usize as *mut c_void
        }
        unsafe fn output_from_ptr(out: IoctlOutput, _: *mut c_void) -> rustix::io::Result<i32> {
            Ok(out)
        }
    }
    #[allow(unsafe_code)]
    let n = unsafe { ioctl(kvm, CheckExtension(cap)) }?;
    Ok(n > 0)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn kvm_capabilities() {
        let Ok(kvm) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
        else {
            return eprintln!("no usable /dev/kvm; skipped");
        };
        // KVM_CAP_USER_MEMORY (3) is in every KVM; a made-up number is in none.
        assert!(kvm_has(&kvm, 3).unwrap());
        assert!(!kvm_has(&kvm, 0x7fff_0000).unwrap());
    }
}
