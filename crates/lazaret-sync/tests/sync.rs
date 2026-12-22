//! Host and guest engines over a socket pair, and a hostile guest sending raw messages.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lazaret_sync::engine::{self, Hooks, MapSpec, Side};
use lazaret_sync::fsops::Root;
use lazaret_sync::msg::{self, Msg};
use lazaret_sync::path::Protect;
use lazaret_sync::sig::{self, Sig};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Hooks for Log {
    fn log(&self, line: &str) {
        self.0.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, map: usize) -> Result<(), String> {
        self.log(&format!("map {map} ready"));
        Ok(())
    }
}

impl Log {
    fn has(&self, part: &str) -> bool {
        self.0.lock().unwrap().iter().any(|l| l.contains(part))
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lazaret-sync-it-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn host_spec(base: &Path, protect: &[&str]) -> MapSpec {
    MapSpec {
        id: 0,
        name: "m".into(),
        root: Root::open(&base.join("host"), None).unwrap(),
        protect: Protect::new(&protect.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
        held: Some(base.join("held")),
    }
}

#[test]
fn two_way() {
    let base = dir("two-way");
    let (h, g) = (base.join("host"), base.join("guest"));
    fs::create_dir_all(h.join("src")).unwrap();
    fs::create_dir_all(&g).unwrap();
    fs::write(h.join("src/a.txt"), "hello").unwrap();
    fs::write(h.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(h.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("src/a.txt", h.join("link")).unwrap();
    fs::write(h.join("big"), vec![7u8; 300_000]).unwrap();
    fs::write(h.join(".lazaret-tmp.half"), "our own temp file").unwrap();

    let (hs, gs) = UnixStream::pair().unwrap();
    let (hlog, glog) = (Log::default(), Log::default());
    let host = engine::start(
        Side::Host,
        vec![host_spec(&base, &[".git/config", ".git/hooks"])],
        Box::new(hlog.clone()),
        Box::new(hs.try_clone().unwrap()),
        Box::new(hs),
    );
    let guest = engine::start(
        Side::Guest,
        vec![MapSpec {
            id: 0,
            name: "m".into(),
            root: Root::open(&g, None).unwrap(),
            protect: Protect::default(),
            held: None,
        }],
        Box::new(glog.clone()),
        Box::new(gs.try_clone().unwrap()),
        Box::new(gs),
    );

    // First copy.
    wait_for("first copy", || {
        fs::read(g.join("big")).is_ok_and(|b| b.len() == 300_000)
    });
    assert_eq!(fs::read_to_string(g.join("src/a.txt")).unwrap(), "hello");
    wait_for("ready", || glog.has("map 0 ready"));
    assert!(!g.join(".lazaret-tmp.half").exists());
    assert_eq!(
        fs::read_link(g.join("link")).unwrap(),
        Path::new("src/a.txt")
    );
    assert_ne!(
        fs::metadata(g.join("run.sh")).unwrap().permissions().mode() & 0o100,
        0
    );
    assert_eq!(
        fs::metadata(g.join("big")).unwrap().modified().unwrap(),
        fs::metadata(h.join("big")).unwrap().modified().unwrap()
    );

    // Guest to host, host to guest.
    fs::write(g.join("src/a.txt"), "from guest").unwrap();
    fs::create_dir_all(g.join("new/deep")).unwrap();
    fs::write(g.join("new/deep/f"), "x").unwrap();
    wait_for("guest edit", || {
        fs::read_to_string(h.join("src/a.txt")).is_ok_and(|s| s == "from guest")
    });
    wait_for("guest tree", || h.join("new/deep/f").exists());
    fs::write(h.join("src/b.txt"), "from host").unwrap();
    wait_for("host file", || {
        fs::read_to_string(g.join("src/b.txt")).is_ok_and(|s| s == "from host")
    });

    // Deletes and renames on the host reach the guest.
    fs::create_dir_all(h.join("tree/sub")).unwrap();
    fs::write(h.join("tree/sub/f"), "t").unwrap();
    wait_for("host tree", || g.join("tree/sub/f").exists());
    fs::remove_dir_all(h.join("tree")).unwrap();
    wait_for("host tree delete", || !g.join("tree").exists());
    fs::rename(h.join("src"), h.join("source")).unwrap();
    wait_for("host rename", || {
        g.join("source/b.txt").exists() && !g.join("src").exists()
    });
    fs::write(h.join("src2.txt"), "x").unwrap();
    fs::remove_file(h.join("src2.txt")).unwrap();
    fs::rename(h.join("source"), h.join("src")).unwrap();
    wait_for("host rename back", || {
        g.join("src/b.txt").exists() && !g.join("source").exists()
    });

    // Deletes in the guest delete on the host.
    fs::remove_file(g.join("run.sh")).unwrap();
    wait_for("delete", || !h.join("run.sh").exists());
    fs::remove_dir_all(g.join("new")).unwrap();
    wait_for("tree delete", || !h.join("new").exists());

    // Protected paths are held, not written.
    fs::create_dir_all(g.join(".git/hooks")).unwrap();
    fs::write(g.join(".git/hooks/pre-commit"), "evil").unwrap();
    fs::write(g.join(".git/config"), "[core]\nfsmonitor = evil\n").unwrap();
    wait_for("held", || {
        base.join("held/.git/config").exists() && base.join("held/.git/hooks/pre-commit").exists()
    });
    assert!(h.join(".git").is_dir(), "directories are fine");
    assert!(!h.join(".git/hooks/pre-commit").exists());
    assert!(!h.join(".git/config").exists());
    assert!(hlog.has("held"));

    // A guest symlink is synced as a symlink; nothing is written through it.
    let outside = base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, g.join("escape")).unwrap();
    wait_for("symlink", || fs::symlink_metadata(h.join("escape")).is_ok());
    assert!(
        fs::symlink_metadata(h.join("escape"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Flush: everything sent and confirmed.
    fs::write(g.join("last"), "bye").unwrap();
    assert!(guest.flush(Duration::from_secs(5)));
    assert_eq!(fs::read_to_string(h.join("last")).unwrap(), "bye");
    wait_for("host flushed", || host.flushed());

    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    for (log, who) in [(&hlog, "host"), (&glog, "guest")] {
        let lines = log.0.lock().unwrap();
        assert!(
            !lines.iter().any(|l| l.contains("stopped")),
            "{who}: {lines:?}"
        );
    }
    guest.stop();
    host.stop();
    let _ = fs::remove_dir_all(&base);
}

/// A fake guest: writes raw messages to the host engine.
struct Fake {
    w: UnixStream,
    base: PathBuf,
    log: Log,
    flushed: Arc<std::sync::atomic::AtomicUsize>,
    _host: engine::Sync,
}

fn fake(name: &str, protect: &[&str]) -> Fake {
    fake_with(name, protect, |_| {})
}

/// A fake guest for a host folder that `setup` fills before the first copy.
fn fake_with(name: &str, protect: &[&str], setup: impl FnOnce(&Path)) -> Fake {
    let base = dir(name);
    fs::create_dir_all(base.join("host")).unwrap();
    setup(&base.join("host"));
    let (hs, gs) = UnixStream::pair().unwrap();
    let log = Log::default();
    let host = engine::start(
        Side::Host,
        vec![host_spec(&base, protect)],
        Box::new(log.clone()),
        Box::new(hs.try_clone().unwrap()),
        Box::new(hs),
    );
    // Drain what the host sends.
    let mut r = gs.try_clone().unwrap();
    let flushed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&flushed);
    thread::spawn(move || {
        while let Ok(Some(m)) = msg::read(&mut r) {
            if m == Msg::Flushed {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });
    Fake {
        w: gs,
        base,
        log,
        flushed,
        _host: host,
    }
}

impl Fake {
    fn send(&mut self, m: Msg) {
        msg::write(&mut self.w, &m).unwrap();
    }
    fn file(&mut self, path: &[u8], base: Option<Sig>, data: &[u8]) {
        self.send(Msg::FileStart {
            map: 0,
            path: path.to_vec(),
            base,
            exec: false,
            mtime: (0, 0),
        });
        self.send(Msg::Data(data.to_vec()));
        self.send(Msg::FileEnd);
    }
    /// Flushed is answered after everything before it was applied.
    fn sync(&mut self) {
        use std::sync::atomic::Ordering;
        let before = self.flushed.load(Ordering::SeqCst);
        self.send(Msg::Flush);
        wait_for("Flushed", || self.flushed.load(Ordering::SeqCst) > before);
    }
    fn host(&self) -> PathBuf {
        self.base.join("host")
    }
}

#[test]
fn hostile_guest_stays_inside() {
    let mut f = fake("hostile", &[]);
    let outside = f.base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    // A symlink to outside, then files through it.
    f.send(Msg::Symlink {
        map: 0,
        path: b"l".to_vec(),
        base: None,
        target: outside.as_os_str().as_encoded_bytes().to_vec(),
    });
    f.file(b"l/x", None, b"pwned");
    f.send(Msg::Mkdir {
        map: 0,
        path: b"l/d".to_vec(),
    });
    f.send(Msg::Symlink {
        map: 0,
        path: b"l/s".to_vec(),
        base: None,
        target: b"/etc".to_vec(),
    });
    // A delete through the symlink leaves the file outside alone.
    fs::write(outside.join("keep"), "mine").unwrap();
    f.send(Msg::Remove {
        map: 0,
        path: b"l/keep".to_vec(),
        base: Some(Sig::File {
            exec: false,
            size: 4,
            hash: sig::of_bytes(b"mine"),
        }),
    });
    f.sync();
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "mine");
    assert!(
        fs::symlink_metadata(f.host().join("l"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let _ = fs::remove_dir_all(&f.base);
}

#[test]
fn hostile_paths_end_the_connection() {
    let mut f = fake("paths", &[]);
    // Encoded by hand: msg::write would refuse nothing, but read() checks every path.
    let mut p = vec![0, 0];
    p.extend_from_slice(&5u16.to_be_bytes());
    p.extend_from_slice(b"../xx");
    lazaret_proto::write_raw(&mut f.w, 3, &p).unwrap();
    wait_for("refusal", || f.log.has("invalid path"));
    assert!(!f.base.join("xx").exists());
    let _ = fs::remove_dir_all(&f.base);
}

#[test]
fn conflicts_keep_both() {
    let mut f = fake("conflict", &[]);
    fs::write(f.host().join("a"), "host").unwrap();
    // The guest changed it from a version the host no longer has.
    let old = Sig::File {
        exec: false,
        size: 3,
        hash: sig::of_bytes(b"old"),
    };
    f.file(b"a", Some(old), b"guest");
    f.sync();
    assert_eq!(fs::read_to_string(f.host().join("a")).unwrap(), "host");
    assert_eq!(
        fs::read_to_string(f.host().join("a.lazaret-conflict")).unwrap(),
        "guest"
    );
    // A delete of something the host changed keeps it.
    f.send(Msg::Remove {
        map: 0,
        path: b"a".to_vec(),
        base: Some(old),
    });
    f.sync();
    assert!(f.host().join("a").exists());
    assert!(f.log.has("changed on both sides"));
    let _ = fs::remove_dir_all(&f.base);
}

#[test]
fn protected_tricks_are_held() {
    let mut f = fake("protect", &[".git/config", ".git/hooks"]);
    fs::create_dir_all(f.host().join(".git")).unwrap();
    fs::write(f.host().join(".git/config"), "safe").unwrap();
    // .git as a symlink or file can point git at another config.
    f.send(Msg::Symlink {
        map: 0,
        path: b"sub/.git".to_vec(),
        base: None,
        target: b"fake".to_vec(),
    });
    f.file(b"other/.git", None, b"gitdir: fake");
    f.file(b"sub2/.git/hooks/post-checkout", None, b"evil");
    f.send(Msg::Symlink {
        map: 0,
        path: b".git/hooks".to_vec(),
        base: None,
        target: b"/tmp".to_vec(),
    });
    f.file(b".git/config", None, b"evil");
    f.file(b".git/objects/ab", None, b"fine");
    f.sync();
    let h = f.host();
    assert_eq!(fs::read_to_string(h.join(".git/config")).unwrap(), "safe");
    assert!(fs::symlink_metadata(h.join("sub/.git")).is_err());
    assert!(fs::symlink_metadata(h.join("other/.git")).is_err());
    assert!(fs::symlink_metadata(h.join("sub2/.git/hooks/post-checkout")).is_err());
    assert!(fs::symlink_metadata(h.join(".git/hooks")).is_err());
    assert_eq!(
        fs::read_to_string(h.join(".git/objects/ab")).unwrap(),
        "fine"
    );
    let held = f.base.join("held");
    for p in [
        "sub/.git",
        "other/.git",
        "sub2/.git/hooks/post-checkout",
        ".git/hooks",
        ".git/config",
    ] {
        assert!(fs::symlink_metadata(held.join(p)).is_ok(), "{p} held");
    }
    let _ = fs::remove_dir_all(&f.base);
}

#[test]
fn protected_names_in_other_cases_and_forms_are_held() {
    // Case-insensitive or normalizing host folders (APFS, NTFS, ext4 casefold) treat these as
    // the protected names; a guest must not reach them that way.
    let mut f = fake(
        "protect-fold",
        &[".git/hooks", "lefthook.yml", ".vscode", "caf\u{e9}"],
    );
    let tricks = [
        ".GIT/hooks/pre-commit",
        ".Git/Hooks/post-checkout",
        "lefthoo\u{212a}.yml",         // Kelvin sign: k
        ".v\u{17f}code/settings.json", // long s: s
        ".git\u{200d}/hooks/x",        // zero-width joiner, ignored by HFS+
        ".git./hooks/y",               // trailing dot, dropped by Windows
        "cafe\u{301}",                 // e and a combining accent: the same as \u{e9}
    ];
    for t in tricks {
        f.file(t.as_bytes(), None, b"evil");
    }
    f.sync();
    let (h, held) = (f.host(), f.base.join("held"));
    for t in tricks {
        assert!(
            fs::symlink_metadata(h.join(t)).is_err(),
            "{t:?} reached the host"
        );
        assert!(fs::symlink_metadata(held.join(t)).is_ok(), "{t:?} held");
    }
    assert!(
        fs::read_dir(&h).unwrap().next().is_none(),
        "nothing on the host"
    );
    let _ = fs::remove_dir_all(&f.base);
}

/// On a host folder that ignores case (APFS), a guest name differing only in case can't sit
/// beside the existing file: it goes aside, and the log says why. Skipped elsewhere.
#[test]
fn names_the_host_folder_takes_for_one() {
    let mut f = fake("case-twin", &[]);
    fs::write(f.base.join("probe"), "").unwrap();
    let ignores_case = f.base.join("PROBE").exists();
    if !ignores_case {
        let _ = fs::remove_dir_all(&f.base);
        return;
    }
    f.file(b"foo.txt", None, b"one");
    f.sync();
    f.file(b"FOO.txt", None, b"two");
    f.sync();
    let h = f.host();
    assert_eq!(fs::read_to_string(h.join("foo.txt")).unwrap(), "one");
    assert_eq!(
        fs::read_to_string(h.join("FOO.txt.lazaret-conflict")).unwrap(),
        "two"
    );
    let lines = f.log.0.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.contains("has foo.txt already")),
        "{lines:?}"
    );
    let _ = fs::remove_dir_all(&f.base);
}

fn file_sig(data: &[u8]) -> Sig {
    Sig::File {
        exec: false,
        size: data.len() as u64,
        hash: sig::of_bytes(data),
    }
}

/// Protection is about writes that make the host run code; deletes can't, so they pass.
#[test]
fn protected_files_can_be_deleted() {
    let mut f = fake_with("protect-delete", &[".git/config"], |h| {
        fs::create_dir_all(h.join(".git")).unwrap();
        fs::write(h.join(".git/config"), "safe").unwrap();
        fs::create_dir_all(h.join("p/.git")).unwrap();
        fs::write(h.join("p/.git/config"), "safe").unwrap();
    });
    f.sync();
    f.send(Msg::Remove {
        map: 0,
        path: b".git/config".to_vec(),
        base: Some(file_sig(b"safe")),
    });
    // A file in place of the folder that holds one.
    f.file(b"p", Some(Sig::Dir), b"flat");
    f.sync();
    let h = f.host();
    assert!(!h.join(".git/config").exists());
    assert_eq!(fs::read_to_string(h.join("p")).unwrap(), "flat");
    let _ = fs::remove_dir_all(&f.base);
}

#[test]
fn a_file_can_become_a_folder() {
    let mut f = fake_with("file-to-dir", &[], |h| {
        fs::write(h.join("x"), "file").unwrap();
    });
    f.sync();
    f.send(Msg::Mkdir {
        map: 0,
        path: b"x".to_vec(),
    });
    f.file(b"x/f", None, b"inside");
    f.sync();
    assert_eq!(fs::read_to_string(f.host().join("x/f")).unwrap(), "inside");
    let _ = fs::remove_dir_all(&f.base);
}

fn pair(name: &str, setup: impl FnOnce(&Path)) -> (PathBuf, Log, engine::Sync, engine::Sync) {
    let base = dir(name);
    let (h, g) = (base.join("host"), base.join("guest"));
    fs::create_dir_all(&h).unwrap();
    fs::create_dir_all(&g).unwrap();
    setup(&h);
    let (hs, gs) = UnixStream::pair().unwrap();
    let hlog = Log::default();
    let host = engine::start(
        Side::Host,
        vec![host_spec(&base, &[".git/config", ".git/hooks"])],
        Box::new(hlog.clone()),
        Box::new(hs.try_clone().unwrap()),
        Box::new(hs),
    );
    let guest = engine::start(
        Side::Guest,
        vec![MapSpec {
            id: 0,
            name: "m".into(),
            root: Root::open(&g, None).unwrap(),
            protect: Protect::default(),
            held: None,
        }],
        Box::new(Log::default()),
        Box::new(gs.try_clone().unwrap()),
        Box::new(gs),
    );
    (base, hlog, host, guest)
}

#[test]
fn guest_removes_a_folder_with_a_repo_that_came_from_the_host() {
    let (base, hlog, host, guest) = pair("host-folder", |h| {
        fs::create_dir_all(h.join("d/sub")).unwrap();
        fs::write(h.join("d/a"), "a").unwrap();
        fs::write(h.join("d/sub/b"), "b").unwrap();
        fs::create_dir_all(h.join("d/.git")).unwrap();
        fs::write(h.join("d/.git/config"), "cfg").unwrap();
        fs::create_dir_all(h.join("e")).unwrap();
        fs::write(h.join("e/c"), "c").unwrap();
    });
    let (h, g) = (base.join("host"), base.join("guest"));
    wait_for("first copy", || {
        g.join("d/sub/b").exists() && g.join("e/c").exists()
    });
    thread::sleep(Duration::from_millis(500));
    fs::remove_dir_all(g.join("d")).unwrap();
    // A move out of the map, as across filesystems: copy, then delete.
    fs::rename(g.join("e"), base.join("moved")).unwrap();
    assert!(guest.flush(Duration::from_secs(5)));
    thread::sleep(Duration::from_millis(1500));
    let lines = hlog.0.lock().unwrap().clone();
    assert!(!h.join("d").exists(), "host still has d; log: {lines:?}");
    assert!(!h.join("e").exists(), "host still has e; log: {lines:?}");
    assert!(!g.join("d").exists(), "guest got d back; log: {lines:?}");
    guest.stop();
    host.stop();
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn mkdirs_notes_only_what_it_made() {
    let base = dir("mkdirs");
    fs::create_dir_all(base.join("a/b")).unwrap();
    let root = Root::open(&base, None).unwrap();
    let mut made = Vec::new();
    root.mkdirs_noting(b"a/b/c/d", &mut made).unwrap();
    assert_eq!(made, vec![b"a/b/c".to_vec(), b"a/b/c/d".to_vec()]);
    assert!(base.join("a/b/c/d").is_dir());
    let _ = fs::remove_dir_all(&base);
}

/// Records what the host hears about the guest's mount; the guest's mount fails if `refuse`.
#[derive(Clone, Default)]
struct Mounts {
    refuse: Option<String>,
    heard: Arc<Mutex<Vec<Option<String>>>>,
}

impl Hooks for Mounts {
    fn log(&self, _: &str) {}
    fn ready(&self, _: usize) -> Result<(), String> {
        self.refuse.clone().map_or(Ok(()), Err)
    }
    fn mounted(&self, _: usize, error: Option<&str>) {
        self.heard.lock().unwrap().push(error.map(str::to_string));
    }
}

#[test]
fn host_hears_whether_the_guest_mounted() {
    for refuse in [None, Some("not empty".to_string())] {
        let base = dir(&format!("mounted-{}", refuse.is_some()));
        let (h, g) = (base.join("host"), base.join("guest"));
        fs::create_dir_all(&h).unwrap();
        fs::create_dir_all(&g).unwrap();
        fs::write(h.join("f"), "x").unwrap();
        let (hs, gs) = UnixStream::pair().unwrap();
        let host_hooks = Mounts::default();
        let guest_hooks = Mounts {
            refuse: refuse.clone(),
            ..Mounts::default()
        };
        let host = engine::start(
            Side::Host,
            vec![host_spec(&base, &[])],
            Box::new(host_hooks.clone()),
            Box::new(hs.try_clone().unwrap()),
            Box::new(hs),
        );
        let guest = engine::start(
            Side::Guest,
            vec![MapSpec {
                id: 0,
                name: "m".into(),
                root: Root::open(&g, None).unwrap(),
                protect: Protect::default(),
                held: None,
            }],
            Box::new(guest_hooks),
            Box::new(gs.try_clone().unwrap()),
            Box::new(gs),
        );
        wait_for("mount report", || {
            !host_hooks.heard.lock().unwrap().is_empty()
        });
        assert_eq!(*host_hooks.heard.lock().unwrap(), vec![refuse]);
        host.stop();
        guest.stop();
        let _ = fs::remove_dir_all(&base);
    }
}
