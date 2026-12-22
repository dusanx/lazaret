//! Machines: a directory with settings (machine.toml), its disks and logs.
//! Named machines live in the data directory; others anywhere, given by path.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use lazaret_proto::GATEWAY_PORT;
use rustix::fs::{FlockOperation, flock};

use crate::config::{Config, Disks, MIN_DISK, Size};
use crate::{cache, disk, host, maps, paths};

pub const MAX_NAME: usize = 64;

pub struct Machine {
    /// As the user gave it, for messages ("lazaret attach <arg>").
    pub arg: String,
    pub dir: PathBuf,
    named: bool,
}

/// Holds the machine's lock while alive (and in the hypervisor, which inherits it).
pub struct Lock(pub File);

impl Machine {
    /// A name ("my-first-machine"), or a path when it has a '/' or starts with '.' or '~'.
    pub fn resolve(arg: &str) -> Result<Machine, String> {
        let is_path = arg.contains('/') || arg.starts_with('.') || arg.starts_with('~');
        let (dir, named) = if is_path {
            (paths::absolute(&paths::expand_tilde(arg)?)?, false)
        } else {
            if !valid_name(arg) {
                return Err(format!(
                    "{arg:?} is not a machine name (1 to {MAX_NAME} of A-Z a-z 0-9 _ -); \
                     for a directory, write it as a path, like {}",
                    quote(&format!("./{arg}"))
                ));
            }
            (paths::data_dir()?.join("machines").join(arg), true)
        };
        Ok(Machine {
            arg: arg.to_string(),
            dir,
            named,
        })
    }

    /// How to name this machine on a command line, from any directory.
    pub fn cli_arg(&self) -> String {
        if self.named {
            self.arg.clone()
        } else {
            quote(&paths::tilde(&self.dir))
        }
    }

    /// The name, or the folder's own name for a machine given as a path.
    pub fn short_name(&self) -> String {
        if self.named {
            self.arg.clone()
        } else {
            self.dir
                .file_name()
                .map_or_else(|| self.arg.clone(), |n| n.to_string_lossy().into_owned())
        }
    }

