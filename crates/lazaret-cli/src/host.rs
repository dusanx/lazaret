//! What the host has, for defaults and checks.

use std::fs;

use crate::config::{Config, Size};

pub fn cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Total memory, from /proc/meminfo.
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
