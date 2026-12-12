//! The sync engine, the same on host and guest. A reader thread applies what the peer
//! sends; a sender thread watches the maps (inotify), scans what changed and sends it.
//!
//! Each side keeps, per path, what it has (`local`) and what it believes the peer has
//! (`synced`). A change carries the sender's `synced` as its base: if the receiver still
//! has the base, the change applies; otherwise both sides changed it. Then the host's
//! version wins and the guest's is kept beside it as name.lazaret-conflict.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::fs::{AtFlags, statat};
use rustix::io::Errno;

use crate::fsops::{self, Key, Kind, Root, kind};
use crate::msg::{self, CHUNK, Msg};
use crate::path::{self, CONFLICT_SUFFIX, Protect, show};
use crate::sig::{Hash, Sig};

const DEBOUNCE: Duration = Duration::from_millis(300);
const MAX_DELAY: Duration = Duration::from_secs(2);
const FULL_RESCAN: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Host,
    Guest,
}

pub struct MapSpec {
    /// The map's number in Hello; messages use it.
    pub id: u16,
    pub name: String,
    pub root: Root,
    /// Host: guest changes to these paths are held.
    pub protect: Protect,
    /// Host: where held changes are kept.
    pub held: Option<PathBuf>,
}

pub trait Hooks: Send + std::marker::Sync + 'static {
    fn log(&self, line: &str);
    /// Guest: the first copy of a map has arrived; make it visible.
    fn ready(&self, _map: usize) -> Result<(), String> {
        Ok(())
    }
    /// Host: the first copy of a map was sent.
    fn copied(&self, _map: usize, _files: u64, _bytes: u64) {}
}

#[derive(Default, Debug)]
struct Entry {
    local: Option<(Key, Sig)>,
    synced: Option<Sig>,
}

type Index = BTreeMap<Vec<u8>, Entry>;

/// A directory made when first needed.
struct Lazy {
    path: Option<PathBuf>,
    root: OnceLock<Root>,
}

impl Lazy {
    fn get(&self) -> Result<&Root, String> {
        if let Some(r) = self.root.get() {
            return Ok(r);
        }
        let path = self.path.as_ref().ok_or("not available")?;
        fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let r = Root::open(path, None).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(self.root.get_or_init(|| r))
    }
}

impl MapRt {
    /// Where a guest change lands: the map, or held changes.
    fn target(&self, held: bool) -> Result<&Root, String> {
        if held {
            self.held.get()
        } else {
            Ok(&self.root)
        }
    }

    /// Host: would removing the directory `path` remove a protected file? Read from disk,
    /// since the index may not know the newest host files; unreadable counts as yes.
    fn protects_within(&self, path: &[u8]) -> bool {
        let Ok(names) = self.root.dir(path).and_then(|d| self.root.list(&d)) else {
            return true;
        };
        names.iter().any(|n| {
            let p = path::join(path, n);
            match self.root.lstat(&p) {
                Ok(Some(st)) if kind(&st) == Some(Kind::Dir) => self.protects_within(&p),
                Ok(Some(_)) => self.protect.holds(&p),
                Ok(None) => false,
                Err(_) => true,
            }
        })
    }
}

struct MapRt {
    id: u16,
    name: String,
    root: Root,
    protect: Protect,
    held: Lazy,
    index: Mutex<Index>,
    /// Something was kept here against the peer's change: scan soon, to send it back.
    rescan: AtomicBool,
    ready: AtomicBool,
}

struct Shared {
    side: Side,
    maps: Vec<MapRt>,
    hooks: Box<dyn Hooks>,
    activity: Mutex<Instant>,
    flushed: AtomicBool,
    /// Host: the guest asked for Flushed.
    flush_asked: AtomicBool,
    closed: AtomicBool,
}