    pub fn display(&self) -> String {
        if self.named {
            format!("{} ({})", self.arg, paths::tilde(&self.dir))
        } else {
            paths::tilde(&self.dir)
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("machine.toml")
    }
    pub fn firewall_path(&self) -> PathBuf {
        self.dir.join("firewall.toml")
    }

    /// Writes firewall.toml if it is missing; true if it did.
    pub fn ensure_firewall(&self) -> Result<bool, String> {
        use lazaret_gateway::firewall::{Default, template};
        let path = self.firewall_path();
        if path.exists() {
            return Ok(false);
        }
        // Inside a Lazaret machine, its own gateway already decides each name.
        let nested = Path::new(lazaret_proto::GUEST_MARKER).exists();
        let default = if nested { Default::Allow } else { Default::Ask };
        fs::write(&path, template(default)).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(true)
    }
    pub fn system_disk(&self) -> PathBuf {
        self.dir.join("system.ext4")
    }
    pub fn home_disk(&self) -> PathBuf {
        self.dir.join("home.ext4")
    }
    pub fn swap_disk(&self) -> PathBuf {
        self.dir.join("swap.img")
    }
    /// The guest's copy of synced folders: new for every run with maps.
    pub fn maps_disk(&self) -> PathBuf {
        self.dir.join("maps.ext4")
    }
    /// Guest changes to protected paths, kept for review.
    pub fn held_dir(&self) -> PathBuf {
        self.dir.join("held")
    }
    pub fn serial_log(&self) -> PathBuf {
        self.dir.join("serial.log")
    }
    pub fn vmm_log(&self) -> PathBuf {
        self.dir.join("vmm.log")
    }
    fn base_file(&self) -> PathBuf {
        self.dir.join("system.base")
    }
    /// The machine's own copy of its base image, so the folder is a complete backup.
    pub fn base_disk(&self) -> PathBuf {
        self.dir.join("base.ext4")
    }

    pub fn exists(&self) -> bool {
        self.config_path().is_file()
    }

    /// Fails with a helpful message if the machine doesn't exist.
    pub fn require(&self) -> Result<(), String> {
        if self.exists() {
            return Ok(());
        }
        Err(format!(
            "there is no machine {}; create it with: lazaret init {}",
            self.display(),
            self.cli_arg()
        ))
    }

    pub fn load(&self) -> Result<Config, String> {
        self.require()?;
        let path = self.config_path();
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Config::parse(&text).map_err(|e| format!("{}: {e}", paths::tilde(&path)))
    }

    /// The base image this machine's system changes belong to.
    pub fn base(&self) -> Result<String, String> {
        let text = fs::read_to_string(self.base_file())
            .map_err(|e| format!("{}: {e}", self.base_file().display()))?;
        let hash = text.trim();
        if !cache::valid_hash(hash) {
            return Err(format!("{} is damaged", self.base_file().display()));
        }
        Ok(hash.to_string())
    }

    /// This machine's private directory for sockets (short path; see paths::runtime_dir).
    pub fn runtime_dir(&self) -> Result<PathBuf, String> {
        let dir = paths::runtime_dir()?.join(format!("{:016x}", fnv1a(&self.dir)));
        paths::private_dir(&dir)?;
        Ok(dir)
    }

    pub fn socket(&self) -> Result<PathBuf, String> {
        let socket = self.runtime_dir()?.join("vsock.sock");
        let rt = paths::runtime_dir()?.as_os_str().len();
        // The gateway listens on the same path plus "_6000".
        let extra = socket.as_os_str().len() - rt + format!("_{GATEWAY_PORT}").len();
        if rt + extra > paths::SOCKET_PATH_MAX {
            return Err(format!(
                "the runtime folder {} is too long for socket paths: it can have {} characters \
                 at most. Set XDG_RUNTIME_DIR to a shorter folder.",
                paths::runtime_dir()?.display(),
                paths::SOCKET_PATH_MAX - extra
            ));
        }
        Ok(socket)
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join("machine.lock")
    }

    /// Takes the machine's lock; None if a running VM (or another lazaret command) holds it.
    pub fn lock(&self) -> Result<Option<Lock>, String> {
        let path = self.lock_path();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // A few tries: 'running' probes hold the lock for an instant.
        for _ in 0..10 {
            match flock(file.as_fd(), FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Some(Lock(file))),
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                Err(e) => return Err(format!("lock {}: {e}", path.display())),
            }
        }
        Ok(None)
    }

    /// A shared probe, so probes never make each other look running.
    pub fn running(&self) -> bool {
        let Ok(f) = File::open(self.lock_path()) else {
            return false;
        };
        self.exists() && flock(f.as_fd(), FlockOperation::NonBlockingLockShared).is_err()
    }

    /// The hypervisor's pid, as the running start wrote it.
    pub fn vm_pid(&self) -> Option<String> {
        let pid = fs::read_to_string(self.runtime_dir().ok()?.join("vm.pid")).ok()?;
        Some(pid.trim().to_string())
    }

    /// Fails unless the machine exists and is running; returns its socket.
    pub fn running_socket(&self) -> Result<PathBuf, String> {
        self.require()?;
        if !self.running() {
            return Err(format!(
                "{} is not running (start it with: lazaret start {})",
                self.display(),
                self.cli_arg()
            ));
        }
        self.socket()
    }

    /// Takes the lock for a change that needs the machine stopped.
    pub fn lock_stopped(&self) -> Result<Lock, String> {
        self.lock()?.ok_or_else(|| {
            format!(
                "{} is running; stop it first (lazaret stop {})",
                self.display(),
                self.cli_arg()
            )
        })
    }
}

pub struct InitOptions {
    pub cpus: Option<u32>,
    pub memory: Option<Size>,
    pub system: Option<Size>,
    pub home: Option<Size>,
    pub swap: Option<Size>,
}

