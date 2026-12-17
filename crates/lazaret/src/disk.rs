//! Creating the machine's disk files on the host. Files are sparse: they take space
//! only as the guest writes, and give it back when the guest discards.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PAGE_SIZE: usize = 4096;

/// A new, empty ext4 disk of `size` bytes labelled `label` (the guest finds disks by label).
pub fn create_ext4(path: &Path, size: u64, label: &str) -> Result<(), String> {
    let mke2fs = find_mke2fs()?;
    let tmp = new_path(path);
    let _ = fs::remove_file(&tmp);
    sparse_file(&tmp, size)?;
    // Inode tables marked as zeroed (the file is sparse), so the guest kernel doesn't fill
    // them in the background; the root directory owned by root, not by us.
    let out = Command::new(mke2fs)
        .args(["-q", "-F", "-t", "ext4", "-L", label])
        .args([
            "-E",
            "root_owner=0:0,lazy_itable_init=0,lazy_journal_init=1",
        ])
        .arg(&tmp)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("run mke2fs: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "mke2fs failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", tmp.display()))
}

/// A new swap disk of `size` bytes: a version 1 swap header labelled "lazaret-swap".
pub fn create_swap(path: &Path, size: u64) -> Result<(), String> {
    let pages = size / PAGE_SIZE as u64;
    if pages < 10 || pages > u64::from(u32::MAX) {
        return Err(format!("swap size {size} is out of range"));
    }
    let mut header = vec![0u8; PAGE_SIZE];
    header[1024..1028].copy_from_slice(&1u32.to_le_bytes()); // version
    header[1028..1032].copy_from_slice(&((pages - 1) as u32).to_le_bytes()); // last page
    let label = b"lazaret-swap";
    header[1052..1052 + label.len()].copy_from_slice(label);
    header[PAGE_SIZE - 10..].copy_from_slice(b"SWAPSPACE2");

    let tmp = new_path(path);
    let _ = fs::remove_file(&tmp);
    sparse_file(&tmp, size)?;
    let what = |e| format!("write {}: {e}", tmp.display());
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .map_err(what)?;
    f.write_all(&header).map_err(what)?;
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", tmp.display()))
}

/// Copies `src` to `dst` with `mode`, skipping holes and zero blocks so the copy stays sparse.
pub fn copy_sparse(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    use rustix::fs::{SeekFrom, seek};
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    const CHUNK: usize = 64 << 10;

    let from = File::open(src).map_err(|e| format!("open {}: {e}", src.display()))?;
    let size = from.metadata().map_err(|e| e.to_string())?.len();
    let tmp = new_path(dst);
    let _ = fs::remove_file(&tmp);
    let what = |e: std::io::Error| format!("write {}: {e}", tmp.display());
    let to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .map_err(what)?;
    let result = (|| {
        to.set_len(size).map_err(what)?;
        let mut buf = vec![0u8; CHUNK];
        let mut pos = 0;
        while pos < size {
            let Ok(data) = seek(&from, SeekFrom::Data(pos)) else {
                break; // no data after pos
            };
            let hole = seek(&from, SeekFrom::Hole(data)).unwrap_or(size);
            let mut at = data;
            while at < hole {
                let n = CHUNK.min((hole - at) as usize);
                from.read_exact_at(&mut buf[..n], at)
                    .map_err(|e| format!("read {}: {e}", src.display()))?;
                if buf[..n].iter().any(|&b| b != 0) {
                    to.write_all_at(&buf[..n], at).map_err(what)?;
                }
                at += n as u64;
            }
            pos = hole;
        }
        to.sync_all().map_err(what)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    fs::rename(&tmp, dst).map_err(|e| format!("rename {}: {e}", tmp.display()))
}

/// Bytes the file really takes on the host's disk.
pub fn allocated(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.blocks() * 512)
}

/// The size the guest sees.
pub fn apparent(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

fn sparse_file(path: &Path, size: u64) -> Result<(), String> {
    let what = |e| format!("create {}: {e}", path.display());
    File::create_new(path)
        .map_err(what)?
        .set_len(size)
        .map_err(what)
}

fn new_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    path.with_file_name(name)
}

/// mke2fs, which Debian and others keep in sbin, outside a normal user's PATH.
pub fn find_mke2fs() -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin".into(), "/sbin".into()])
        .map(|dir| dir.join("mke2fs"))
        .find(|p| p.is_file())
        .ok_or_else(|| "mke2fs not found; install e2fsprogs (run 'lazaret check')".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn sparse_copy_is_equal_and_sparse() {
        let dir = std::env::temp_dir().join(format!("lazaret-disk-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        let f = File::create(&src).unwrap();
        f.set_len(64 << 20).unwrap();
        f.write_all_at(b"start", 0).unwrap();
        f.write_all_at(&[0u8; 1 << 20], 8 << 20).unwrap();
        f.write_all_at(b"end", (64 << 20) - 3).unwrap();
        drop(f);
        copy_sparse(&src, &dst, 0o444).unwrap();
        assert_eq!(fs::read(&src).unwrap(), fs::read(&dst).unwrap());
        assert!(allocated(&dst).unwrap() < 1 << 20);
        assert!(fs::metadata(&dst).unwrap().permissions().readonly());
        fs::remove_dir_all(&dir).unwrap();
    }
}
