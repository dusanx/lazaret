//! Finding disks by filesystem label, never by device name.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::{Context, Res};

const EXT4_SUPERBLOCK_OFFSET: u64 = 1024;
const EXT4_SUPERBLOCK_LEN: usize = 1024;
const EXT4_MAGIC_AT: usize = 0x38;
const EXT4_MAGIC: u16 = 0xEF53;
const EXT4_LABEL_AT: usize = 0x78;
const EXT4_LABEL_LEN: usize = 16;

/// Returns the device whose ext4 label is `label`. Exactly one disk must match.
pub fn find_by_label(label: &str) -> Res<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/sys/block").ctx("read /sys/block")? {
        let name = entry.ctx("read /sys/block")?.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("vd") {
            continue;
        }
        let dev = Path::new("/dev").join(name);
        if read_ext4_label(&dev)?.as_deref() == Some(label.as_bytes()) {
            found.push(dev);
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(format!("no disk with label {label}")),
        n => Err(format!("{n} disks with label {label}")),
    }
}

/// Returns the disk with virtio serial `serial`. The host sets serials; the guest can't.
pub fn find_by_serial(serial: &str) -> Res<PathBuf> {
    for entry in fs::read_dir("/sys/block").ctx("read /sys/block")? {
        let name = entry.ctx("read /sys/block")?.file_name();
        let file = Path::new("/sys/block").join(&name).join("serial");
        if fs::read_to_string(file).is_ok_and(|s| s.trim_end() == serial) {
            return Ok(Path::new("/dev").join(name));
        }
    }
    Err(format!("no disk with serial {serial}"))
}

fn read_ext4_label(dev: &Path) -> Res<Option<Vec<u8>>> {
    let what = format!("read superblock of {}", dev.display());
    let mut f = File::open(dev).ctx(&what)?;
    f.seek(SeekFrom::Start(EXT4_SUPERBLOCK_OFFSET)).ctx(&what)?;
    let mut sb = [0u8; EXT4_SUPERBLOCK_LEN];
    match f.read_exact(&mut sb) {
        Ok(()) => Ok(ext4_label(&sb).map(<[u8]>::to_vec)),
        // Too small to hold an ext4 superblock.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(format!("{what}: {e}")),
    }
}

const PAGE_SIZE: usize = 4096;
const SWAP_MAGIC: &[u8] = b"SWAPSPACE2";
const SWAP_LABEL_AT: usize = 1024 + 28;
const SWAP_LABEL_LEN: usize = 16;

/// Returns the swap disk labelled `label`, if there is one.
pub fn find_swap(label: &str) -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/block").ok()?;
    entries.flatten().find_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        if !name.starts_with("vd") {
            return None;
        }
        let dev = Path::new("/dev").join(name);
        let mut page = [0u8; PAGE_SIZE];
        File::open(&dev).ok()?.read_exact(&mut page).ok()?;
        (swap_label(&page)? == label.as_bytes()).then_some(dev)
    })
}

/// The label in a swap header (version 1), or None if `page` is not one.
fn swap_label(page: &[u8; PAGE_SIZE]) -> Option<&[u8]> {
    if &page[PAGE_SIZE - SWAP_MAGIC.len()..] != SWAP_MAGIC {
        return None;
    }
    let raw = &page[SWAP_LABEL_AT..SWAP_LABEL_AT + SWAP_LABEL_LEN];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    Some(&raw[..end])
}

/// The label stored in an ext2/3/4 superblock, or None if `sb` is not one.
fn ext4_label(sb: &[u8]) -> Option<&[u8]> {
    let magic = sb.get(EXT4_MAGIC_AT..EXT4_MAGIC_AT + 2)?;
    if u16::from_le_bytes([magic[0], magic[1]]) != EXT4_MAGIC {
        return None;
    }
    let raw = sb.get(EXT4_LABEL_AT..EXT4_LABEL_AT + EXT4_LABEL_LEN)?;
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    Some(&raw[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn superblock(magic: u16, label: &[u8]) -> Vec<u8> {
        let mut sb = vec![0u8; EXT4_SUPERBLOCK_LEN];
        sb[EXT4_MAGIC_AT..EXT4_MAGIC_AT + 2].copy_from_slice(&magic.to_le_bytes());
        sb[EXT4_LABEL_AT..EXT4_LABEL_AT + label.len()].copy_from_slice(label);
        sb
    }

    #[test]
    fn reads_label() {
        assert_eq!(
            ext4_label(&superblock(EXT4_MAGIC, b"lazaret-base")),
            Some(&b"lazaret-base"[..])
        );
    }

    #[test]
    fn full_length_label_has_no_terminator() {
        let label = b"0123456789abcdef";
        assert_eq!(ext4_label(&superblock(EXT4_MAGIC, label)), Some(&label[..]));
    }

    #[test]
    fn empty_label() {
        assert_eq!(ext4_label(&superblock(EXT4_MAGIC, b"")), Some(&b""[..]));
    }

    #[test]
    fn wrong_magic() {
        assert_eq!(ext4_label(&superblock(0x1234, b"lazaret-base")), None);
    }

    #[test]
    fn short_buffer() {
        assert_eq!(ext4_label(&[0u8; 0x40]), None);
    }
}