impl Shared {
    fn touch(&self) {
        *lock(&self.activity) = Instant::now();
    }
    fn log(&self, line: &str) {
        self.hooks.log(line);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

enum Cmd {
    Scan(usize),
    Flush,
    Stop,
}

/// A running sync. Dropping it does not stop the threads; call stop().
pub struct Sync {
    shared: Arc<Shared>,
    tx: Sender<Cmd>,
    threads: Vec<JoinHandle<()>>,
}

/// Starts syncing over a connection whose handshake is done. The host sends the first
/// copy of every map, then each side sends its changes.
pub fn start(
    side: Side,
    specs: Vec<MapSpec>,
    hooks: Box<dyn Hooks>,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
) -> Sync {
    let maps = specs
        .into_iter()
        .map(|s| MapRt {
            id: s.id,
            name: s.name,
            root: s.root,
            protect: s.protect,
            held: Lazy {
                path: s.held,
                root: OnceLock::new(),
            },
            index: Mutex::new(Index::new()),
            rescan: AtomicBool::new(false),
            ready: AtomicBool::new(side == Side::Host),
        })
        .collect();
    let shared = Arc::new(Shared {
        side,
        maps,
        hooks,
        activity: Mutex::new(Instant::now()),
        flushed: AtomicBool::new(false),
        flush_asked: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    });
    let (tx, rx) = mpsc::channel();
    let r = {
        let (shared, tx) = (Arc::clone(&shared), tx.clone());
        thread::spawn(move || read_loop(&shared, reader, &tx))
    };
    let s = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || send_loop(&shared, writer, &rx))
    };
    Sync {
        shared,
        tx,
        threads: vec![r, s],
    }
}

impl Sync {
    /// Guest: sends everything not yet sent, then waits until the host confirms it applied
    /// it all. Gives up after `quiet` without any traffic.
    pub fn flush(&self, quiet: Duration) -> bool {
        self.shared.touch();
        self.shared.flushed.store(false, Ordering::SeqCst);
        if self.tx.send(Cmd::Flush).is_err() {
            return false;
        }
        loop {
            if self.shared.flushed.load(Ordering::SeqCst) {
                return true;
            }
            if self.shared.closed.load(Ordering::SeqCst)
                || lock(&self.shared.activity).elapsed() > quiet
            {
                return false;
            }
            thread::sleep(POLL);
        }
    }

    /// Host: the guest flushed everything and the host applied it.
    pub fn flushed(&self) -> bool {
        self.shared.flushed.load(Ordering::SeqCst)
    }

    /// When data last moved, either way.
    pub fn last_activity(&self) -> Instant {
        *lock(&self.shared.activity)
    }

