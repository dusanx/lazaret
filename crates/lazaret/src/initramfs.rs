//! The guest's initramfs: lazaret-init, built and embedded by build.rs, as /init in a cpio
//! archive. Written by lazaret itself, so init always matches this lazaret.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const INIT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lazaret-init"));

/// File times in the archive: the Debian snapshot date (2026-11-23), as for the base.
const MTIME: u32 = 1_795_392_000;

/// The archive in the "newc" format, as `cpio --format=newc --reproducible` writes it.
pub fn image(init: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(init.len() + 1024);
    entry(&mut out, ".", 0, 0o040755, 2, MTIME, &[]);
    entry(&mut out, "init", 1, 0o100755, 1, MTIME, init);
    entry(&mut out, "TRAILER!!!", 0, 0, 1, 0, &[]);
    out.resize(out.len().next_multiple_of(512), 0);
    out
}

fn entry(out: &mut Vec<u8>, name: &str, ino: u32, mode: u32, nlink: u32, mtime: u32, data: &[u8]) {
    let fields = [
        ino,
        mode,
        0, // uid
        0, // gid
        nlink,
        mtime,
        data.len() as u32,
        0, // devmajor
        0, // devminor
        0, // rdevmajor
        0, // rdevminor
        name.len() as u32 + 1,
        0, // check
    ];
    out.extend_from_slice(b"070701");
    for f in fields {
        out.extend_from_slice(format!("{f:08X}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// `dir/initramfs.cpio` with this lazaret's init, rewritten only when it differs.
pub fn ensure(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join("initramfs.cpio");
    let want = image(INIT);
    if fs::read(&path).is_ok_and(|have| have == want) {
        return Ok(path);
    }
    let fail = |e: std::io::Error| format!("write {}: {e}", path.display());
    fs::create_dir_all(dir).map_err(fail)?;
    // Unique per process: two starts may write at once; the rename makes either one whole.
    let tmp = dir.join(format!("initramfs.cpio.{}", std::process::id()));
    let written = fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(&want).and_then(|()| f.sync_all()))
        .and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(fail(e));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let img = image(b"abcde");
        assert_eq!(img.len(), 512);
        assert!(img.starts_with(b"070701"));
        // "." entry: header and name padded to 112 bytes, no data.
        assert_eq!(&img[110..112], b".\0");
        let init = &img[112..];
        assert_eq!(&init[6..14], b"00000001");
        assert_eq!(&init[14..22], b"000081ED");
        assert_eq!(&init[54..62], b"00000005");
        // name "init\0" ends at 115, padded to 116; then the data.
        assert_eq!(&init[110..116], b"init\0\0");
        assert_eq!(&init[116..121], b"abcde");
        assert!(img.windows(10).any(|w| w == b"TRAILER!!!"));
        assert!(INIT.starts_with(b"\x7fELF"));
    }
}
