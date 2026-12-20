//! Creating the machine's disk files on the host. Files are sparse: they take space
//! only as the guest writes, and give it back when the guest discards.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::Size;

const PAGE_SIZE: usize = 4096;

/// An empty ext4 filesystem of TEMPLATE_SIZE, as its non-zero pieces: offset (u64), length
/// (u32), bytes, all little-endian. Made by the ignored test make_template.
static TEMPLATE: &[u8] = include_bytes!("ext4-template.bin");
pub const TEMPLATE_SIZE: u64 = 256 << 20;

/// A new, empty ext4 disk of `size` bytes: the template in a sparse file. The guest grows the
/// filesystem to fill it (lazaret-init's grow), so the host never runs mke2fs.
pub fn create_ext4(path: &Path, size: u64) -> Result<(), String> {
    use std::os::unix::fs::FileExt;
    if size < TEMPLATE_SIZE {
        return Err(format!("disks must be at least {}", Size(TEMPLATE_SIZE)));
    }
    let tmp = new_path(path);
    let _ = fs::remove_file(&tmp);
    sparse_file(&tmp, size)?;
    let what = |e| format!("write {}: {e}", tmp.display());
    let written = (|| {
        let f = fs::OpenOptions::new().write(true).open(&tmp)?;
        for (at, bytes) in pieces(TEMPLATE) {
            f.write_all_at(bytes, at)?;
        }
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(what(e));
    }
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", tmp.display()))
}

fn pieces(mut packed: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    std::iter::from_fn(move || {
        let (head, rest) = packed.split_at_checked(12)?;
        let at = u64::from_le_bytes(head[..8].try_into().ok()?);
        let len = u32::from_le_bytes(head[8..].try_into().ok()?) as usize;
        let (bytes, rest) = rest.split_at_checked(len)?;
        packed = rest;
        Some((at, bytes))
    })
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

    /// The template is a clean filesystem, also once the disk is bigger. Needs e2fsck.
    #[test]
    fn template_is_clean() {
        let Some(e2fsck) = sbin("e2fsck") else {
            return eprintln!("no e2fsck; skipped");
        };
        let dir = std::env::temp_dir().join(format!("lazaret-tpl-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("d.ext4");
        create_ext4(&disk, 1 << 30).unwrap();
        assert!(allocated(&disk).unwrap() < 1 << 20);
        let out = std::process::Command::new(e2fsck)
            .arg("-fn")
            .arg(&disk)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(create_ext4(&dir.join("small"), TEMPLATE_SIZE - 1).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Makes ext4-template.bin: cargo test -p lazaret make_template -- --ignored
    /// Fixed time, UUID and hash seed, so the same e2fsprogs gives the same bytes.
    #[test]
    #[ignore]
    fn make_template() {
        let dir = std::env::temp_dir().join(format!("lazaret-tpl-make-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("t.ext4");
        File::create(&img).unwrap().set_len(TEMPLATE_SIZE).unwrap();
        let ok = std::process::Command::new(sbin("mke2fs").unwrap())
            .env("E2FSPROGS_FAKE_TIME", "1")
            .args([
                "-q", "-F", "-t", "ext4", "-T", "default", "-b", "4096", "-J", "size=64",
            ])
            .args(["-U", "4c617a61-7265-7400-0000-000000000000"])
            .args([
                "-E",
                "root_owner=0:0,lazy_itable_init=0,lazy_journal_init=1",
            ])
            .args(["-E", "hash_seed=4c617a61-7265-7400-0000-000000000001"])
            .arg(&img)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        // Non-zero pieces in steps of 64 bytes, joined when they touch.
        const STEP: usize = 64;
        let data = fs::read(&img).unwrap();
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (i, chunk) in data.chunks(STEP).enumerate() {
            if chunk.iter().all(|&b| b == 0) {
                continue;
            }
            match runs.last_mut() {
                Some((start, len)) if *start + *len == i * STEP => *len += chunk.len(),
                _ => runs.push((i * STEP, chunk.len())),
            }
        }
        let mut packed = Vec::new();
        for (at, len) in runs {
            packed.extend_from_slice(&(at as u64).to_le_bytes());
            packed.extend_from_slice(&(len as u32).to_le_bytes());
            packed.extend_from_slice(&data[at..at + len]);
        }
        let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ext4-template.bin");
        fs::write(out, packed).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    fn sbin(name: &str) -> Option<PathBuf> {
        ["/usr/sbin", "/sbin", "/usr/bin"]
            .iter()
            .map(|d| Path::new(d).join(name))
            .find(|p| p.is_file())
    }
}
