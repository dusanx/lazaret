//! File operations confined to one directory tree. Every path is resolved without following
//! any symlink and without leaving the tree (open_beneath), and the last name is used with *at
//! calls that never follow symlinks, so nothing a peer sends can reach outside the tree.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::Timespec;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Gid, Mode, OFlags, RawMode, RenameFlags, Stat, Timestamps, Uid,
    chownat, fchmod, fchown, fstat, futimens, mkdirat, openat, readlinkat, renameat_with, statat,
    symlinkat, unlinkat,
};
use rustix::io::Errno;

use crate::path::{self, TEMP_PREFIX};
use crate::sig::{self, Sig};

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Opens the directory `rel` under `dir` ("" is `dir` itself). Fails on any symlink on the way
/// and on anything that would leave `dir`.
#[cfg(target_os = "linux")]
fn open_beneath(dir: &OwnedFd, rel: &[u8]) -> Result<OwnedFd, Errno> {
    use rustix::fs::{ResolveFlags, openat2};
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
    let rel: &[u8] = if rel.is_empty() { b"." } else { rel };
    openat2(dir, rel, DIR_FLAGS, Mode::empty(), resolve)
}

/// No openat2 here: one name at a time, each opened without following a symlink.
#[cfg(not(target_os = "linux"))]
fn open_beneath(dir: &OwnedFd, rel: &[u8]) -> Result<OwnedFd, Errno> {
    let mut fd = openat(dir, ".", DIR_FLAGS, Mode::empty())?;
    if rel.is_empty() {
        return Ok(fd);
    }
    for name in rel.split(|&b| b == b'/') {
        if name.is_empty() || name == b"." || name == b".." {
            return Err(Errno::XDEV);
        }
        fd = openat(&fd, name, DIR_FLAGS, Mode::empty())?;
    }
    Ok(fd)
}

/// The map's own folder: its path is the user's, so it may be or pass through a symlink.
#[cfg(target_os = "linux")]
const ROOT_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
#[cfg(not(target_os = "linux"))]
const ROOT_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// What a stat says about an entry, to notice changes without reading the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    ino: u64,
    size: i64,
    mtime: (i64, u64),
    ctime: (i64, u64),
    mode: u32,
}

impl Key {
    // The field types differ between Linux and macOS.
    #[allow(clippy::unnecessary_cast)]
    pub fn of(st: &Stat) -> Key {
        Key {
            ino: st.st_ino,
            size: st.st_size,
            mtime: (st.st_mtime as i64, st.st_mtime_nsec as u64),
            ctime: (st.st_ctime as i64, st.st_ctime_nsec as u64),
            mode: mode(st),
        }
    }
}

/// The mode bits (u16 on macOS).
#[allow(clippy::unnecessary_cast)]
pub fn mode(st: &Stat) -> u32 {
    st.st_mode as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Link,
    Dir,
}

/// Regular files, symlinks and directories; everything else is skipped.
pub fn kind(st: &Stat) -> Option<Kind> {
    match FileType::from_raw_mode(st.st_mode) {
        FileType::RegularFile => Some(Kind::File),
        FileType::Symlink => Some(Kind::Link),
        FileType::Directory => Some(Kind::Dir),
        _ => None,
    }
}

pub fn exec(st: &Stat) -> bool {
    st.st_mode & 0o100 != 0
}

pub struct Root {
    fd: OwnedFd,
    pub path: PathBuf,
    /// Guest: files and directories made here belong to the user.
    owner: Option<(u32, u32)>,
}

fn missing(e: Errno) -> bool {
    e == Errno::NOENT || e == Errno::NOTDIR
}

impl Root {
    pub fn open(path: &Path, owner: Option<(u32, u32)>) -> io::Result<Root> {
        let fd = openat(CWD, path, ROOT_FLAGS, Mode::empty())?;
        Ok(Root {
            fd,
            path: path.to_path_buf(),
            owner,
        })
    }

