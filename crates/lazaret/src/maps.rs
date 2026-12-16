//! Folder maps: which ones a run syncs, the checks that keep them safe, the lock that keeps
//! a host folder to one running machine, and held changes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lazaret_sync::fsops::{Kind, Root, kind};
use lazaret_sync::path::{self as spath, Protect};
use rustix::fs::{FlockOperation, flock};

use crate::config::{Config, MapConfig, default_protect};
use crate::machine::{self, Machine, fnv1a};
use crate::paths;

pub const GUEST_HOME: &str = "/home/user";

/// A map as one run uses it.
pub struct Active {
    pub name: String,
    /// Canonical: symlinks resolved once, at start.
    pub host: PathBuf,
    /// Absolute, under /home/user.
    pub guest: String,
    pub protect: Protect,
}

/// Is this --map a folder (HOST:GUEST) rather than a map name from machine.toml?
fn is_folder(item: &str) -> bool {
    item.contains('/') || item.starts_with(['~', '.'])
}

/// The maps for this run: those named, or else those marked start = true. HOST:GUEST
/// folders are added to `config` as maps named adhoc1, adhoc2...; their names come second.
pub fn select(
    m: &Machine,
    config: &mut Config,
    chosen: &[String],
    none: bool,
) -> Result<(Vec<String>, Vec<String>), String> {
    if none {
        return Ok((Vec::new(), Vec::new()));
    }
    if chosen.is_empty() {
        let names = config
            .maps
            .iter()
            .filter(|(_, c)| c.start)
            .map(|(n, _)| n.clone())
            .collect();
        return Ok((names, Vec::new()));
    }
    let mut out: Vec<String> = Vec::new();
    let mut adhoc: Vec<String> = Vec::new();
    for item in chosen {
        if is_folder(item) {
            let (host, guest) = folder_map(item)?;
            let name = (1..)
                .map(|n| format!("adhoc{n}"))
                .find(|n| !config.maps.contains_key(n) && !held_name_used(m, n))
                .unwrap_or_default();
            config.maps.insert(
                name.clone(),
                MapConfig {
                    host,
                    guest,
                    start: false,
                    protect: default_protect(),
                    protect_add: Vec::new(),
                    protect_remove: Vec::new(),
                },
            );
            adhoc.push(name.clone());
            out.push(name);
            continue;
        }
        if !config.maps.contains_key(item) {
            return Err(format!(
                "there is no map {item:?} in machine.toml (a folder is written HOST:GUEST, \
                 like ~/code/x:~/x)"
            ));
        }
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    Ok((out, adhoc))
}

/// HOST:GUEST from --map, both always given, even when the same ("~/vm:~/vm").
fn folder_map(item: &str) -> Result<(String, String), String> {
    let (host, guest) = item.split_once(':').ok_or_else(|| {
        format!("--map {item}: write the folder as HOST:GUEST, like ~/code/x:~/x")
    })?;
    if guest.contains(':') {
        return Err(format!(
            "--map {item}: paths with ':' are not supported in HOST:GUEST"
        ));
    }
    if host.is_empty() || guest.is_empty() {
        return Err(format!(
            "--map {item}: both sides are needed, like ~/code/x:~/x"
        ));
    }
    // The shell turns a ~ after ':' into the host's home in some setups.
    if let Ok(home) = paths::home()
        && Path::new(guest).starts_with(&home)
        && !guest.starts_with(GUEST_HOME)
    {
        return Err(format!(
            "--map {item}: the guest side {guest} is a host path (the shell expanded ~); \
             quote it, like '~/x', or write it without ~, like x"
        ));
    }
    let host = match host {
        h if h.starts_with(['/', '~']) => h.to_string(),
        h => std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(h)
            .display()
            .to_string(),
    };
    Ok((host, guest.to_string()))
}

/// Does a map name still have held changes, or a remembered folder, from an earlier run?
fn held_name_used(m: &Machine, name: &str) -> bool {
    m.held_dir().join(name).exists() || adhoc_file(m, name).exists()
}

/// Where an ad-hoc map's host folder is remembered, next to its held changes. Map names
/// have no '.', so this never looks like a map.
fn adhoc_file(m: &Machine, name: &str) -> PathBuf {
    m.held_dir().join(format!("{name}.host"))
}

/// Remembers an ad-hoc map's folder, so its held changes can be accepted after the run.
pub fn remember_adhoc(m: &Machine, a: &Active) -> Result<(), String> {
    paths::private_dir(&m.held_dir())?;
    fs::write(adhoc_file(m, &a.name), format!("{}\n", a.host.display()))
        .map_err(|e| format!("{}: {e}", m.held_dir().display()))
}

/// The host folder of an ad-hoc map from an earlier run.
pub fn adhoc_host(m: &Machine, name: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(adhoc_file(m, name)).ok()?;
    Some(PathBuf::from(text.trim_end_matches('\n')))
}

/// After a run: forgets ad-hoc folders that have no held changes.
pub fn forget_adhoc(m: &Machine, names: &[String]) {
    for name in names {
        if !m.held_dir().join(name).exists() {
            let _ = fs::remove_file(adhoc_file(m, name));
        }
    }
    let _ = fs::remove_dir(m.held_dir());
}

/// The guest path, absolute: "~/x", "x" and "/home/user/x" all mean /home/user/x.
pub fn guest_path(p: &str) -> Result<String, String> {
    let rest = if p == "~" || p == GUEST_HOME {
        ""
    } else if let Some(r) = p.strip_prefix("~/") {
        r
    } else if let Some(r) = p.strip_prefix(&format!("{GUEST_HOME}/")) {
        r
    } else if p.starts_with('/') {
        return Err(format!("guest path {p:?} must be under ~ ({GUEST_HOME})"));
    } else {
        p
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err("a guest path can't be ~ itself".into());
    }
    if !spath::valid(rest.as_bytes()) {
        return Err(format!(
            "guest path {p:?}: use plain names, no '.', '..' or '//'"
        ));
    }
    Ok(format!("{GUEST_HOME}/{rest}"))
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn canonical(p: &Path) -> Option<PathBuf> {
    fs::canonicalize(p).ok()
}

/// Resolves and checks the named maps of `m`.
pub fn resolve(m: &Machine, config: &Config, names: &[String]) -> Result<Vec<Active>, String> {
    let home = paths::home()?;
    let mut keep_out = vec![("this machine", m.dir.clone())];
    // Another machine's folder holds its firewall.toml: no guest may write it.
    for dir in machine::remembered().unwrap_or_default() {
        if dir != m.dir && dir.join("machine.toml").is_file() {
            keep_out.push(("another machine", dir));
        }
    }
    for (what, dir) in [
        ("Lazaret's cache", paths::cache_dir()),
        ("Lazaret's data", paths::data_dir()),
        ("Lazaret's settings", paths::config_dir()),
    ] {
        if let Ok(d) = dir {
            keep_out.push((what, d));
        }
    }
    let keep_out: Vec<(&str, PathBuf)> = keep_out
        .into_iter()
        .map(|(w, d)| (w, canonical(&d).unwrap_or(d)))
        .collect();
    let home = canonical(&home).unwrap_or(home);

    let mut out: Vec<Active> = Vec::new();
    for name in names {
        let c = &config.maps[name];
        let what = format!("map {name}");
        if !machine::valid_name(name) {
            return Err(format!(
                "{what}: names are 1 to {} of A-Z a-z 0-9 _ -",
                machine::MAX_NAME
            ));
        }
        if !(c.host.starts_with('/') || c.host == "~" || c.host.starts_with("~/")) {
            return Err(format!(
                "{what}: host path {:?} must start with / or ~/",
                c.host
            ));
        }
        let given = paths::expand_tilde(&c.host)?;
        let host = fs::canonicalize(&given)
            .map_err(|e| format!("{what}: host folder {}: {e}", given.display()))?;
        if !host.is_dir() {
            return Err(format!("{what}: {} is not a folder", host.display()));
        }
        if home.starts_with(&host) {
            return Err(format!(
                "{what}: {} would share your whole home directory; map a project folder",
                host.display()
            ));
        }
        for (who, dir) in &keep_out {
            if overlap(&host, dir) {
                return Err(format!(
                    "{what}: {} overlaps {who} ({})",
                    paths::tilde(&host),
                    paths::tilde(dir)
                ));
            }
        }
        let guest = guest_path(&c.guest).map_err(|e| format!("{what}: {e}"))?;
        let protect = Protect::new(&c.protected()).map_err(|e| format!("{what}: {e}"))?;
        for o in &out {
            if overlap(&host, &o.host) {
                return Err(format!("maps {} and {name} overlap on the host", o.name));
            }
            if overlap(Path::new(&guest), Path::new(&o.guest)) {
                return Err(format!("maps {} and {name} overlap in the guest", o.name));
            }
        }
        if host.to_string_lossy().contains(['\n', '\t']) {
            return Err(format!(
                "{what}: host paths with tabs or newlines are not supported"
            ));
        }
        out.push(Active {
            name: name.clone(),
            host,
            guest,
            protect,
        });
    }
    Ok(out)
}

/// Locks that keep each host folder to one running machine; released when dropped.
pub struct Locks(Vec<(PathBuf, File)>);

impl Drop for Locks {
    fn drop(&mut self) {
        let _guard = guard(true);
        for (path, _) in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn locks_dir() -> Result<PathBuf, String> {
    let dir = paths::runtime_dir()?.join("maps");
    paths::private_dir(&dir)?;
    Ok(dir)
}

fn lock_file(host: &Path) -> Result<PathBuf, String> {
    Ok(locks_dir()?.join(format!("{:016x}.lock", fnv1a(host))))
}

/// Serializes checking, taking and removing folder locks across lazaret processes.
fn guard(exclusive: bool) -> Result<File, String> {
    let path = locks_dir()?.join("guard");
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let op = if exclusive {
        FlockOperation::LockExclusive
    } else {
        FlockOperation::LockShared
    };
    flock(f.as_fd(), op).map_err(|e| format!("lock {}: {e}", path.display()))?;
    Ok(f)
}

/// Is a running 'lazaret start' syncing this host folder (as written in machine.toml)?
pub fn syncing(host: &str) -> bool {
    let Some(canon) = paths::expand_tilde(host).ok().and_then(|p| canonical(&p)) else {
        return false;
    };
    let Ok(_guard) = guard(false) else {
        return false;
    };
    let Ok(f) = lock_file(&canon).and_then(|p| File::open(p).map_err(|e| e.to_string())) else {
        return false;
    };
    flock(f.as_fd(), FlockOperation::NonBlockingLockShared).is_err()
}

pub fn lock(m: &Machine, maps: &[Active]) -> Result<Locks, String> {
    let dir = locks_dir()?;
    let _guard = guard(true)?;
    // Folders other running machines sync, from their lock files.
    if let Ok(entries) = fs::read_dir(&dir) {
        for e in entries.flatten() {
            if e.path().extension().is_none_or(|x| x != "lock") {
                continue;
            }
            let Ok(f) = File::open(e.path()) else {
                continue;
            };
            if flock(f.as_fd(), FlockOperation::NonBlockingLockShared).is_ok() {
                continue; // not held: left over
            }
            let text = fs::read_to_string(e.path()).unwrap_or_default();
            let Some((owner, folder)) = text.trim_end().rsplit_once('\t') else {
                continue;
            };
            for a in maps {
                if overlap(&a.host, Path::new(folder)) {
                    return Err(format!(
                        "{} is already synced by running machine {owner}",
                        paths::tilde(Path::new(folder))
                    ));
                }
            }
        }
    }
    let mut held = Vec::new();
    for a in maps {
        let path = lock_file(&a.host)?;
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if flock(f.as_fd(), FlockOperation::NonBlockingLockExclusive).is_err() {
            return Err(format!(
                "{} is already synced by another running machine",
                paths::tilde(&a.host)
            ));
        }
        f.set_len(0)
            .and_then(|()| writeln!(f, "{}\t{}", m.display(), a.host.display()))
            .map_err(|e| e.to_string())?;
        held.push((path, f));
    }
    Ok(Locks(held))
}

/// UTC time as 2026-12-12T101500Z, for unsynced disk names.
pub fn stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Lines showing maps: name, host <-> guest, and a note.
pub fn show(rows: &[(String, String, String, String)]) -> Vec<String> {
    let w0 = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
    let w1 = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    let w2 = rows.iter().map(|r| r.2.len()).max().unwrap_or(0);
    rows.iter()
        .map(|(n, h, g, note)| {
            let line = format!("{n:<w0$}  {h:<w1$} <-> {g:<w2$}  {note}");
            line.trim_end().to_string()
        })
        .collect()
}

pub fn guest_display(guest: &str) -> String {
    match guest.strip_prefix(GUEST_HOME) {
        Some(rest) => format!("~{rest}"),
        None => guest.to_string(),
    }
}

// ---------------------------------------------------------------- held changes

pub struct Held {
    pub map: String,
    pub path: Vec<u8>,
    pub kind: Kind,
    pub size: u64,
}

/// Held changes of a machine, by map and path.
pub fn held(m: &Machine) -> Vec<Held> {
    let mut out = Vec::new();
    let Ok(maps) = fs::read_dir(m.held_dir()) else {
        return out;
    };
    let mut names: Vec<String> = maps
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.contains('.'))
        .collect();
    names.sort();
    for map in names {
        if let Ok(root) = Root::open(&m.held_dir().join(&map), None) {
            walk(&root, b"", &map, &mut out);
        }
    }
    out
}

fn walk(root: &Root, dir: &[u8], map: &str, out: &mut Vec<Held>) {
    let Ok(fd) = root.dir(dir) else { return };
    let Ok(mut names) = root.list(&fd) else {
        return;
    };
    names.sort();
    for n in names {
        let p = spath::join(dir, &n);
        let Ok(Some(st)) = root.lstat(&p) else {
            continue;
        };
        match kind(&st) {
            Some(Kind::Dir) => walk(root, &p, map, out),
            Some(k) if !spath::is_temp(&n) => out.push(Held {
                map: map.to_string(),
                path: p,
                kind: k,
                size: st.st_size as u64,
            }),
            _ => {}
        }
    }
}

/// Does `item` (map, or map:path) select this held change?
pub fn matches(item: &str, h: &Held) -> bool {
    match item.split_once(':') {
        None => item == h.map,
        Some((map, p)) => map == h.map && spath::within(&h.path, p.trim_matches('/').as_bytes()),
    }
}

/// Writes a held change into the map's host folder, then forgets it.
pub fn accept(m: &Machine, h: &Held, host: &Path) -> Result<(), String> {
    let held = Root::open(&m.held_dir().join(&h.map), None).map_err(|e| e.to_string())?;
    let dest = Root::open(host, None).map_err(|e| format!("{}: {e}", host.display()))?;
    let err = |e: rustix::io::Errno| e.to_string();
    let (ddir, name) = dest.parent(&h.path, true).map_err(err)?;
    if let Ok(Some(st)) = dest.lstat(&h.path)
        && kind(&st) == Some(Kind::Dir)
    {
        return Err("a folder is in the way on the host".into());
    }
    let temp = match h.kind {
        Kind::Link => {
            let target = held.readlink(&h.path).map_err(err)?;
            dest.temp_link(&ddir, &target).map_err(err)?
        }
        _ => {
            let (sdir, sname) = held.parent(&h.path, false).map_err(err)?;
            let (mut src, st) = held.open_file(&sdir, sname).map_err(err)?;
            let (temp, mut dst) = dest
                .temp_file(&ddir, st.st_mode & 0o100 != 0)
                .map_err(err)?;
            if let Err(e) = io::copy(&mut src, &mut dst) {
                let _ = dest.unlink(&ddir, &temp);
                return Err(e.to_string());
            }
            temp
        }
    };
    if let Err(e) = dest.install(&ddir, &temp, name) {
        let _ = dest.unlink(&ddir, &temp);
        return Err(e.to_string());
    }
    forget(m, h)
}

/// Removes a held change, and folders it leaves empty.
pub fn forget(m: &Machine, h: &Held) -> Result<(), String> {
    let root = Root::open(&m.held_dir().join(&h.map), None).map_err(|e| e.to_string())?;
    let (dir, name) = root.parent(&h.path, false).map_err(|e| e.to_string())?;
    root.unlink(&dir, name).map_err(|e| e.to_string())?;
    let mut p = spath::split(&h.path).0.to_vec();
    while !p.is_empty() {
        let Ok((dir, name)) = root.parent(&p, false) else {
            break;
        };
        if root.rmdir(&dir, name).is_err() {
            break;
        }
        p = spath::split(&p).0.to_vec();
    }
    if fs::remove_dir(m.held_dir().join(&h.map)).is_ok() {
        let _ = fs::remove_file(adhoc_file(m, &h.map));
    }
    let _ = fs::remove_dir(m.held_dir());
    Ok(())
}

pub fn describe(h: &Held) -> String {
    let what = match h.kind {
        Kind::Link => "symlink".to_string(),
        _ => format!("{} bytes", h.size),
    };
    format!("{}:{}  ({what})", h.map, spath::show(&h.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_paths() {
        assert_eq!(guest_path("~/p").unwrap(), "/home/user/p");
        assert_eq!(guest_path("p/q/").unwrap(), "/home/user/p/q");
        assert_eq!(guest_path("/home/user/p").unwrap(), "/home/user/p");
        for bad in [
            "~",
            "/home/user",
            "/etc/x",
            "~/../x",
            "~/a//b",
            "/home/userx",
            "~/./a",
            "",
        ] {
            assert!(guest_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stamps() {
        let s = stamp();
        assert_eq!(s.len(), 18, "{s}");
        assert!(s.starts_with("20") && s.ends_with('Z'));
    }

    #[test]
    fn items() {
        let h = Held {
            map: "p".into(),
            path: b".git/hooks/x".to_vec(),
            kind: Kind::File,
            size: 1,
        };
        assert!(matches("p", &h) && matches("p:.git", &h) && matches("p:.git/hooks/x", &h));
        assert!(!matches("q", &h) && !matches("p:.gi", &h));
    }
}