pub fn init(m: &Machine, opts: InitOptions) -> Result<(), String> {
    if m.exists() {
        return Err(format!("{} already exists", m.display()));
    }
    if fs::read_dir(&m.dir).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "{} is not empty; a machine needs a new or empty directory",
            paths::tilde(&m.dir)
        ));
    }
    crate::base::ensure()?;
    let base = crate::base::wanted()?;
    let memory = opts.memory.unwrap_or_else(host::default_memory);
    let system = opts.system.unwrap_or(Size(32 << 30));
    let home = opts.home.unwrap_or(Size(32 << 30));
    if system < MIN_DISK || home < MIN_DISK {
        return Err(format!("disks must be at least {MIN_DISK}"));
    }
    let config = Config {
        cpus: opts.cpus.unwrap_or_else(host::default_cpus),
        memory,
        disks: Disks {
            old_system: None,
            old_home: None,
            swap: opts.swap.unwrap_or(memory),
        },
        clipboard: true,
        ports: Vec::new(),
        nested: false,
        maps: Default::default(),
        credentials: Default::default(),
        credential_requests_per_minute: 0,
    };
    config.check()?;
    host::check_fits(&config)?;

    fs::create_dir_all(&m.dir).map_err(|e| format!("create {}: {e}", m.dir.display()))?;
    // Private: it holds the guest's disks.
    fs::set_permissions(&m.dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", m.dir.display()))?;
    let lock = m.lock_stopped()?;
    let made = (|| {
        disk::create_ext4(&m.system_disk(), system.0)?;
        disk::create_ext4(&m.home_disk(), home.0)?;
        copy_base(m, &base)?;
        crate::resize::grow_new(
            m,
            &lock,
            &[(&m.system_disk(), "system"), (&m.home_disk(), "home")],
        )?;
        m.ensure_firewall()?;
        // Written last: a machine exists once its settings file does.
        fs::write(m.config_path(), config.to_toml()).map_err(|e| e.to_string())
    })();
    if let Err(e) = made {
        // The folder was new or empty: remove what we made, so init can run again.
        for name in [
            "system.ext4",
            "home.ext4",
            "base.ext4",
            "system.base",
            "machine.toml",
            "firewall.toml",
            "machine.lock",
            "system.ext4.new",
            "home.ext4.new",
            "base.ext4.new",
        ] {
            let _ = fs::remove_file(m.dir.join(name));
        }
        let _ = fs::remove_dir(&m.dir);
        return Err(e);
    }
    if !m.named {
        remember(&m.dir)?;
    }
    let swap = match config.disks.swap {
        Size(0) => "no swap".to_string(),
        s => format!("swap {s}"),
    };
    out!(
        "Created {}: {} CPUs, {} memory, disks system {} and home {} (sparse), {swap}.",
        m.display(),
        config.cpus,
        config.memory,
        system,
        home
    );
    out!("Settings: {}", paths::tilde(&m.config_path()));
    out!("Start it with: lazaret start {}", m.cli_arg());
    Ok(())
}