    /// Opens a directory of the tree for reading ("" is the root).
    pub fn dir(&self, rel: &[u8]) -> Result<OwnedFd, Errno> {
        open_beneath(&self.fd, rel)
    }

    /// The directory holding `path` and its last name; missing directories are made if
    /// `create` (and fail if a file or symlink is in the way).
    pub fn parent<'p>(&self, path: &'p [u8], create: bool) -> Result<(OwnedFd, &'p [u8]), Errno> {
        let (dir, name) = path::split(path);
        match self.dir(dir) {
            Ok(fd) => Ok((fd, name)),
            Err(e) if create && e == Errno::NOENT => Ok((self.mkdirs(dir)?, name)),
            Err(e) => Err(e),
        }
    }

    /// Makes the directory `rel` and its parents as needed; opens it.
    pub fn mkdirs(&self, rel: &[u8]) -> Result<OwnedFd, Errno> {
        self.mkdirs_noting(rel, &mut Vec::new())
    }

    /// Like `mkdirs`; adds the directories it made to `made`, parents first.
    pub fn mkdirs_noting(&self, rel: &[u8], made: &mut Vec<Vec<u8>>) -> Result<OwnedFd, Errno> {
        let mut fd = self.dir(b"")?;
        let mut at = 0;
        for name in rel.split(|&b| b == b'/') {
            at += name.len() + usize::from(at > 0);
            match mkdirat(&fd, name, Mode::from_raw_mode(0o755)) {
                Ok(()) => {
                    self.own(&fd, name);
                    made.push(rel[..at].to_vec());
                }
                Err(e) if e == Errno::EXIST => {}
                Err(e) => return Err(e),
            }
            fd = open_beneath(&fd, name)?;
        }
        Ok(fd)
    }

    fn own(&self, dir: &OwnedFd, name: &[u8]) {
        if let Some((uid, gid)) = self.owner {
            let _ = chownat(
                dir,
                name,
                Some(Uid::from_raw_unchecked(uid)),
                Some(Gid::from_raw_unchecked(gid)),
                AtFlags::SYMLINK_NOFOLLOW,
            );
        }
    }

    pub fn mkdir(&self, path: &[u8]) -> Result<(), Errno> {
        let (dir, name) = self.parent(path, true)?;
        mkdirat(&dir, name, Mode::from_raw_mode(0o755))?;
        self.own(&dir, name);
        Ok(())
    }

    /// The entry at `path`, never following a symlink; None if missing.
    pub fn lstat(&self, path: &[u8]) -> Result<Option<Stat>, Errno> {
        let (dir, name) = match self.parent(path, false) {
            Ok(p) => p,
            Err(e) if missing(e) || e == Errno::LOOP || e == Errno::XDEV => return Ok(None),
            Err(e) => return Err(e),
        };
        match statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => Ok(Some(st)),
            Err(e) if missing(e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Opens a regular file for reading, checking it is still one.
    pub fn open_file(&self, dir: &OwnedFd, name: &[u8]) -> Result<(File, Stat), Errno> {
        let fd = openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let st = fstat(&fd)?;
        if kind(&st) != Some(Kind::File) {
            return Err(Errno::INVAL);
        }
        Ok((File::from(fd), st))
    }

    /// Reads what an entry is now. `st` came from a stat of the same name.
    pub fn sig_at(&self, dir: &OwnedFd, name: &[u8], st: &Stat) -> Result<Option<Sig>, Errno> {
        Ok(match kind(st) {
            None => None,
            Some(Kind::Dir) => Some(Sig::Dir),
            Some(Kind::Link) => {
                let target = readlinkat(dir, name, Vec::new())?;
                Some(Sig::Link {
                    hash: sig::of_bytes(target.as_bytes()),
                })
            }
            Some(Kind::File) => {
                let (mut f, st2) = self.open_file(dir, name)?;
                if st2.st_ino != st.st_ino {
                    return Err(Errno::AGAIN);
                }
                let (hash, size) = sig::of_reader(&mut f)
                    .map_err(|e| Errno::from_io_error(&e).unwrap_or(Errno::IO))?;
                Some(Sig::File {
                    exec: exec(&st2),
                    size,
                    hash,
                })
            }
        })
    }

    pub fn readlink(&self, path: &[u8]) -> Result<Vec<u8>, Errno> {
        let (dir, name) = self.parent(path, false)?;
        Ok(readlinkat(&dir, name, Vec::new())?.into_bytes())
    }

    /// A new temporary file next to where it will go.
    pub fn temp_file(&self, dir: &OwnedFd, exec: bool) -> Result<(Vec<u8>, File), Errno> {
        let mode = if self.owner.is_some() {
            if exec { 0o755 } else { 0o644 }
        } else if exec {
            0o777 // less the umask
        } else {
            0o666
        };
        loop {
            let name = temp_name();
            match openat(
                dir,
                name.as_slice(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(mode),
            ) {
                Ok(fd) => {
                    if let Some((uid, gid)) = self.owner {
                        fchown(
                            &fd,
                            Some(Uid::from_raw_unchecked(uid)),
                            Some(Gid::from_raw_unchecked(gid)),
                        )?;
                        fchmod(&fd, Mode::from_raw_mode(mode))?;
                    }
                    return Ok((name, File::from(fd)));
                }
                Err(e) if e == Errno::EXIST => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub fn temp_link(&self, dir: &OwnedFd, target: &[u8]) -> Result<Vec<u8>, Errno> {
        loop {
            let name = temp_name();
            match symlinkat(target, dir, name.as_slice()) {
                Ok(()) => {
                    self.own(dir, &name);
                    return Ok(name);
                }
                Err(e) if e == Errno::EXIST => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Moves `from` (in `dir`) over `name`; an existing directory there must be gone first.
    pub fn install(&self, dir: &OwnedFd, from: &[u8], name: &[u8]) -> Result<(), Errno> {
        renameat_with(dir, from, dir, name, RenameFlags::empty())
    }

    /// Renames `name` to a free name made from `name` and `suffix` (name.suffix, name.suffix-2..).
    /// Returns the new name.
    pub fn rename_aside(
        &self,
        dir: &OwnedFd,
        from: &[u8],
        name: &[u8],
        suffix: &str,
    ) -> Result<Vec<u8>, Errno> {
        for i in 1.. {
            let mut to = name.to_vec();
            to.extend_from_slice(suffix.as_bytes());
            if i > 1 {
                to.extend_from_slice(format!("-{i}").as_bytes());
            }
            if to.len() > 255 {
                return Err(Errno::NAMETOOLONG);
            }
            match renameat_with(dir, from, dir, to.as_slice(), RenameFlags::NOREPLACE) {
                Ok(()) => return Ok(to),
                Err(e) if e == Errno::EXIST => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    pub fn unlink(&self, dir: &OwnedFd, name: &[u8]) -> Result<(), Errno> {
        unlinkat(dir, name, AtFlags::empty())
    }

    pub fn rmdir(&self, dir: &OwnedFd, name: &[u8]) -> Result<(), Errno> {
        unlinkat(dir, name, AtFlags::REMOVEDIR)
    }

    /// Removes `path` and everything under it, never following symlinks.
    pub fn remove_tree(&self, path: &[u8]) -> Result<(), Errno> {
        let st = match self.lstat(path)? {
            Some(st) => st,
            None => return Ok(()),
        };
        let (parent, name) = self.parent(path, false)?;
        if kind(&st) != Some(Kind::Dir) {
            return self.unlink(&parent, name);
        }
        // Listed and closed first: deep trees must not hold a descriptor per level.
        let names = self.list(&self.dir(path)?)?;
        drop(parent);
        for n in names {
            self.remove_tree(&path::join(path, &n))?;
        }
        let (parent, name) = self.parent(path, false)?;
        self.rmdir(&parent, name)
    }

    /// The names in a directory, except . and ..
    pub fn list(&self, dir: &OwnedFd) -> Result<Vec<Vec<u8>>, Errno> {
        let mut names = Vec::new();
        for e in Dir::read_from(dir)? {
            let n = e?.file_name().to_bytes().to_vec();
            if n != b"." && n != b".." {
                names.push(n);
            }
        }
        Ok(names)
    }
}

fn temp_name() -> Vec<u8> {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = TEMP_PREFIX.to_vec();
    name.extend_from_slice(format!("{}.{n}", std::process::id()).as_bytes());
    name
}

/// Sets a file's modification (and access) time.
pub fn set_mtime(f: &File, mtime: (i64, u32)) -> Result<(), Errno> {
    let t = Timespec {
        tv_sec: mtime.0,
        tv_nsec: mtime.1.into(),
    };
    futimens(
        f.as_fd(),
        &Timestamps {
            last_access: t,
            last_modification: t,
        },
    )
}

/// Host files keep their permissions when replaced; only the exec bits follow the guest
/// (one for each read bit).
pub fn host_mode(old: u32, exec: bool) -> u32 {
    // No setuid or setgid on content that came from the guest.
    let base = old & 0o1666;
    if exec {
        base | ((old & 0o444) >> 2)
    } else {
        base
    }
}

#[allow(clippy::unnecessary_cast)]
pub fn chmod(f: &File, mode: u32) -> Result<(), Errno> {
    fchmod(f.as_fd(), Mode::from_raw_mode(mode as RawMode))
}

pub fn read_some(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match f.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("lazaret-sync-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn symlinks_never_lead_outside() {
        let d = tmp("escape");
        let (root, outside) = (d.join("root"), d.join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        symlink("../outside", root.join("rel")).unwrap();
        let r = Root::open(&root, None).unwrap();
        for p in [&b"link/x"[..], b"rel/x", b"link/a/b"] {
            assert!(r.parent(p, true).is_err(), "{p:?}");
            assert!(r.mkdir(p).is_err());
        }
        assert!(r.dir(b"link").is_err());
        assert!(r.lstat(b"link/x").unwrap().is_none());
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing written outside"
        );
        // The symlink itself can be read and replaced.
        assert_eq!(
            r.readlink(b"link").unwrap(),
            outside.as_os_str().as_encoded_bytes()
        );
        assert_eq!(kind(&r.lstat(b"link").unwrap().unwrap()), Some(Kind::Link));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn files_and_trees() {
        let d = tmp("ops");
        let r = Root::open(&d, None).unwrap();
        let (dir, name) = r.parent(b"a/b/f", true).unwrap();
        let (tmpname, mut f) = r.temp_file(&dir, true).unwrap();
        io::Write::write_all(&mut f, b"hi").unwrap();
        set_mtime(&f, (1_000_000, 5)).unwrap();
        r.install(&dir, &tmpname, name).unwrap();
        let st = r.lstat(b"a/b/f").unwrap().unwrap();
        assert_eq!((st.st_mtime, st.st_mtime_nsec), (1_000_000, 5));
        assert_eq!(
            r.sig_at(&dir, name, &st).unwrap(),
            Some(Sig::File {
                exec: true,
                size: 2,
                hash: sig::of_bytes(b"hi")
            })
        );
        let aside = r.rename_aside(&dir, name, name, ".c").unwrap();
        assert_eq!(aside, b"f.c");
        assert!(r.lstat(b"a/b/f.c").unwrap().is_some());
        r.remove_tree(b"a").unwrap();
        assert!(r.lstat(b"a").unwrap().is_none());
        assert_eq!(host_mode(0o640, true), 0o750);
        assert_eq!(host_mode(0o755, false), 0o644);
        assert_eq!(host_mode(0o4755, true), 0o755);
        fs::remove_dir_all(&d).unwrap();
    }
}