    pub fn stop(self) {
        let _ = self.tx.send(Cmd::Stop);
        self.shared.closed.store(true, Ordering::SeqCst);
        // The reader may be blocked on the connection; the caller closes it.
        for t in self.threads.into_iter().skip(1) {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------- receiving

struct Incoming {
    map: usize,
    path: Vec<u8>,
    base: Option<Sig>,
    exec: bool,
    mtime: (i64, u32),
    held: bool,
    hash: Hash,
    /// None if it can't be written; the data is then read and dropped.
    temp: Option<(OwnedFd, Vec<u8>, File)>,
}

fn read_loop(sh: &Shared, mut r: Box<dyn Read + Send>, tx: &Sender<Cmd>) {
    let mut incoming: Option<Incoming> = None;
    let result = loop {
        let m = match msg::read(&mut r) {
            Ok(Some(m)) => m,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        sh.touch();
        if let Err(e) = receive(sh, m, &mut incoming, tx) {
            break Err(e);
        }
    };
    if let Some(inc) = incoming.take() {
        drop_temp(sh, &inc);
    }
    if let Err(e) = result
        && !sh.closed.load(Ordering::SeqCst)
    {
        sh.log(&format!("sync stopped: {e}"));
    }
    sh.closed.store(true, Ordering::SeqCst);
    let _ = tx.send(Cmd::Stop);
}

fn map_of(sh: &Shared, map: u16) -> Result<usize, String> {
    sh.maps
        .iter()
        .position(|m| m.id == map)
        .ok_or_else(|| format!("unknown map {map}"))
}

/// Handles one message. Errors end the connection: they mean the peer broke the protocol.
fn receive(
    sh: &Shared,
    m: Msg,
    inc: &mut Option<Incoming>,
    tx: &Sender<Cmd>,
) -> Result<(), String> {
    let guest = sh.side == Side::Guest;
    if inc.is_some() && !matches!(m, Msg::Data(_) | Msg::FileEnd | Msg::FileAbort) {
        return Err("message inside a file transfer".into());
    }
    if !guest
        && matches!(
            m,
            Msg::FileStart { .. } | Msg::Symlink { .. } | Msg::Mkdir { .. } | Msg::Remove { .. }
        )
    {
        // A change after Flushed: the last flush no longer covers everything.
        sh.flushed.store(false, Ordering::SeqCst);
    }
    match m {
        Msg::FileStart {
            map,
            path,
            base,
            exec,
            mtime,
        } => {
            let i = map_of(sh, map)?;
            *inc = Some(start_file(sh, i, path, base, exec, mtime));
        }
        Msg::Data(d) => {
            let f = inc.as_mut().ok_or("data outside a file transfer")?;
            f.hash.update(&d);
            if let Some((_, _, file)) = &mut f.temp
                && let Err(e) = file.write_all(&d)
            {
                sh.log(&format!("sync: {}: {e}", show(&f.path)));
                drop_temp(sh, f);
                f.temp = None;
            }
        }
        Msg::FileAbort => {
            let f = inc.take().ok_or("abort outside a file transfer")?;
            drop_temp(sh, &f);
        }
        Msg::FileEnd => {
            let f = inc.take().ok_or("end outside a file transfer")?;
            finish_file(sh, f);
        }
        Msg::Symlink {
            map,
            path,
            base,
            target,
        } => {
            let i = map_of(sh, map)?;
            put_link(sh, i, &path, base, &target);
        }
        Msg::Mkdir { map, path } => {
            let i = map_of(sh, map)?;
            mkdir(sh, i, &path);
        }
        Msg::Remove { map, path, base } => {
            let i = map_of(sh, map)?;
            remove(sh, i, &path, base);
        }
        Msg::Ready { map } if guest => {
            let i = map_of(sh, map)?;
            match sh.hooks.ready(i) {
                Ok(()) => {
                    sh.maps[i].ready.store(true, Ordering::SeqCst);
                    let _ = tx.send(Cmd::Scan(i));
                }
                Err(e) => sh.log(&format!("map {}: {e}", sh.maps[i].name)),
            }
        }
        Msg::Flushed if guest => sh.flushed.store(true, Ordering::SeqCst),
        Msg::Flush if !guest => sh.flush_asked.store(true, Ordering::SeqCst),
        other => return Err(format!("unexpected message {other:?}")),
    }
    Ok(())
}

fn start_file(
    sh: &Shared,
    i: usize,
    path: Vec<u8>,
    base: Option<Sig>,
    exec: bool,
    mtime: (i64, u32),
) -> Incoming {
    let m = &sh.maps[i];
    let held = sh.side == Side::Host && m.protect.holds(&path);
    let temp = m.target(held).and_then(|root| {
        let (dir, _) = root.parent(&path, true).map_err(|e| e.to_string())?;
        let (name, file) = root.temp_file(&dir, exec).map_err(|e| e.to_string())?;
        Ok((dir, name, file))
    });
    let temp = match temp {
        Ok(t) => Some(t),
        Err(e) => {
            sh.log(&format!("sync: {}: {}: skipped: {e}", m.name, show(&path)));
            None
        }
    };
    Incoming {
        map: i,
        path,
        base,
        exec,
        mtime,
        held,
        hash: Hash::new(),
        temp,
    }
}

fn drop_temp(sh: &Shared, f: &Incoming) {
    if let Some((dir, name, _)) = &f.temp {
        let m = &sh.maps[f.map];
        if let Ok(root) = m.target(f.held) {
            let _ = root.unlink(dir, name);
        }
    }
}

fn finish_file(sh: &Shared, f: Incoming) {
    let Some((dir, temp, file)) = &f.temp else {
        return;
    };
    let new = Sig::File {
        exec: f.exec,
        size: f.hash.len,
        hash: f.hash.finish(),
    };
    let _ = fsops::set_mtime(file, f.mtime);
    let m = &sh.maps[f.map];
    if f.held {
        hold(sh, m, &f.path, dir, temp);
        return;
    }
    put(sh, m, &f.path, f.base, new, dir, temp, Some(file));
}

fn put_link(sh: &Shared, i: usize, path: &[u8], base: Option<Sig>, target: &[u8]) {
    let m = &sh.maps[i];
    let held = sh.side == Side::Host && m.protect.holds(path);
    let root = match m.target(held) {
        Ok(r) => r,
        Err(e) => return sh.log(&format!("sync: {}: {}: skipped: {e}", m.name, show(path))),
    };
    let made = root
        .parent(path, true)
        .and_then(|(dir, _)| Ok((root.temp_link(&dir, target)?, dir)));
    let (temp, dir) = match made {
        Ok(t) => t,
        Err(e) => return sh.log(&format!("sync: {}: {}: skipped: {e}", m.name, show(path))),
    };
    if held {
        return hold(sh, m, path, &dir, &temp);
    }
    let new = Sig::Link {
        hash: crate::sig::of_bytes(target),
    };
    put(sh, m, path, base, new, &dir, &temp, None);
}

/// Host: keeps a guest change to a protected path aside until accepted.
fn hold(sh: &Shared, m: &MapRt, path: &[u8], dir: &OwnedFd, temp: &[u8]) {
    let Ok(held) = m.held.get() else { return };
    let (_, name) = path::split(path);
    if let Ok(Some(st)) = held.lstat(path)
        && kind(&st) == Some(Kind::Dir)
    {
        let _ = held.remove_tree(path);
    }
    match held.install(dir, temp, name) {
        Ok(()) => sh.log(&format!(
            "sync: {}: {}: held (protected); 'lazaret accept' applies it",
            m.name,
            show(path)
        )),
        Err(e) => {
            let _ = held.unlink(dir, temp);
            sh.log(&format!(
                "sync: {}: {}: could not hold: {e}",
                m.name,
                show(path)
            ));
        }
    }
}

/// What `path` is now, refreshing the index; Err if it can't be read.
fn local_now(m: &MapRt, idx: &mut Index, path: &[u8]) -> Result<Option<Sig>, Errno> {
    let Some(st) = m.root.lstat(path)? else {
        if let Some(e) = idx.get_mut(path) {
            e.local = None;
        }
        return Ok(None);
    };
    if kind(&st).is_none() {
        return Err(Errno::INVAL);
    }
    let key = Key::of(&st);
    let e = idx.entry(path.to_vec()).or_default();
    if let Some((k, s)) = e.local
        && k == key
    {
        return Ok(Some(s));
    }
    let (dir, name) = m.root.parent(path, false)?;
    let sig = m.root.sig_at(&dir, name, &st)?;
    e.local = sig.map(|s| (key, s));
    Ok(sig)
}

/// Records what is at `path` now as both local and synced.
fn settle(m: &MapRt, idx: &mut Index, path: &[u8], sig: Sig) {
    let key = m.root.lstat(path).ok().flatten().map(|st| Key::of(&st));
    let e = idx.entry(path.to_vec()).or_default();
    e.local = key.map(|k| (k, sig));
    e.synced = Some(sig);
}

/// Notes what the peer has at `path` after we kept ours, and asks for a scan to send ours.
fn keep(m: &MapRt, idx: &mut Index, path: &[u8], peer: Option<Sig>) {
    idx.entry(path.to_vec()).or_default().synced = peer;
    m.rescan.store(true, Ordering::SeqCst);
}

/// True if anything at or under `path` has changes the peer has not got.
fn unsent_within(idx: &Index, path: &[u8]) -> bool {
    subtree(idx, path).any(|(_, e)| e.local.map(|l| l.1) != e.synced)
}

fn subtree<'a>(idx: &'a Index, p: &'a [u8]) -> impl Iterator<Item = (&'a Vec<u8>, &'a Entry)> {
    idx.range(p.to_vec()..)
        .take_while(move |(k, _)| k.starts_with(p))
        .filter(move |(k, _)| path::within(k, p))
}

fn forget_subtree(idx: &mut Index, p: &[u8]) {
    let keys: Vec<Vec<u8>> = subtree(idx, p).map(|(k, _)| k.clone()).collect();
    for k in keys {
        idx.remove(&k);
    }
}

/// Removes an entry that is in the way; the guest keeps one with unsent changes aside.
fn clear_way(sh: &Shared, m: &MapRt, idx: &mut Index, path: &[u8]) -> Result<(), String> {
    match sh.side {
        Side::Host => {
            if m.protects_within(path) {
                return Err("holds protected files; kept".into());
            }
            m.root.remove_tree(path).map_err(|e| e.to_string())?;
        }
        Side::Guest => {
            if unsent_within(idx, path) {
                let (dir, name) = m.root.parent(path, false).map_err(|e| e.to_string())?;
                m.root
                    .rename_aside(&dir, name, name, CONFLICT_SUFFIX)
                    .map_err(|e| e.to_string())?;
            } else {
                m.root.remove_tree(path).map_err(|e| e.to_string())?;
            }
        }
    }
    forget_subtree(idx, path);
    Ok(())
}

/// Applies a file or symlink that arrived as `temp` in `dir`.
#[allow(clippy::too_many_arguments)]
fn put(
    sh: &Shared,
    m: &MapRt,
    path: &[u8],
    base: Option<Sig>,
    new: Sig,
    dir: &OwnedFd,
    temp: &[u8],
    file: Option<&File>,
) {
    let (_, name) = path::split(path);
    let mut idx = lock(&m.index);
    let fail = |e: String| {
        let _ = m.root.unlink(dir, temp);
        sh.log(&format!("sync: {}: {}: {e}", m.name, show(path)));
    };
    let cur = match local_now(m, &mut idx, path) {
        Ok(c) => c,
        Err(e) => return fail(e.to_string()),
    };
    if cur == Some(new) {
        let _ = m.root.unlink(dir, temp);
        idx.entry(path.to_vec()).or_default().synced = Some(new);
        return;
    }
    let synced = idx.get(path).and_then(|e| e.synced);
    if cur != base {
        match sh.side {
            Side::Host => {
                // Both changed: the host's version stays, the guest's goes beside it.
                match m.root.rename_aside(dir, temp, name, CONFLICT_SUFFIX) {
                    Ok(to) => sh.log(&format!(
                        "sync: {}: {}: changed on both sides; the guest's version is in {}",
                        m.name,
                        show(path),
                        show(&to)
                    )),
                    Err(e) => return fail(e.to_string()),
                }
                if cur != synced {
                    keep(m, &mut idx, path, Some(new));
                }
                return;
            }
            Side::Guest => {
                if cur.is_some() && cur != synced {
                    if let Err(e) = m.root.rename_aside(dir, name, name, CONFLICT_SUFFIX) {
                        return fail(e.to_string());
                    }
                    forget_subtree(&mut idx, path);
                }
            }
        }
    }
    if let Ok(Some(st)) = m.root.lstat(path) {
        match kind(&st) {
            Some(Kind::Dir) => {
                if let Err(e) = clear_way(sh, m, &mut idx, path) {
                    // Kept: the peer gets it back.
                    keep(m, &mut idx, path, None);
                    return fail(e);
                }
            }
            Some(Kind::File) if sh.side == Side::Host => {
                if let (Some(f), Sig::File { exec, .. }) = (file, new) {
                    let _ = fsops::chmod(f, fsops::host_mode(st.st_mode, exec));
                }
            }
            _ => {}
        }
    }
    if let Err(e) = m.root.install(dir, temp, name) {
        return fail(e.to_string());
    }
    settle(m, &mut idx, path, new);
}

fn mkdir(sh: &Shared, i: usize, path: &[u8]) {
    let m = &sh.maps[i];
    let mut idx = lock(&m.index);
    let log = |e: String| sh.log(&format!("sync: {}: {}: {e}", m.name, show(path)));
    let cur = match local_now(m, &mut idx, path) {
        Ok(c) => c,
        Err(e) => return log(e.to_string()),
    };
    match cur {
        Some(Sig::Dir) => {}
        None => {
            if let Err(e) = m.root.mkdir(path) {
                return log(e.to_string());
            }
        }
        Some(_) => {
            let synced = idx.get(path).and_then(|e| e.synced);
            if sh.side == Side::Host && (cur != synced || m.protect.holds(path)) {
                // Changed here, or protected: keep the host's file; it goes back to the guest.
                keep(m, &mut idx, path, Some(Sig::Dir));
                return;
            }
            let res = m.root.parent(path, false).and_then(|(dir, name)| {
                if cur != synced {
                    m.root
                        .rename_aside(&dir, name, name, CONFLICT_SUFFIX)
                        .map(|_| ())
                } else {
                    m.root.unlink(&dir, name)
                }
            });
            if let Err(e) = res.and_then(|()| m.root.mkdir(path)) {
                return log(e.to_string());
            }
        }
    }
    settle(m, &mut idx, path, Sig::Dir);
}

fn remove(sh: &Shared, i: usize, path: &[u8], base: Option<Sig>) {
    let m = &sh.maps[i];
    let mut idx = lock(&m.index);
    let log = |e: String| sh.log(&format!("sync: {}: {}: {e}", m.name, show(path)));
    let cur = match local_now(m, &mut idx, path) {
        Ok(c) => c,
        Err(e) => return log(e.to_string()),
    };
    let Some(c) = cur else {
        idx.remove(path);
        return;
    };
    let synced = idx.get(path).and_then(|e| e.synced);
    if sh.side == Side::Host && !c.is_dir() && m.protect.holds(path) {
        log("deleted in the guest; kept (protected)".into());
        keep(m, &mut idx, path, None);
        return;
    }
    if cur != base {
        match sh.side {
            Side::Host => {
                // Changed here: keep it, and send it back.
                keep(m, &mut idx, path, None);
                return;
            }
            Side::Guest if cur != synced => {
                let res = m
                    .root
                    .parent(path, false)
                    .and_then(|(dir, name)| m.root.rename_aside(&dir, name, name, CONFLICT_SUFFIX));
                if let Err(e) = res {
                    log(e.to_string());
                }
                forget_subtree(&mut idx, path);
                return;
            }
            Side::Guest => {}
        }
    }
    let res = if c.is_dir() {
        m.root
            .parent(path, false)
            .map_err(|e| e.to_string())
            .and_then(|(dir, name)| {
                match m.root.rmdir(&dir, name) {
                    // Something new inside: keep it, and the peer gets it back.
                    Err(e) if e == Errno::NOTEMPTY => Err(String::new()),
                    r => r.map_err(|e| e.to_string()),
                }
            })
    } else {
        m.root
            .parent(path, false)
            .and_then(|(dir, name)| m.root.unlink(&dir, name))
            .map_err(|e| e.to_string())
    };
    match res {
        Ok(()) => {
            idx.remove(path);
        }
        Err(e) => {
            keep(m, &mut idx, path, None);
            if !e.is_empty() {
                log(e);
            }
        }
    }
}

// ---------------------------------------------------------------- sending

struct Watcher {
    fd: OwnedFd,
    warned: bool,
    wds: HashMap<i32, (usize, Vec<u8>)>,
    buf: Vec<MaybeUninit<u8>>,
}

impl Watcher {
    fn new() -> Result<Watcher, String> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
            .map_err(|e| format!("inotify: {e}"))?;
        Ok(Watcher {
            fd,
            warned: false,
            wds: HashMap::new(),
            buf: vec![MaybeUninit::uninit(); 64 * 1024],
        })
    }

    /// Watches the directory open as `dir`: by its descriptor, never by a path the peer
    /// could swap for a symlink.
    fn add(&mut self, map: usize, dir: &OwnedFd, rel: &[u8]) -> Result<(), Errno> {
        let path = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let flags = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MODIFY
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::ATTRIB
            | WatchFlags::ONLYDIR;
        let wd = inotify::add_watch(&self.fd, path, flags)?;
        self.wds.insert(wd, (map, rel.to_vec()));
        Ok(())
    }

    /// Waits a little for events; marks the directories they happened in.
    fn wait(&mut self, dirty: &mut BTreeSet<(usize, Vec<u8>)>, full: &mut [bool]) -> bool {
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: POLL.as_nanos() as _,
        };
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        if !matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0) {
            return false;
        }
        let mut any = false;
        let mut reader = inotify::Reader::new(&self.fd, &mut self.buf);
        while let Ok(ev) = reader.next() {
            any = true;
            let flags = ev.events();
            if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                full.iter_mut().for_each(|f| *f = true);
                continue;
            }
            if flags.contains(ReadFlags::IGNORED) {
                self.wds.remove(&ev.wd());
                continue;
            }
            if let Some((m, rel)) = self.wds.get(&ev.wd()) {
                dirty.insert((*m, rel.clone()));
            }
        }
        any
    }
}