/// Copies a stopped machine: settings, firewall, base and both disks (sparse). Not copied:
/// swap and the maps disk (new each start), held changes, unsynced copies, logs.
pub fn clone(src: &Machine, dst: &Machine) -> Result<(), String> {
    let config = src.load()?;
    let _src_lock = src.lock_stopped()?;
    if dst.exists() {
        return Err(format!("{} already exists", dst.display()));
    }
    if fs::read_dir(&dst.dir).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "{} is not empty; a clone needs a new or empty directory",
            paths::tilde(&dst.dir)
        ));
    }
    let disks = [src.base_disk(), src.system_disk(), src.home_disk()];
    let needed: u64 = disks.iter().filter_map(|p| disk::allocated(p)).sum();
    let mut existing = dst.dir.as_path();
    while !existing.exists() {
        existing = existing.parent().unwrap_or(Path::new("/"));
    }
    if let Ok(st) = rustix::fs::statvfs(existing) {
        let free = st.f_bavail * st.f_frsize;
        if needed > free {
            return Err(format!(
                "not enough space for the copy: it needs {}, {} has {} free",
                Size(needed).human(),
                paths::tilde(existing),
                Size(free).human()
            ));
        }
    }

    fs::create_dir_all(&dst.dir).map_err(|e| format!("create {}: {e}", dst.dir.display()))?;
    fs::set_permissions(&dst.dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", dst.dir.display()))?;
    let _dst_lock = dst.lock_stopped()?;
    let files = ["system.base", "firewall.toml"];
    let made = (|| {
        for p in &disks {
            let mode = fs::metadata(p)
                .map_err(|e| format!("{}: {e}", p.display()))?
                .permissions()
                .mode()
                & 0o777;
            disk::copy_sparse(p, &dst.dir.join(p.file_name().unwrap_or_default()), mode)?;
        }
        for name in files {
            let from = src.dir.join(name);
            if from.exists() {
                fs::copy(&from, dst.dir.join(name))
                    .map_err(|e| format!("copy {}: {e}", from.display()))?;
            }
        }
        // Written last: a machine exists once its settings file does.
        fs::copy(src.config_path(), dst.config_path())
            .map(|_| ())
            .map_err(|e| format!("copy {}: {e}", src.config_path().display()))
    })();
    if let Err(e) = made {
        // The folder was new or empty: remove what we made, so clone can run again.
        for p in &disks {
            let name = p.file_name().unwrap_or_default();
            let _ = fs::remove_file(dst.dir.join(name));
            let _ = fs::remove_file(dst.dir.join(name).with_extension("ext4.new"));
        }
        for name in files.iter().chain(&["machine.toml", "machine.lock"]) {
            let _ = fs::remove_file(dst.dir.join(name));
        }
        let _ = fs::remove_dir(&dst.dir);
        return Err(e);
    }
    if !dst.named {
        remember(&dst.dir)?;
    }
    out!(
        "Cloned {} into {} ({} copied).",
        src.display(),
        dst.display(),
        Size(needed).human()
    );
    if !config.maps.is_empty() {
        out!("It has the same maps: a folder syncs with one running machine at a time.");
    }
    out!("Start it with: lazaret start {}", dst.cli_arg());
    Ok(())
}

/// Discards the system changes and moves the machine to the current base. Keeps /home.
pub fn reset(m: &Machine) -> Result<(), String> {
    m.load()?;
    let lock = m.lock_stopped()?;
    crate::base::ensure()?;
    let base = crate::base::wanted()?;
    let size = disk::apparent(&m.system_disk()).unwrap_or(32 << 30);
    disk::create_ext4(&m.system_disk(), size)?;
    copy_base(m, &base)?;
    crate::resize::grow_new(m, &lock, &[(&m.system_disk(), "system")])?;
    out!(
        "Discarded the system changes of {} (installed packages, edits outside /home).",
        m.display()
    );
    out!(
        "/home is kept. The next start begins from the current base ({}).",
        cache::short(&base)
    );
    Ok(())
}

/// Copies base `hash` from the build cache into the machine, then records it.
pub fn copy_base(m: &Machine, hash: &str) -> Result<(), String> {
    let src = cache::base_path(hash)?;
    if !src.is_file() {
        return Err(format!(
            "base {} is not in the cache ({}); 'lazaret reset' moves the machine to the \
             current base, keeping /home",
            cache::short(hash),
            paths::tilde(&src)
        ));
    }
    disk::copy_sparse(&src, &m.base_disk(), 0o444)?;
    fs::write(m.base_file(), format!("{hash}\n")).map_err(|e| e.to_string())
}

