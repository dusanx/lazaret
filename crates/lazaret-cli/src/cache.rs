//! What 'make build' puts in the cache: the files that run a VM, and the bases by hash.

use std::fs;
use std::path::PathBuf;

use crate::paths;

const BUILD_HINT: &str = "run 'make build' in the lazaret repository";

pub struct Runtime {
    pub hypervisor: PathBuf,
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
}

impl Runtime {
    pub fn find() -> Result<Runtime, String> {
        let dir = paths::cache_dir()?.join("runtime");
        let runtime = Runtime {
            hypervisor: dir.join("cloud-hypervisor"),
            kernel: dir.join("vmlinux"),
            initramfs: dir.join("initramfs.cpio"),
        };
        for f in [&runtime.hypervisor, &runtime.kernel, &runtime.initramfs] {
            if !f.is_file() {
                return Err(format!("missing {}; {BUILD_HINT}", f.display()));
            }
        }
        Ok(runtime)
    }
}

/// The sha256 of the newest base image.
pub fn current_base() -> Result<String, String> {
    let path = paths::cache_dir()?.join("bases/current");
    let hash = fs::read_to_string(&path).map_err(|_| {
        format!(
            "no base image yet ({} is missing); {BUILD_HINT}",
            path.display()
        )
    })?;
    let hash = hash.trim();
    if !valid_hash(hash) {
        return Err(format!("{} is not a sha256 hash", path.display()));
    }
    Ok(hash.to_string())
}

pub fn base_path(hash: &str) -> Result<PathBuf, String> {
    Ok(paths::cache_dir()?.join(format!("bases/{hash}.ext4")))
}

pub fn valid_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub fn short(hash: &str) -> &str {
    &hash[..12.min(hash.len())]
}