enum Op {
    Remove(Vec<u8>, Sig),
    Put(Vec<u8>, Sig, Option<Sig>),
}

#[derive(Default)]
struct Sent {
    files: u64,
    bytes: u64,
}

fn send_loop(sh: &Shared, mut w: Box<dyn Write + Send>, rx: &Receiver<Cmd>) {
    if let Err(e) = send_until_stopped(sh, &mut w, rx) {
        if !sh.closed.load(Ordering::SeqCst) {
            sh.log(&format!("sync stopped: {e}"));
        }
        sh.closed.store(true, Ordering::SeqCst);
    }
}

fn send_until_stopped(sh: &Shared, w: &mut dyn Write, rx: &Receiver<Cmd>) -> Result<(), String> {
    let mut watch = Watcher::new()?;
    let n = sh.maps.len();
    let mut dirty = BTreeSet::new();
    let mut full = vec![false; n];
    let mut first_event: Option<Instant> = None;
    let mut last_event = Instant::now();
    let mut last_full = Instant::now();

    if sh.side == Side::Host {
        for i in 0..n {
            let sent = scan_and_send(sh, i, true, &[], &mut watch, w)?;
            send(sh, w, &Msg::Ready { map: sh.maps[i].id })?;
            sh.hooks.copied(i, sent.files, sent.bytes);
        }
    }
    loop {
        let mut now = false;
        loop {
            match rx.try_recv() {
                Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => break,
                Ok(Cmd::Scan(i)) => {
                    full[i] = true;
                    now = true;
                }
                Ok(Cmd::Flush) => {
                    for i in 0..n {
                        if sh.maps[i].ready.load(Ordering::SeqCst) {
                            scan_and_send(sh, i, true, &[], &mut watch, w)?;
                        }
                    }
                    dirty.clear();
                    full.iter_mut().for_each(|f| *f = false);
                    send(sh, w, &Msg::Flush)?;
                }
            }
        }
        for (i, m) in sh.maps.iter().enumerate() {
            if m.rescan.swap(false, Ordering::SeqCst) {
                full[i] = true;
                now = true;
            }
        }
        if sh.flush_asked.swap(false, Ordering::SeqCst) {
            send(sh, w, &Msg::Flushed)?;
            sh.flushed.store(true, Ordering::SeqCst);
        }
        if watch.wait(&mut dirty, &mut full) {
            last_event = Instant::now();
            first_event.get_or_insert(last_event);
        }
        if last_full.elapsed() >= FULL_RESCAN {
            full.iter_mut().for_each(|f| *f = true);
            last_full = Instant::now();
            now = true;
        }
        let due = now
            || first_event.is_some_and(|t| t.elapsed() >= MAX_DELAY)
            || (first_event.is_some() && last_event.elapsed() >= DEBOUNCE);
        if !due {
            continue;
        }
        first_event = None;
        let mut by_map: Vec<Vec<Vec<u8>>> = vec![Vec::new(); n];
        for (i, rel) in std::mem::take(&mut dirty) {
            by_map[i].push(rel);
        }
        for i in 0..n {
            if !sh.maps[i].ready.load(Ordering::SeqCst) || (!full[i] && by_map[i].is_empty()) {
                continue;
            }
            scan_and_send(sh, i, full[i], &by_map[i], &mut watch, w)?;
            full[i] = false;
        }
    }
}