pub fn status(m: &Machine) -> Result<(), String> {
    let config = m.load()?;
    let running = m.running();
    // The running machine first; everything below is machine.toml and the disks.
    let state = if running {
        let pid = m
            .vm_pid()
            .map(|pid| format!(", hypervisor pid {pid}"))
            .unwrap_or_default();
        let sessions = m
            .socket()
            .and_then(|s| crate::control::sessions(&s))
            .map(|v| {
                if v.is_empty() {
                    "none".into()
                } else {
                    v.join(", ")
                }
            })
            .unwrap_or_else(|e| format!("unknown ({e})"));
        let with = m
            .runtime_dir()
            .ok()
            .and_then(|d| fs::read_to_string(d.join("started-with")).ok())
            .filter(|t| !t.trim().is_empty())
            .map(|t| format!(", started with {}", t.trim()))
            .unwrap_or_default();
        format!("running{pid}, sessions: {sessions}{with}")
    } else {
        "stopped".to_string()
    };
    out!("{}", row("State", &state));
    out!("{}", row("Machine", &m.display()));
    // While running, the settings of this run (flags included), as start saved them.
    let saved = if running {
        m.runtime_dir()
            .ok()
            .and_then(|d| fs::read_to_string(d.join(RUN_SETTINGS)).ok())
    } else {
        None
    };
    let rows = match saved {
        Some(text) => text.lines().map(String::from).collect(),
        None => machine_rows(&config),
    };
    for line in settings(m, rows, true) {
        out!("{line}");
    }
    for (i, (name, path)) in [
        ("base", m.base_disk()),
        ("system", m.system_disk()),
        ("home", m.home_disk()),
    ]
    .into_iter()
    .enumerate()
    {
        let label = if i == 0 { "Disks" } else { "" };
        let used = disk::allocated(&path).map(|n| Size(n).human());
        let size = disk::apparent(&path).map(Size);
        match (used, size) {
            (Some(used), Some(size)) => {
                out!(
                    "{}",
                    row(
                        label,
                        &format!("{name:<7} {size} ({used} used on the host)")
                    )
                )
            }
            _ => out!("{}", row(label, &format!("{name:<7} missing"))),
        }
    }
    let base = m.base().unwrap_or_else(|e| format!("unknown ({e})"));
    let base_state = match crate::base::wanted() {
        Ok(wanted) if wanted == base => "current".to_string(),
        Ok(wanted) => format!(
            "older; 'lazaret reset' moves to {}, keeping /home",
            cache::short(&wanted)
        ),
        Err(_) => "no current base built".to_string(),
    };
    let missing = if m.base_disk().is_file() {
        ""
    } else {
        ", not in the machine folder yet: the next start copies it"
    };
    out!(
        "{}",
        row(
            "Base",
            &format!("{} ({base_state}{missing})", cache::short(&base))
        )
    );
    show_maps(m, &config, running);
    Ok(())
}

/// "Label       value": the layout of status and of the start summary.
pub fn row(label: &str, value: &str) -> String {
    format!("{label:<11} {value}")
}

/// Files in the runtime folder: this run's settings lines, and its folders
/// (name, host, guest; tab-separated).
pub const RUN_SETTINGS: &str = "settings";
pub const RUN_FOLDERS: &str = "folders";

/// The settings lines with the firewall's, which can change during a run, put in.
/// Without a way to ask, domains not listed are denied.
pub fn settings(m: &Machine, mut rows: Vec<String>, can_ask: bool) -> Vec<String> {
    let at = rows.len().min(4);
    rows.insert(at, row("Firewall", &firewall_summary(m, can_ask)));
    rows
}

/// A machine's settings as status and start show them, without the firewall.
pub fn machine_rows(config: &Config) -> Vec<String> {
    let mut out = Vec::new();
    out.push(row("CPUs", &config.cpus.to_string()));
    let swap = match config.disks.swap {
        Size(0) => "no swap".to_string(),
        s => format!("swap {s}"),
    };
    out.push(row("Memory", &format!("{} ({swap})", config.memory)));
    let on_off = |b: bool| if b { "on" } else { "off" };
    out.push(row("Nested", on_off(config.nested)));
    out.push(row("Clipboard", on_off(config.clipboard)));
    let creds: Vec<String> = config
        .credentials
        .iter()
        .map(|(recipe, secret)| format!("{recipe} (secret {secret})"))
        .collect();
    let creds = if creds.is_empty() {
        "not used".to_string()
    } else {
        creds.join(", ")
    };
    out.push(row("Credentials", &creds));
    if config.ports.is_empty() {
        out.push(row("Ports", "none"));
    }
    for (i, p) in config.ports.iter().enumerate() {
        let label = if i == 0 { "Ports" } else { "" };
        out.push(row(
            label,
            &format!("localhost:{} -> guest {}", p.host, p.guest),
        ));
    }
    out
}

fn firewall_summary(m: &Machine, can_ask: bool) -> String {
    use lazaret_gateway::firewall::{self, Default};
    let Ok(text) = fs::read_to_string(m.firewall_path()) else {
        return "none yet; the next start creates firewall.toml".into();
    };
    let rules = match firewall::parse(&text) {
        Ok(rules) => rules,
        Err(e) => return format!("firewall.toml: {}", firewall::one_line(&e)),
    };
    let now = firewall::now();
    let live: Vec<_> = rules
        .hosts
        .values()
        .filter(|r| r.until.is_none_or(|u| now < u))
        .collect();
    let count = |allow: bool| {
        let all = live.iter().filter(|r| r.allow == allow);
        match all.clone().filter(|r| r.run).count() {
            0 => all.count().to_string(),
            run => format!("{} ({run} this run)", all.count()),
        }
    };
    let default = match rules.default {
        Default::Ask if can_ask => "ask about",
        Default::Ask => "deny (nowhere to ask)",
        Default::Allow => "allow",
        Default::Deny => "deny",
    };
    let default = match rules.this_run {
        Some(true) => "allow (this run)",
        Some(false) => "deny (this run)",
        None => default,
    };
    format!(
        "{default} domains not listed; {} allowed, {} denied",
        count(true),
        count(false)
    )
}

fn show_maps(m: &Machine, config: &Config, running: bool) {
    let rt = m.runtime_dir().ok().filter(|_| running);
    let states = rt
        .as_ref()
        .map(|rt| crate::sync::states(rt))
        .unwrap_or_default();
    let note = |name: &str, host: &str| match states.iter().find(|s| s.0 == name) {
        Some((_, state)) if state.starts_with("refused") || maps::syncing(host) => state.clone(),
        Some(_) => "not syncing: its 'lazaret start' process is gone".into(),
        None => "not synced".into(),
    };
    let saved = rt
        .as_ref()
        .and_then(|rt| fs::read_to_string(rt.join(RUN_FOLDERS)).ok());
    let rows: Vec<_> = match saved {
        // This run's folders, ad-hoc ones included.
        Some(text) => text
            .lines()
            .filter_map(|l| {
                let mut f = l.split('\t');
                let (name, host, guest) = (f.next()?, f.next()?, f.next()?);
                Some((
                    format!("{name:?}:"),
                    paths::tilde(Path::new(host)),
                    guest.to_string(),
                    note(name, host),
                ))
            })
            .collect(),
        None => config
            .maps
            .iter()
            .map(|(name, c)| {
                let when = if c.start {
                    "synced at every start".into()
                } else {
                    format!("synced with --map {name}")
                };
                let guest = maps::guest_path(&c.guest).unwrap_or_else(|_| c.guest.clone());
                (
                    format!("{name:?}:"),
                    c.host.clone(),
                    maps::guest_display(&guest),
                    if running { note(name, &c.host) } else { when },
                )
            })
            .collect(),
    };
    if rows.is_empty() {
        out!("{}", row("Folders", "none"));
    }
    for (i, line) in maps::show(&rows).iter().enumerate() {
        out!("{}", row(if i == 0 { "Folders" } else { "" }, line));
    }
    let held = maps::held(m).len();
    if held > 0 {
        let n = if held == 1 {
            "1 guest change".to_string()
        } else {
            format!("{held} guest changes")
        };
        out!(
            "{}",
            row(
                "Held",
                &format!("{n} to protected paths; see: lazaret held {}", m.cli_arg())
            )
        );
    }
    let unsynced = fs::read_dir(&m.dir)
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("maps-unsynced-")
                })
                .count()
        })
        .unwrap_or(0);
    if unsynced > 0 {
        out!(
            "{}",
            row(
                "Unsynced",
                &format!(
                    "{unsynced} guest copy(ies) of synced folders kept after a run that ended without a final sync (maps-unsynced-*.ext4)"
                )
            )
        );
    }
}