fn send(sh: &Shared, w: &mut dyn Write, m: &Msg) -> Result<(), String> {
    msg::write(&mut &mut *w, m)?;
    sh.touch();
    Ok(())
}

/// Scans a map (all of it, or the given directories) and sends what changed.
fn scan_and_send(
    sh: &Shared,
    i: usize,
    full: bool,
    dirs: &[Vec<u8>],
    watch: &mut Watcher,
    w: &mut dyn Write,
) -> Result<Sent, String> {
    let m = &sh.maps[i];
    let ops = {
        let mut idx = lock(&m.index);
        if full {
            scan(sh, i, &mut idx, b"", true, watch);
        } else {
            for d in dirs {
                scan(sh, i, &mut idx, d, false, watch);
            }
        }
        pending(&mut idx)
    };
    let mut sent = Sent::default();
    for op in ops {
        send_op(sh, i, op, w, &mut sent)?;
    }
    Ok(sent)
}

fn scan(sh: &Shared, i: usize, idx: &mut Index, dir: &[u8], recursive: bool, watch: &mut Watcher) {
    let m = &sh.maps[i];
    let Ok(fd) = m.root.dir(dir) else { return };
    if let Err(e) = watch.add(i, &fd, dir)
        && !watch.warned
    {
        watch.warned = true;
        sh.log(&format!(
            "sync: {}: can't watch for changes ({e}); changes are found by the rescan every {}s",
            m.name,
            FULL_RESCAN.as_secs()
        ));
    }
    let names = match m.root.list(&fd) {
        Ok(n) => n,
        Err(e) => return sh.log(&format!("sync: {}: {}: {e}", m.name, show(dir))),
    };
    let mut present = HashSet::new();
    let mut subdirs = Vec::new();
    for name in names {
        if path::is_temp(&name) || !path::valid_name(&name) {
            continue;
        }
        let p = path::join(dir, &name);
        if p.len() > path::MAX_PATH {
            continue;
        }
        let Ok(st) = statat(&fd, name.as_slice(), AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        let Some(k) = kind(&st) else { continue };
        let key = Key::of(&st);
        let e = idx.entry(p.clone()).or_default();
        let was_dir = matches!(e.local, Some((_, Sig::Dir)));
        if e.local.map(|l| l.0) != Some(key) {
            match m.root.sig_at(&fd, &name, &st) {
                Ok(Some(s)) => e.local = Some((key, s)),
                Ok(None) => continue,
                // Busy or vanished: the next scan tries again.
                Err(_) => {}
            }
        }
        present.insert(name);
        if k == Kind::Dir && (recursive || !was_dir) {
            subdirs.push(p);
        }
    }
    let gone: Vec<Vec<u8>> = children(idx, dir)
        .filter(|(name, e)| e.local.is_some() && !present.contains(*name))
        .map(|(name, _)| path::join(dir, name))
        .collect();
    for g in gone {
        let keys: Vec<Vec<u8>> = subtree(idx, &g).map(|(k, _)| k.clone()).collect();
        for k in keys {
            if let Some(e) = idx.get_mut(&k) {
                e.local = None;
            }
        }
    }
    drop(fd);
    for s in subdirs {
        scan(sh, i, idx, &s, recursive, watch);
    }
}

/// The direct children of `dir` in the index, by name.
fn children<'a>(idx: &'a Index, dir: &'a [u8]) -> impl Iterator<Item = (&'a [u8], &'a Entry)> {
    let start = if dir.is_empty() {
        Vec::new()
    } else {
        path::join(dir, b"")
    };
    let skip = start.len();
    idx.range(start.clone()..)
        .take_while(move |(k, _)| k.starts_with(&start))
        .map(move |(k, e)| (&k[skip..], e))
        .filter(|(name, _)| !name.is_empty() && !name.contains(&b'/'))
}

/// What to send: removals deepest first, then new and changed entries parents first.
/// Marks them as synced (corrected after sending if the content changed meanwhile).
fn pending(idx: &mut Index) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut forget = Vec::new();
    for (p, e) in idx.iter().rev() {
        if e.local.is_none() {
            if let Some(s) = e.synced {
                ops.push(Op::Remove(p.clone(), s));
            }
            forget.push(p.clone());
        }
    }
    for p in forget {
        idx.remove(&p);
    }
    for (p, e) in idx.iter_mut() {
        if let Some((_, s)) = e.local
            && Some(s) != e.synced
        {
            ops.push(Op::Put(p.clone(), s, e.synced));
            e.synced = Some(s);
        }
    }
    ops
}

/// After sending, the peer has `actual`, which may differ from what the scan saw.
fn correct(m: &MapRt, path: &[u8], planned: Sig, actual: Option<Sig>, base: Option<Sig>) {
    let mut idx = lock(&m.index);
    if let Some(e) = idx.get_mut(path)
        && e.synced == Some(planned)
    {
        e.synced = actual.or(base);
    }
}

fn send_op(
    sh: &Shared,
    i: usize,
    op: Op,
    w: &mut dyn Write,
    sent: &mut Sent,
) -> Result<(), String> {
    let m = &sh.maps[i];
    let map = m.id;
    match op {
        Op::Remove(path, base) => send(
            sh,
            w,
            &Msg::Remove {
                map,
                path,
                base: Some(base),
            },
        ),
        Op::Put(path, Sig::Dir, _) => send(sh, w, &Msg::Mkdir { map, path }),
        Op::Put(path, planned @ Sig::Link { .. }, base) => {
            let Ok(target) = m.root.readlink(&path) else {
                correct(m, &path, planned, None, base);
                return Ok(());
            };
            let actual = Sig::Link {
                hash: crate::sig::of_bytes(&target),
            };
            if actual != planned {
                correct(m, &path, planned, Some(actual), base);
            }
            sent.files += 1;
            send(
                sh,
                w,
                &Msg::Symlink {
                    map,
                    path,
                    base,
                    target,
                },
            )
        }
        Op::Put(path, planned @ Sig::File { .. }, base) => {
            let opened = m
                .root
                .parent(&path, false)
                .and_then(|(dir, name)| m.root.open_file(&dir, name));
            let Ok((mut f, st)) = opened else {
                correct(m, &path, planned, None, base);
                return Ok(());
            };
            let exec = fsops::exec(&st);
            let mtime = (st.st_mtime, st.st_mtime_nsec as u32);
            send(
                sh,
                w,
                &Msg::FileStart {
                    map,
                    path: path.clone(),
                    base,
                    exec,
                    mtime,
                },
            )?;
            let mut hash = Hash::new();
            let mut buf = vec![0u8; CHUNK];
            loop {
                match fsops::read_some(&mut f, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        hash.update(&buf[..n]);
                        send(sh, w, &Msg::Data(buf[..n].to_vec()))?;
                    }
                    Err(e) => {
                        sh.log(&format!("sync: {}: {}: {e}", m.name, show(&path)));
                        correct(m, &path, planned, None, base);
                        return send(sh, w, &Msg::FileAbort);
                    }
                }
            }
            send(sh, w, &Msg::FileEnd)?;
            let actual = Sig::File {
                exec,
                size: hash.len,
                hash: hash.finish(),
            };
            if actual != planned {
                correct(m, &path, planned, Some(actual), base);
            }
            sent.files += 1;
            sent.bytes += hash.len;
            Ok(())
        }
    }
}