pub fn list() -> Result<(), String> {
    let mut machines = Vec::new();
    let named = paths::data_dir()?.join("machines");
    if let Ok(entries) = fs::read_dir(&named) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| valid_name(n))
            .collect();
        names.sort();
        machines.extend(names.iter().filter_map(|n| Machine::resolve(n).ok()));
    }
    for dir in remembered()? {
        machines.push(Machine {
            arg: paths::tilde(&dir),
            dir,
            named: false,
        });
    }
    machines.retain(Machine::exists);
    if machines.is_empty() {
        out!("No machines yet. Create one with: lazaret init <name>");
        return Ok(());
    }
    // Machines created by path have no name: they are used by their path.
    let name = |m: &Machine| if m.named { m.arg.clone() } else { "-".into() };
    let w = machines
        .iter()
        .map(|m| name(m).len())
        .max()
        .unwrap_or(0)
        .max(4);
    out!(
        "{:<w$}  {:<7}  {:>4}  {:<8}  PATH",
        "NAME",
        "STATE",
        "CPUS",
        "MEMORY"
    );
    for m in &machines {
        let (cpus, memory) = match m.load() {
            Ok(c) => (c.cpus.to_string(), c.memory.to_string()),
            Err(_) => ("?".into(), "broken".into()),
        };
        let state = if m.running() { "running" } else { "stopped" };
        out!(
            "{:<w$}  {state:<7}  {cpus:>4}  {memory:<8}  {}",
            name(m),
            paths::tilde(&m.dir)
        );
    }
    Ok(())
}

fn remembered_file() -> Result<PathBuf, String> {
    Ok(paths::data_dir()?.join("machines-elsewhere"))
}

/// Machines created by path, so 'list' can show them.
pub fn remembered() -> Result<Vec<PathBuf>, String> {
    let text = fs::read_to_string(remembered_file()?).unwrap_or_default();
    Ok(text
        .lines()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect())
}

fn remember(dir: &Path) -> Result<(), String> {
    let mut known = remembered()?;
    if known.iter().any(|d| d == dir) {
        return Ok(());
    }
    known.push(dir.to_path_buf());
    let file = remembered_file()?;
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let mut f = File::create(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    for d in known {
        writeln!(f, "{}", d.display()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Machine and map names.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// `s` quoted for a shell command line when needed.
pub fn quote(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-~+=:@".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// FNV-1a, to give each machine directory a short, stable runtime directory name.
pub fn fnv1a(path: &Path) -> u64 {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths() {
        let m = Machine::resolve("work").unwrap();
        assert!(m.named && m.dir.ends_with("lazaret/machines/work"));
        for path in ["./work", "../x", "/tmp/m", "~/vms/a", "~", "."] {
            assert!(!Machine::resolve(path).unwrap().named, "{path}");
        }
        assert!(Machine::resolve("/tmp/a/../b").unwrap().dir == Path::new("/tmp/b"));
        for bad in ["", "a b", "wörk", "a:b"] {
            assert!(Machine::resolve(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("work"), "work");
        assert_eq!(quote("~/vms/a"), "~/vms/a");
        assert_eq!(quote("my vm"), "'my vm'");
        assert_eq!(quote("it's"), r"'it'\''s'");
    }
}
